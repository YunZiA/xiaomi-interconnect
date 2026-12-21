//! Runtime composition and lifecycle. The daemon owns an Arc<Runtime>;
//! only the legacy C ABI host keeps a process-wide handle.
pub mod sync_state;

use self::account::AccountState;
use self::clipboard_store::ClipboardState;
use self::history::clear_ephemeral_clipboard_content;
use self::history::HistoryState;
use self::sync::TransportState;
use crate::host::clipboard::ClipboardMonitor;
use crate::host::config::AppConfig;
#[cfg(test)]
use crate::host::config::DEFAULT_TTL_SECONDS;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::LinuxHardwareDescriptor;
use crate::legacy::crypto::KeyManager;
use crate::runtime::sync_state::MilinkClient;
use crate::host::storage::ClipboardRecord;
use crate::host::storage::Database;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdin;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

mod account;
pub(crate) mod clipboard_store;
pub(crate) use self::clipboard_store as clipboard;
mod control_plane;
mod helper_events;
mod helper_process;
mod history;
mod legacy;
pub mod plugins;
mod sync;

const XIAOMI_SERVICE_EVENT_PREFIX: &str = "@clipboard-sync:event:";
const XIAOMI_SERVICE_STATE_PREFIX: &str = "@clipboard-sync:state:";
const XIAOMI_SERVICE_DIAGNOSTIC_PREFIX: &str = "@clipboard-sync:diagnostic:";
const XIAOMI_SERVICE_ROUTE_PREFIX: &str = "@clipboard-sync:route:";
const XIAOMI_SERVICE_COMMAND_PREFIX: &str = "@clipboard-sync:send:";
const XIAOMI_SERVICE_FILE_COMMAND_PREFIX: &str = "@clipboard-sync:send-file:";
const XIAOMI_SERVICE_FILES_COMMAND_PREFIX: &str = "@clipboard-sync:send-files:";
const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HISTORY_ITEMS: usize = 50;
const MIN_HISTORY_TTL_SECONDS: i64 = 60 * 60;
const MAX_HISTORY_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
const RUNTIME_RECORD_ID_START: i64 = 1_000_000_000_000_000;
const MAX_SERVICE_LINE_BYTES: usize = 4 * 1024 * 1024;
const XIAOMI_EVENT_DEDUP_WINDOW: Duration = Duration::from_secs(4);
const MAX_RECENT_XIAOMI_EVENTS: usize = 64;

struct XiaomiInboundProcess {
    child: Child,
    stdin: ChildStdin,
}

#[derive(Deserialize)]
struct XiaomiInboundClipboardEvent {
    #[serde(default = "default_xiaomi_clipboard_event_kind")]
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    sequence_id: u8,
    source_device_id: String,
    source_device_name: String,
    source_device_type: String,
    created_at_ms: i64,
}

fn default_xiaomi_clipboard_event_kind() -> String {
    "text".to_owned()
}

#[derive(Deserialize)]
struct XiaomiServiceRouteEvent {
    device_id: String,
    connected: bool,
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    model_name: String,
    #[serde(default)]
    market_name: String,
    #[serde(default)]
    screen_state: Option<i32>,
    #[serde(default)]
    lyra_version: String,
    #[serde(default)]
    ssid: String,
    #[serde(default)]
    capabilities: Vec<String>,
}

enum XiaomiServiceMessage {
    State(String),
    Diagnostic(String),
    Route(XiaomiServiceRouteEvent),
    Clipboard(XiaomiInboundClipboardEvent),
}

struct RecentXiaomiClipboardEvent {
    source_device_id: String,
    content_sha256: [u8; 32],
    received_at: Instant,
}

#[derive(Clone, Serialize)]
pub(crate) struct PendingClipboardEvent {
    sequence: u64,
    record: ClipboardRecord,
}

pub(crate) struct Runtime {
    pub(crate) config: AppConfig,
    local_lyra_device_id: Option<String>,
    account: AccountState,
    history: HistoryState,
    clipboard: ClipboardState,
    transport: TransportState,
    last_error: Mutex<Option<String>>,
    notifications_enabled: AtomicBool,
    tray_flash_enabled: AtomicBool,
    pub(crate) file_transfer: Arc<crate::services::file_transfer::FileTransferEngine>,
    /// Plugin-hosted business services (shared_channel, deviceprofile, …).
    pub(crate) plugin_host: Arc<crate::runtime::plugins::PluginHost>,
    closed: AtomicBool,
}

fn safe_error_chain(error: &anyhow::Error) -> String {
    const MAX_CAUSES: usize = 8;
    const MAX_CHARS_PER_CAUSE: usize = 320;

    let mut messages = Vec::new();
    for cause in error.chain().take(MAX_CAUSES) {
        let mut message: String = cause
            .to_string()
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .take(MAX_CHARS_PER_CAUSE)
            .collect();
        message = message.trim().to_string();
        if !message.is_empty() && messages.last() != Some(&message) {
            messages.push(message);
        }
    }

    if messages.is_empty() {
        "unknown Xiaomi identity error".to_string()
    } else {
        messages.join(": ")
    }
}

impl Runtime {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    /// Open isolated storage/state without starting threads or accessing the
    /// system clipboard. Hosts explicitly choose when to start the runtime.
    pub(crate) fn open(data_dir: &Path) -> anyhow::Result<Arc<Self>> {
        let config = AppConfig::load_or_default(data_dir.to_path_buf());
        let db = Arc::new(Database::open(&config.db_path())?);
        let key_manager = Arc::new(KeyManager::load_or_generate(&config.key_path())?);
        if !config.persist_clipboard_history {
            db.clear_all_history()?;
            clear_ephemeral_clipboard_content(&config.data_dir)?;
        }
        db.clean_expired(config.ttl_seconds)?;
        let local_lyra_device_id = LinuxDeviceProfile::load_or_create(
            &BootstrapPaths::for_data_dir(&config.data_dir).profile,
            &LinuxHardwareDescriptor::detect(),
        )
        .ok()
        .map(|profile| profile.device_id_short_hex());
        Ok(Self::from_parts(
            config,
            db,
            key_manager,
            local_lyra_device_id,
        ))
    }

    fn from_parts(
        config: AppConfig,
        db: Arc<Database>,
        key_manager: Arc<KeyManager>,
        local_lyra_device_id: Option<String>,
    ) -> Arc<Self> {
        let client = MilinkClient::new(&config.device_id, &config.device_name);
        let monitor = ClipboardMonitor::new();
        let persist_clipboard_history = config.persist_clipboard_history;
        let ttl_seconds = config.ttl_seconds;
        let download_dir = std::env::var_os("XDG_DOWNLOAD_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Downloads")))
            .unwrap_or_else(|| config.data_dir.join("downloads"));
        let file_transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(download_dir));
        // Mount the plugin business services once per runtime and publish the
        // host so the synchronous session dispatcher can reach them.
        let plugin_host = crate::runtime::plugins::PluginHost::new(config.device_id.clone());
        crate::runtime::plugins::install_plugin_host(plugin_host.clone());
        Arc::new(Self {
            plugin_host,
            notifications_enabled: AtomicBool::new(config.notifications_enabled),
            tray_flash_enabled: AtomicBool::new(config.tray_flash_enabled),
            config,
            local_lyra_device_id,
            file_transfer,
            last_error: Mutex::new(None),
            closed: AtomicBool::new(false),
            account: AccountState {
                same_account_hash: Mutex::new(None),
                key_manager,
                credential: Mutex::new(None),
                credential_update: Mutex::new(()),
                bootstrap_generation: AtomicU64::new(0),
            },
            history: HistoryState {
                db,
                runtime_history: Mutex::new(VecDeque::new()),
                runtime_record_id: AtomicI64::new(RUNTIME_RECORD_ID_START),
                pending_events: Mutex::new(VecDeque::new()),
                next_event_sequence: AtomicU64::new(0),
                history_write_lock: Mutex::new(()),
                history_persistence: AtomicBool::new(persist_clipboard_history),
                history_ttl_seconds: AtomicI64::new(ttl_seconds),
            },
            clipboard: ClipboardState {
                monitor: Mutex::new(monitor),
                clipboard_monitor_running: AtomicBool::new(false),
                clipboard_monitor_thread: Mutex::new(None),
                clipboard_polling_suspended: AtomicBool::new(false),
                recent_xiaomi_events: Mutex::new(VecDeque::new()),
                tray_file_queue: Mutex::new(VecDeque::new()),
                tray_text_queue: Mutex::new(VecDeque::new()),
                tray_flash_requested: AtomicBool::new(false),
            },
            transport: TransportState {
                lifecycle: Mutex::new(()),
                client: Mutex::new(client),
                discovery: Mutex::new(None),
                ble_scanner: Mutex::new(None),
                ble_advertiser: Mutex::new(None),
                ble_adapter: Mutex::new(None),
                ble_adv_update_tx: Mutex::new(None),
                ble_gatt_server: Mutex::new(None),
                connected_xiaomi_devices: Mutex::new(HashSet::new()),
                ble_authenticated_devices: Mutex::new(HashSet::new()),
                ble_device_addresses: Mutex::new(std::collections::HashMap::new()),
                ble_learned_d2d: Mutex::new(std::collections::HashMap::new()),
                xiaomi_inbound: Mutex::new(None),
                xiaomi_inbound_generation: AtomicU64::new(0),
                helper_running: AtomicBool::new(false),
                helper_start_count: AtomicU64::new(0),
                service_requested: AtomicBool::new(false),
                ble_running: AtomicBool::new(false),
                ble_clipboard_ready: AtomicBool::new(false),
                ble_sequence_id: std::sync::atomic::AtomicU8::new(0),
                ble_topic_sequence: std::sync::atomic::AtomicU8::new(0),
                ble_adv_iv: std::sync::atomic::AtomicU16::new(1),
                lyra_advertiser: Mutex::new(None),
            },
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Arc<Self> {
        Self::from_parts(
            AppConfig {
                device_id: uuid::Uuid::new_v4().to_string(),
                device_name: "test".into(),
                sync_port: 14929,
                poll_interval_ms: 500,
                max_history: 50,
                persist_clipboard_history: true,
                ttl_seconds: DEFAULT_TTL_SECONDS,
                notifications_enabled: true,
                tray_flash_enabled: true,
                data_dir: std::env::temp_dir().join(format!("rt-test-{}", uuid::Uuid::new_v4())),
            },
            Arc::new(Database::in_memory().unwrap()),
            Arc::new(KeyManager::generate()),
            None,
        )
    }

    pub(crate) fn set_last_error(self: &Arc<Self>, error: impl Into<String>) {
        *self.last_error.lock().unwrap() = Some(error.into());
    }

    pub(crate) fn notifications_enabled(&self) -> bool {
        self.notifications_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_notifications_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.notifications_enabled.store(enabled, Ordering::Release);
        let mut config = self.config.clone();
        config.notifications_enabled = enabled;
        config.save()
    }

    pub(crate) fn tray_flash_enabled(&self) -> bool {
        self.tray_flash_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_tray_flash_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.tray_flash_enabled.store(enabled, Ordering::Release);
        let mut config = self.config.clone();
        config.tray_flash_enabled = enabled;
        config.save()
    }

    pub(crate) fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("runtime is already closed");
        }
        self.start_clipboard_monitor_worker()
    }

    pub(crate) fn shutdown_daemon_runtime(self: &Arc<Self>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Join/supersede workers owned by this instance, never another host's.
        let _credential_update = self.account.credential_update.lock().unwrap();
        self.account
            .bootstrap_generation
            .fetch_add(1, Ordering::AcqRel);
        self.stop_unified_service();
        self.stop_clipboard_monitor();
        let _ = self.cleanup_ephemeral_history();
    }
}

pub(crate) fn runtime_build_id() -> &'static str {
    option_env!("CLIPBOARD_SYNC_BUILD_ID").unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests;
