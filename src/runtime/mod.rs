//! Runtime composition and lifecycle. The daemon owns an Arc<Runtime>;
//! only the legacy C ABI host keeps a process-wide handle.
pub mod sync_state;

use self::account::AccountState;
use self::clipboard_store::ClipboardState;
use self::history::clear_ephemeral_clipboard_content;
use self::history::HistoryState;
use self::sync::TransportState;
use self::sync_lock::MutexExt;
use crate::host::clipboard::ClipboardMonitor;
use crate::host::config::AppConfig;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::LinuxHardwareDescriptor;
use crate::continuity::identity::device_key::KeyManager;
use crate::runtime::sync_state::MilinkClient;
use crate::host::storage::ClipboardRecord;
use crate::host::storage::Database;
use serde::Serialize;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

mod account;
pub(crate) mod async_rt;
mod clipboard_source;
pub(crate) mod clipboard_store;
pub(crate) use self::clipboard_store as clipboard;
mod control_plane;
pub mod service_bus;
mod service_events;
mod service_threads;
mod history;
mod notifications;
pub mod plugins;
pub(crate) mod sync;
pub(crate) mod sync_lock;

pub use self::service_bus::{XiaomiInboundClipboardEvent, XiaomiServiceMessage};
const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HISTORY_ITEMS: usize = 50;
const MIN_HISTORY_TTL_SECONDS: i64 = 60 * 60;
const MAX_HISTORY_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
const RUNTIME_RECORD_ID_START: i64 = 1_000_000_000_000_000;
const XIAOMI_EVENT_DEDUP_WINDOW: Duration = Duration::from_secs(4);
const MAX_RECENT_XIAOMI_EVENTS: usize = 64;

static PROCESS_RUNTIME: std::sync::OnceLock<Arc<Runtime>> = std::sync::OnceLock::new();

/// Publishes the runtime owned by this process so the C ABI, plugin sinks and
/// file-transfer reporters reach it without any IPC hop.
pub(crate) fn set_process_runtime(runtime: &Arc<Runtime>) {
    let _ = PROCESS_RUNTIME.set(Arc::clone(runtime));
}

pub(crate) fn process_runtime() -> Option<Arc<Runtime>> {
    PROCESS_RUNTIME.get().cloned()
}

/// 进程内将控制平面方法直接派发给当前 `Runtime`，避免多余的 JSON 字符串序列化往返。
pub(crate) fn report_to_owner(method: &str, params: serde_json::Value) {
    let Some(runtime) = process_runtime() else {
        return;
    };
    let _ = runtime.dispatch_daemon_value(method, params);
}

struct XiaomiInboundService {
    handle: std::thread::JoinHandle<()>,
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
    local_device_name: Mutex<String>,
    config_write_lock: Mutex<()>,
    local_lyra_device_id: Option<String>,
    account: AccountState,
    history: HistoryState,
    clipboard: ClipboardState,
    transport: TransportState,
    last_error: Mutex<Option<String>>,
    notifications_enabled: AtomicBool,
    tray_flash_enabled: AtomicBool,
    cross_device_flow_enabled: AtomicBool,
    notification_relay_enabled: AtomicBool,
    mirror_relay_enabled: AtomicBool,
    spoof_as_pad: AtomicBool,
    pub(crate) file_transfer: Arc<crate::services::file_transfer::FileTransferEngine>,
    /// Plugin-hosted business services (shared_channel, deviceprofile, …).
    pub(crate) plugin_host: Arc<crate::runtime::plugins::PluginHost>,
    notification_icons: Arc<crate::host::app_icon_cache::AppIconCache>,
    /// 远端响铃 30 秒自动停止定时器的代际序号；新响铃或主动停止时递增以自动失效旧定时器。
    ringfind_timeout_generation: AtomicU64,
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
        let client = MilinkClient::new();
        let monitor = ClipboardMonitor::new();
        let persist_clipboard_history = config.persist_clipboard_history;
        let ttl_seconds = config.ttl_seconds;
        let download_dir = crate::continuity::channel_rpc::resolve_download_dir();
        let file_transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(download_dir));
        // Mount the plugin business services once per runtime and publish the
        // host so the synchronous session dispatcher can reach them.
        let plugin_host = crate::runtime::plugins::PluginHost::with_notification_history(
            config.device_id.clone(), config.data_dir.join("notification_history.json"),
        );
        if let Some(ref lyra_id) = local_lyra_device_id {
            if !lyra_id.trim().is_empty() {
                plugin_host.remote_file.set_local_device_id(lyra_id.trim());
            }
        }
        let cross_device_flow_enabled = config.cross_device_flow_enabled;
        let notification_relay_enabled = config.notification_relay_enabled;
        let mirror_relay_enabled = config.mirror_relay_enabled;
        file_transfer.set_inbound_enabled(cross_device_flow_enabled);
        plugin_host
            .notify_trans
            .set_relay_enabled(cross_device_flow_enabled && notification_relay_enabled);
        plugin_host
            .set_mirror_relay_enabled(cross_device_flow_enabled && mirror_relay_enabled);
        crate::runtime::plugins::install_plugin_host(plugin_host.clone());
        let device_name = config.device_name.clone();
        let runtime = Arc::new(Self {
            plugin_host,
            notification_icons: crate::host::app_icon_cache::AppIconCache::new(&config.data_dir),
            notifications_enabled: AtomicBool::new(config.notifications_enabled),
            tray_flash_enabled: AtomicBool::new(config.tray_flash_enabled),
            cross_device_flow_enabled: AtomicBool::new(cross_device_flow_enabled),
            notification_relay_enabled: AtomicBool::new(notification_relay_enabled),
            mirror_relay_enabled: AtomicBool::new(mirror_relay_enabled),
            spoof_as_pad: AtomicBool::new(config.spoof_as_pad),
            config,
            local_device_name: Mutex::new(device_name),
            config_write_lock: Mutex::new(()),
            local_lyra_device_id,
            file_transfer,
            last_error: Mutex::new(None),
            ringfind_timeout_generation: AtomicU64::new(0),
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
                restore_state: Mutex::new(Default::default()),
                screen_locked: AtomicBool::new(false),
                pending_screen_lock_events: Mutex::new(VecDeque::new()),
            },
            transport: TransportState {
                lifecycle: Mutex::new(()),
                client: Mutex::new(client),
                discovery: Mutex::new(None),
                ble_scanner: Mutex::new(None),
                ble_advertiser: Mutex::new(None),
                ble_adv_update_tx: Mutex::new(None),
                ble_refresh_tx: Mutex::new(None),
                ble_adapter: Mutex::new(None),
                ble_last_topic_payload: Mutex::new(None),
                ble_gatt_server: Mutex::new(None),
                connected_xiaomi_devices: Mutex::new(HashSet::new()),
                ble_authenticated_devices: Mutex::new(HashSet::new()),
                ble_device_addresses: Mutex::new(std::collections::HashMap::new()),
                ble_learned_d2d: Mutex::new(std::collections::HashMap::new()),
                xiaomi_inbound: Mutex::new(None),
                xiaomi_inbound_generation: AtomicU64::new(0),
                service_running: AtomicBool::new(false),
                service_start_count: AtomicU64::new(0),
                service_requested: AtomicBool::new(false),
                mishare_tcp_started: AtomicBool::new(false),
                ble_running: AtomicBool::new(false),
                ble_status: Mutex::new(crate::bluetooth::capabilities::BleStatus::default()),
                ble_adapter_info: Mutex::new(None),
                ble_clipboard_ready: AtomicBool::new(false),
                ble_sequence_id: std::sync::atomic::AtomicU8::new(0),
                ble_topic_sequence: std::sync::atomic::AtomicU8::new(0),
                ble_adv_iv: std::sync::atomic::AtomicU16::new(1),
                ble_long_text_refusals: AtomicU64::new(0),
            },
        });
        runtime.spawn_adapter_info_refresher();
        runtime
    }


    pub(crate) fn set_last_error(self: &Arc<Self>, error: impl Into<String>) {
        *self.last_error.lock_or_recover() = Some(error.into());
    }

    pub(crate) fn device_name(&self) -> String {
        self.local_device_name.lock_or_recover().clone()
    }

    /// 进程内强类型上报通知流转客户端状态并预取已授权应用图标（绕过 JSON 序列化往返）。
    pub(crate) fn report_notify_trans_status(
        &self,
        status: crate::services::notify_trans::ClientStatus,
    ) {
        for app in &status.apps {
            if app.result_code == crate::services::notify_trans::RESULT_SUCCESS {
                self.notification_icons.resolve(&app.app_info.package_name);
            }
        }
        self.plugin_host.notify_trans.report_client_status(status);
    }

    /// 进程内强类型上报外部互传进度（绕过 JSON 序列化往返）。
    pub(crate) fn report_mishare_progress(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        is_complete: bool,
    ) {
        self.file_transfer.report_external_progress(
            transfer_id,
            file_name,
            transferred_bytes,
            total_bytes.max(1),
            is_complete,
        );
    }

    /// 进程内强类型上报外部互传失败状态（绕过 JSON 序列化往返）。
    pub(crate) fn report_mishare_failure(
        &self,
        transfer_id: &str,
        file_name: &str,
        transferred_bytes: i64,
        total_bytes: i64,
        error: &str,
    ) {
        self.file_transfer.report_external_failure(
            transfer_id,
            file_name,
            transferred_bytes,
            total_bytes.max(1),
            error,
        );
    }

    /// 获取当前活跃的 BLE 适配器句柄（收口对 `transport.ble_adapter` 的零散加锁）。
    pub(crate) fn ble_adapter(&self) -> Option<Arc<crate::bluetooth::bluez_adapter::Adapter>> {
        self.transport.ble_adapter.lock_or_recover().clone()
    }

    /// 当前是否已挂载可用 BLE 适配器句柄。
    pub(crate) fn has_ble_adapter(&self) -> bool {
        self.transport.ble_adapter.lock_or_recover().is_some()
    }

    /// 更新当前 BLE 适配器句柄。
    pub(crate) fn set_ble_adapter(
        &self,
        adapter: Option<Arc<crate::bluetooth::bluez_adapter::Adapter>>,
    ) {
        *self.transport.ble_adapter.lock_or_recover() = adapter;
    }

    /// 安排可取消的 30 秒远端响铃自动超时任务（复用共享 Tokio 运行时，无裸 OS 线程睡眠）。
    pub(crate) fn schedule_ringfind_timeout(self: &Arc<Self>) {
        let generation = self
            .ringfind_timeout_generation
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        let runtime = Arc::clone(self);
        async_rt::spawn(async move {
            tokio::time::sleep(crate::host::ring_audio::RINGFIND_MAX_DURATION).await;
            if runtime.is_closed() {
                return;
            }
            if runtime.ringfind_timeout_generation.load(Ordering::Acquire) == generation {
                runtime
                    .plugin_host
                    .ringfind
                    .impl_handle()
                    .stop_for_timeout();
            }
        });
    }

    /// 取消尚未触发的远端响铃超时任务，防止快速“停止→重响”时旧定时器误杀新响铃。
    pub(crate) fn cancel_ringfind_timeout(&self) {
        self.ringfind_timeout_generation
            .fetch_add(1, Ordering::AcqRel);
    }

    /// 保存配置时合并所有动态运行时字段，避免并发或连续修改不同设置项时互相覆盖。
    pub(crate) fn save_config(&self, mut config: AppConfig) -> anyhow::Result<()> {
        let _guard = self.config_write_lock.lock_or_recover();
        config.device_name = self.device_name();
        config.notifications_enabled = self.notifications_enabled.load(Ordering::Acquire);
        config.tray_flash_enabled = self.tray_flash_enabled.load(Ordering::Acquire);
        config.cross_device_flow_enabled = self.cross_device_flow_enabled.load(Ordering::Acquire);
        config.notification_relay_enabled = self.notification_relay_enabled.load(Ordering::Acquire);
        config.mirror_relay_enabled = self.mirror_relay_enabled.load(Ordering::Acquire);
        config.spoof_as_pad = self.spoof_as_pad.load(Ordering::Acquire);
        config.save()
    }

    /// 在 `config_write_lock` 下基于当前所有运行时配置快照应用单次增量更新并落盘。
    fn persist_config_with(&self, update: impl FnOnce(&mut AppConfig)) -> anyhow::Result<()> {
        let _guard = self.config_write_lock.lock_or_recover();
        let mut config = self.config.clone();
        config.device_name = self.device_name();
        config.persist_clipboard_history = self.history.history_persistence.load(Ordering::Acquire);
        config.ttl_seconds = self.history.history_ttl_seconds.load(Ordering::Acquire);
        config.notifications_enabled = self.notifications_enabled.load(Ordering::Acquire);
        config.tray_flash_enabled = self.tray_flash_enabled.load(Ordering::Acquire);
        config.cross_device_flow_enabled = self.cross_device_flow_enabled.load(Ordering::Acquire);
        config.notification_relay_enabled = self.notification_relay_enabled.load(Ordering::Acquire);
        config.mirror_relay_enabled = self.mirror_relay_enabled.load(Ordering::Acquire);
        config.spoof_as_pad = self.spoof_as_pad.load(Ordering::Acquire);
        update(&mut config);
        config.save()
    }

    pub(crate) fn set_device_name(self: &Arc<Self>, device_name: &str) -> anyhow::Result<()> {
        let device_name = AppConfig::validate_device_name(device_name)?;
        {
            let _guard = self.config_write_lock.lock_or_recover();
            if self.device_name() == device_name {
                return Ok(());
            }
            let mut config = self.config.clone();
            config.device_name.clone_from(&device_name);
            config.persist_clipboard_history =
                self.history.history_persistence.load(Ordering::Acquire);
            config.ttl_seconds = self.history.history_ttl_seconds.load(Ordering::Acquire);
            config.notifications_enabled = self.notifications_enabled.load(Ordering::Acquire);
            config.tray_flash_enabled = self.tray_flash_enabled.load(Ordering::Acquire);
            config.cross_device_flow_enabled =
                self.cross_device_flow_enabled.load(Ordering::Acquire);
            config.notification_relay_enabled =
                self.notification_relay_enabled.load(Ordering::Acquire);
            config.mirror_relay_enabled = self.mirror_relay_enabled.load(Ordering::Acquire);
            config.spoof_as_pad = self.spoof_as_pad.load(Ordering::Acquire);
            config.save()?;
            *self.local_device_name.lock_or_recover() = device_name;
        }
        self.refresh_ble_device_advertisement();
        Ok(())
    }

    pub(crate) fn notifications_enabled(&self) -> bool {
        self.notifications_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_notifications_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.notifications_enabled = enabled)?;
        self.notifications_enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    pub(crate) fn tray_flash_enabled(&self) -> bool {
        self.tray_flash_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_tray_flash_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.tray_flash_enabled = enabled)?;
        self.tray_flash_enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    pub(crate) fn cross_device_flow_enabled(&self) -> bool {
        self.cross_device_flow_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn notification_relay_enabled(&self) -> bool {
        self.notification_relay_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn mirror_relay_enabled(&self) -> bool {
        self.mirror_relay_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn effective_notification_relay_enabled(&self) -> bool {
        self.cross_device_flow_enabled() && self.notification_relay_enabled()
    }

    pub(crate) fn effective_mirror_relay_enabled(&self) -> bool {
        self.cross_device_flow_enabled() && self.mirror_relay_enabled()
    }

    fn sync_flow_switches_to_services(&self) {
        let master = self.cross_device_flow_enabled();
        self.file_transfer.set_inbound_enabled(master);
        self.plugin_host
            .notify_trans
            .set_relay_enabled(master && self.notification_relay_enabled());
        self.plugin_host
            .set_mirror_relay_enabled(master && self.mirror_relay_enabled());
    }

    /// 终止全部活跃的投屏/应用流转会话并恢复手机扬声器外放。
    pub(crate) fn stop_all_mirror_sessions(&self) {
        let restore_sound = crate::services::mirror::protocol::MirrorCastMessage::SimpleEvent(
            crate::services::mirror::protocol::ProtoSimpleEvent::pad_sound_routing(0, false),
        );
        let destroy = crate::services::mirror::protocol::MirrorCastMessage::ScreenAction(
            crate::services::mirror::protocol::ProtoScreenAction::destroy_screen(0),
        );
        self.plugin_host.mirror_cast.queue_message(&restore_sound);
        self.plugin_host.mirror_cast.queue_message(&destroy);
        let _ = self.plugin_host.flush_outbound();
        self.plugin_host.cast.stop();
        self.plugin_host.mirror_cast.clear_sessions();
        self.plugin_host.miplay_signaling.clear_sessions();
    }

    /// 切换跨设备流转总开关：持久化配置并立即启停本地发现、广播与全部互联服务。
    pub(crate) fn set_cross_device_flow_enabled(
        self: &Arc<Self>,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.cross_device_flow_enabled = enabled)?;
        self.cross_device_flow_enabled
            .store(enabled, Ordering::Release);
        self.sync_flow_switches_to_services();
        if enabled {
            if let Err(error) = self.start_unified_service() {
                tracing::warn!(%error, "Failed to restart unified service after enabling cross-device flow");
                self.set_last_error(format!("启动跨设备流转服务失败：{error}"));
            }
        } else {
            self.stop_all_mirror_sessions();
            let _ = self.plugin_host.ringfind.impl_handle().stop_ring();
            self.stop_unified_service();
        }
        Ok(())
    }

    /// 切换跨设备通知流转分项开关：关闭时退订并清空密钥，重新开启时触发新一轮握手。
    pub(crate) fn set_notification_relay_enabled(
        self: &Arc<Self>,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.notification_relay_enabled = enabled)?;
        self.notification_relay_enabled
            .store(enabled, Ordering::Release);
        self.sync_flow_switches_to_services();
        if self.cross_device_flow_enabled() {
            self.refresh_ble_device_advertisement();
            self.request_ble_refresh();
        }
        Ok(())
    }

    /// 切换投屏与应用流转分项开关：关闭时立即停止活跃投屏会话并拒绝入站流转请求。
    pub(crate) fn set_mirror_relay_enabled(
        self: &Arc<Self>,
        enabled: bool,
    ) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.mirror_relay_enabled = enabled)?;
        self.mirror_relay_enabled.store(enabled, Ordering::Release);
        self.sync_flow_switches_to_services();
        if !enabled {
            self.stop_all_mirror_sessions();
        }
        if self.cross_device_flow_enabled() {
            self.refresh_ble_device_advertisement();
            self.request_ble_refresh();
        }
        Ok(())
    }

    pub(crate) fn spoof_as_pad(&self) -> bool {
        self.spoof_as_pad.load(Ordering::Acquire)
    }

    pub(crate) fn set_spoof_as_pad(self: &Arc<Self>, enabled: bool) -> anyhow::Result<()> {
        self.persist_config_with(|config| config.spoof_as_pad = enabled)?;
        self.spoof_as_pad.store(enabled, Ordering::Release);
        crate::host::config::request_device_type_cache_evict();
        self.refresh_ble_device_advertisement();
        self.request_ble_refresh();
        Ok(())
    }

    pub(crate) fn shutdown_daemon_runtime(self: &Arc<Self>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Join/supersede workers owned by this instance, never another host's.
        let _credential_update = self.account.credential_update.lock_or_recover();
        self.cancel_ringfind_timeout();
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

