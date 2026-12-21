//! 单进程运行时装配与生命周期管理。
//!
//! 本模块负责组装并持有唯一的 [`Runtime`] 实例与 [`interconnect_core::sdk::InterconnectEngine`]，
//! 统一协调桌面宿主适配、身份提供、插件业务总线、剪贴板/历史存储及跨设备传输状态。
pub mod sync_state;

use self::account::AccountState;
use self::clipboard_store::ClipboardState;
use self::history::clear_ephemeral_clipboard_content;
use self::history::HistoryState;
use self::sync::TransportState;
use self::sync_lock::MutexExt;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::LinuxHardwareDescriptor;
use crate::host::clipboard::ClipboardMonitor;
use crate::host::config::AppConfig;
use crate::host::storage::ClipboardRecord;
use crate::host::storage::Database;
use crate::runtime::sync_state::MilinkClient;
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
mod clipboard_source;
pub(crate) mod clipboard_store;
pub(crate) use self::clipboard_store as clipboard;
pub(crate) mod control_plane;
mod history;
mod host_adapter;
mod driver_factory;
mod identity_provider;
mod notifications;
pub mod plugins;
#[cfg(test)]
mod plugins_mirror_tests;
pub mod service_bus;
mod service_events;
mod service_registration;
mod session_bindings;
mod service_threads;
mod native_remote;
mod native_activity;
mod native_clipboard;
pub(crate) mod sync;
pub(crate) mod sync_lock;

pub use self::service_bus::{XiaomiInboundClipboardEvent, XiaomiServiceMessage};
const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MIN_HISTORY_TTL_SECONDS: i64 = 60 * 60;
const MAX_HISTORY_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
const RUNTIME_RECORD_ID_START: i64 = 1_000_000_000_000_000;
const XIAOMI_EVENT_DEDUP_WINDOW: Duration = Duration::from_secs(4);
const MAX_RECENT_XIAOMI_EVENTS: usize = 64;

static PROCESS_RUNTIME: std::sync::OnceLock<Arc<Runtime>> = std::sync::OnceLock::new();

/// 发布当前进程持有的 [`Runtime`] 句柄，使 UI 前端、插件回调与文件传输上报器能够零 IPC 开销直接访问。
pub(crate) fn set_process_runtime(runtime: &Arc<Runtime>) {
    let _ = PROCESS_RUNTIME.set(Arc::clone(runtime));
    let weak = Arc::downgrade(runtime);
    crate::host::notify::install_notification_policy(Box::new(move || weak.upgrade().is_some_and(|rt| rt.notifications_enabled())));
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
    stop: service_bus::ServiceStopToken,
    sdk_generation: u64,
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
    pub(crate) service_bus: Arc<service_bus::RuntimeServiceBus>,
    pub(crate) session_bindings: Mutex<Option<crate::continuity::session::bindings::SessionBindings>>,
    p2p_driver: Arc<crate::platform::wifi_p2p::PlatformWifiP2pDriver>,
    p2p_policy: Arc<crate::continuity::transport::p2p::P2pPolicy>,
    engine: Arc<interconnect_core::sdk::InterconnectEngine>,
    /// 受 `config_write_lock` 保护的唯一权威配置状态；其余原子字段仅为热读镜像。
    config_state: Mutex<AppConfig>,
    config_write_lock: Mutex<()>,
    sdk_host: Arc<host_adapter::ApplicationHostAdapter>,
    identity_provider: Arc<identity_provider::ApplicationIdentityProvider>,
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
    clipboard_sync_enabled: AtomicBool,
    pub(crate) file_transfer: Arc<crate::services::file_transfer::FileTransferEngine>,
    /// 手机互传服务一次只接受一个发送任务，跨批次也必须串行。
    mishare_send_lock: Mutex<()>,
    /// 由插件宿主承载的业务服务（`shared_channel`、`deviceprofile` 等）。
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
    /// 打开隔离的本地存储与状态，不启动后台线程也不访问系统剪贴板；由宿主显式决定何时启动运行时。
    pub(crate) fn open(data_dir: &Path) -> anyhow::Result<Arc<Self>> {
        let config = AppConfig::load_or_default(data_dir.to_path_buf());
        let db = Arc::new(Database::open(&config.db_path())?);
        if !config.persist_clipboard_history {
            db.clear_all_history()?;
            clear_ephemeral_clipboard_content(&config.data_dir)?;
        }
        db.clean_expired(config.ttl_seconds)?;
        let local_lyra_device_id = LinuxDeviceProfile::load_or_create(
            &BootstrapPaths::for_data_dir(&config.data_dir).profile,
            &LinuxHardwareDescriptor::from(crate::host::device_descriptor::hardware_identity_strings()),
        )
        .ok()
        .map(|profile| profile.device_id_short_hex());
        let runtime = Self::from_parts(
            config,
            db,
            local_lyra_device_id,
        )?;
        runtime.spawn_adapter_info_refresher();
        Ok(runtime)
    }

    fn from_parts(
        config: AppConfig,
        db: Arc<Database>,
        local_lyra_device_id: Option<String>,
    ) -> anyhow::Result<Arc<Self>> {
        let client = MilinkClient::new();
        let monitor = ClipboardMonitor::new();
        let persist_clipboard_history = config.persist_clipboard_history;
        let ttl_seconds = config.ttl_seconds;
        let download_dir = config.resolved_download_dir();
        let file_transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(
            download_dir,
            &config.data_dir,
        ));
        let service_bus = Arc::new(service_bus::RuntimeServiceBus::default());
        // 每个 Runtime 仅挂载一次插件业务服务并发布宿主实例，供同步会话分发器直接调用。
        let plugin_host = crate::runtime::plugins::PluginHost::with_data_dir(
            config.device_id.clone(),
            config.device_name.clone(),
            &config.data_dir,
            service_bus.clone(),
        );
        crate::services::file_transfer::channel_adapter::register(&plugin_host.registry, file_transfer.clone())?;
        if let Some(ref lyra_id) = local_lyra_device_id {
            if !lyra_id.trim().is_empty() {
                plugin_host.remote_file.set_local_device_id(lyra_id.trim());
            }
        }
        let cross_device_flow_enabled = config.cross_device_flow_enabled;
        let notification_relay_enabled = config.notification_relay_enabled;
        let mirror_relay_enabled = config.mirror_relay_enabled;
        file_transfer.set_inbound_enabled(cross_device_flow_enabled);
        plugin_host.registry.set_enabled("miShareBasic", cross_device_flow_enabled)?;
        plugin_host.registry.set_enabled("CrossFileShare", cross_device_flow_enabled)?;
        plugin_host
            .notify_trans
            .set_relay_enabled(cross_device_flow_enabled && notification_relay_enabled);
        plugin_host.registry.set_enabled("NotificationTrans", cross_device_flow_enabled && notification_relay_enabled)?;
        plugin_host.set_mirror_relay_enabled(cross_device_flow_enabled && mirror_relay_enabled);
        let clipboard_sync_enabled = config.clipboard_sync_enabled;
        plugin_host.registry.set_enabled("universalClipboard", cross_device_flow_enabled && clipboard_sync_enabled)?;
        let config_state = Mutex::new(config.clone());
        let p2p_driver = Arc::new(crate::platform::wifi_p2p::PlatformWifiP2pDriver::default());
        let sdk_host = Arc::new(host_adapter::ApplicationHostAdapter::new(
            &config,
            local_lyra_device_id.as_deref(),
            p2p_driver.clone(),
        ));
        let credential = Arc::new(Mutex::new(None));
        let identity_provider = Arc::new(identity_provider::ApplicationIdentityProvider {
            data_dir: config.data_dir.clone(),
            host: sdk_host.clone(),
            credential: credential.clone(),
        });
        let mut engine_config = interconnect_core::sdk::EngineConfig::new(config.data_dir.clone());
        // 桌面默认由 SDK 原生 Engine 独占 WLAN、发现及 BLE 角色，不启动旧 WLAN 服务。
        engine_config.network.manage_wlan = true;
        engine_config.network.p2p_preference = crate::continuity::transport::p2p::P2pPreference::parse(
            &std::env::var("MISHARE_P2P").unwrap_or_default(),
        );
        let engine = Arc::new(interconnect_core::sdk::InterconnectEngine::with_registry(
            engine_config,
            sdk_host.clone(),
            identity_provider.clone(),
            interconnect_core::sdk::DriverSet { ble: None, wifi_p2p: Some(p2p_driver.clone()) },
            plugin_host.registry.clone(),
            plugin_host.route_policy(),
        )?);
        crate::runtime::driver_factory::register_ble_extensions(&engine, p2p_driver.clone())?;
        plugin_host.bind_native_engine(&engine);
        crate::services::notify_trans::topic_handler::register(&engine, plugin_host.notify_trans.clone())?;
        let p2p_policy = engine.p2p_policy();
        let ble_roles = engine.ble_roles();
        plugin_host.invalidate_sessions();
        let runtime = Arc::new(Self {
            service_bus,
            session_bindings: Mutex::new(None),
            p2p_driver,
            p2p_policy,
            engine,
            plugin_host,
            notification_icons: crate::host::app_icon_cache::AppIconCache::new(&config.data_dir),
            notifications_enabled: AtomicBool::new(config.notifications_enabled),
            tray_flash_enabled: AtomicBool::new(config.tray_flash_enabled),
            cross_device_flow_enabled: AtomicBool::new(cross_device_flow_enabled),
            notification_relay_enabled: AtomicBool::new(notification_relay_enabled),
            mirror_relay_enabled: AtomicBool::new(mirror_relay_enabled),
            spoof_as_pad: AtomicBool::new(config.spoof_as_pad),
            clipboard_sync_enabled: AtomicBool::new(clipboard_sync_enabled),
            config,
            config_state,
            config_write_lock: Mutex::new(()),
            sdk_host,
            identity_provider,
            local_lyra_device_id,
            file_transfer,
            mishare_send_lock: Mutex::new(()),
            last_error: Mutex::new(None),
            ringfind_timeout_generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            account: AccountState {
                same_account_hash: Mutex::new(None),
                credential,
                credential_update: Mutex::new(()),
                bootstrap_epoch: Arc::new(Default::default()),
                session_generation: AtomicU64::new(0),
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
                tray_flash_requested: AtomicBool::new(false),
                restore_state: Mutex::new(Default::default()),
                screen_locked: AtomicBool::new(false),
                pending_screen_lock_events: Mutex::new(VecDeque::new()),
            },
            transport: TransportState {
                lifecycle: Mutex::new(()),
                client: Mutex::new(client),
                discovery: Mutex::new(None),
                ble_roles,
                ble_refresh_tx: Mutex::new(None),
                ble_native_fetch_tx: Mutex::new(None),
                connected_xiaomi_devices: Mutex::new(HashSet::new()),
                sdk_peer_aliases: Mutex::new(std::collections::HashMap::new()),
                ble_authenticated_devices: Mutex::new(HashSet::new()),
                ble_device_addresses: Mutex::new(std::collections::HashMap::new()),
                ble_admission: Mutex::new(None),
                ble_learned_d2d: Mutex::new(std::collections::HashMap::new()),
                xiaomi_inbound: Mutex::new(None),
                service_running: AtomicBool::new(false),
                service_start_count: AtomicU64::new(0),
                service_requested: AtomicBool::new(false),
                mishare_tcp_started: AtomicBool::new(false),
                ble_run_state: Default::default(),
                ble_clipboard_ready: AtomicBool::new(false),
                ble_sequence_id: std::sync::atomic::AtomicU8::new(0),
                ble_topic_sequence: std::sync::atomic::AtomicU8::new(0),
                ble_adv_iv: std::sync::atomic::AtomicU16::new(1),
                ble_long_text_refusals: AtomicU64::new(0),
            },
        });
        runtime.register_native_clipboard()?;
        runtime.plugin_host.notify_trans.set_notification_sink(Arc::new(plugins::DesktopNotificationSink(Arc::downgrade(&runtime))));
        Ok(runtime)
    }

    pub(crate) fn set_last_error(self: &Arc<Self>, error: impl Into<String>) {
        *self.last_error.lock_or_recover() = Some(error.into());
    }

    pub(crate) fn device_name(&self) -> String {
        self.config_state.lock_or_recover().device_name.clone()
    }

    pub(crate) fn max_history(&self) -> usize {
        self.config.max_history.clamp(1, 500)
    }

    pub(crate) fn clipboard_sync_enabled(&self) -> bool {
        self.clipboard_sync_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn mishare_save_dir(&self) -> Option<String> {
        self.config_state.lock_or_recover().mishare_save_dir.clone()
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


    /// 获取当前运行代次的中心角色链接入口。
    pub(crate) fn ble_central(&self) -> Option<Arc<interconnect_core::sdk::ble::BleSessionManager>> {
        self.engine.ble_sessions()
    }

    /// 当前是否已挂载可用 BLE 适配器句柄。
    pub(crate) fn has_ble_central(&self) -> bool {
        self.transport.ble_roles.link().is_some()
    }

    /// 安排可取消的 30 秒远端响铃自动超时任务（复用共享 Tokio 运行时，无裸 OS 线程睡眠）。
    pub(crate) fn schedule_ringfind_timeout(self: &Arc<Self>) {
        let generation = self
            .ringfind_timeout_generation
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        let runtime = Arc::clone(self);
        crate::host::async_rt::spawn(async move {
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

    /// 进程内唯一配置写入口：在 `config_write_lock` 下原子更新权威 `config_state`、落盘并同步全部热读缓存。
    pub(crate) fn update_config(
        &self,
        update: impl FnOnce(&mut AppConfig),
    ) -> anyhow::Result<AppConfig> {
        let _guard = self.config_write_lock.lock_or_recover();
        let mut next = self.config_state.lock_or_recover().clone();
        update(&mut next);
        next.save()?;
        self.history
            .history_persistence
            .store(next.persist_clipboard_history, Ordering::Release);
        self.history
            .history_ttl_seconds
            .store(next.ttl_seconds, Ordering::Release);
        self.notifications_enabled
            .store(next.notifications_enabled, Ordering::Release);
        self.tray_flash_enabled
            .store(next.tray_flash_enabled, Ordering::Release);
        self.cross_device_flow_enabled
            .store(next.cross_device_flow_enabled, Ordering::Release);
        self.notification_relay_enabled
            .store(next.notification_relay_enabled, Ordering::Release);
        self.mirror_relay_enabled
            .store(next.mirror_relay_enabled, Ordering::Release);
        self.spoof_as_pad
            .store(next.spoof_as_pad, Ordering::Release);
        self.clipboard_sync_enabled
            .store(next.clipboard_sync_enabled, Ordering::Release);
        *self.config_state.lock_or_recover() = next.clone();
        self.sdk_host.update_config(&next);
        self.engine.set_service_enabled("universalClipboard", next.cross_device_flow_enabled && next.clipboard_sync_enabled)?;
        self.engine.set_service_enabled("miShareBasic", next.cross_device_flow_enabled)?;
        self.engine.set_service_enabled("CrossFileShare", next.cross_device_flow_enabled)?;
        crate::services::clipboard::topic_handler::set_enabled(&self.engine, next.cross_device_flow_enabled && next.clipboard_sync_enabled)?;
        self.engine.notify_host_changed()?;
        Ok(next)
    }

    pub(crate) fn set_device_name(self: &Arc<Self>, device_name: &str) -> anyhow::Result<()> {
        let device_name = AppConfig::validate_device_name(device_name)?;
        if self.device_name() == device_name {
            return Ok(());
        }
        self.update_config(|config| config.device_name.clone_from(&device_name))?;
        self.plugin_host.set_local_device_name(&device_name);
        self.refresh_ble_device_advertisement();
        Ok(())
    }

    pub(crate) fn set_clipboard_sync_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.update_config(|config| config.clipboard_sync_enabled = enabled)?;
        if !enabled {
            self.clear_pending_screen_lock_events();
        }
        Ok(())
    }

    pub(crate) fn set_mishare_save_dir(&self, path: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(path)?;
        let path_str = path.to_string_lossy().into_owned();
        self.update_config(|config| config.mishare_save_dir = Some(path_str))?;
        self.file_transfer.set_download_dir(path.to_path_buf());
        Ok(())
    }

    pub(crate) fn notifications_enabled(&self) -> bool {
        self.notifications_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_notifications_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.update_config(|config| config.notifications_enabled = enabled)?;
        Ok(())
    }

    pub(crate) fn tray_flash_enabled(&self) -> bool {
        self.tray_flash_enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_tray_flash_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.update_config(|config| config.tray_flash_enabled = enabled)?;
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
        if let Err(error) = self.engine.set_service_enabled("NotificationTrans", master && self.notification_relay_enabled()) {
            tracing::warn!(%error, "更新通知 RPC 服务开关失败");
        }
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
        self.update_config(|config| config.cross_device_flow_enabled = enabled)?;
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
        self.update_config(|config| config.notification_relay_enabled = enabled)?;
        self.sync_flow_switches_to_services();
        if self.cross_device_flow_enabled() {
            self.refresh_ble_device_advertisement();
            self.request_ble_refresh();
        }
        Ok(())
    }

    /// 切换投屏与应用流转分项开关：关闭时立即停止活跃投屏会话并拒绝入站流转请求。
    pub(crate) fn set_mirror_relay_enabled(self: &Arc<Self>, enabled: bool) -> anyhow::Result<()> {
        self.update_config(|config| config.mirror_relay_enabled = enabled)?;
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
        self.update_config(|config| config.spoof_as_pad = enabled)?;
        self.ensure_realtime_service()?;
        self.refresh_ble_device_advertisement();
        self.request_ble_refresh();
        Ok(())
    }

    pub(crate) fn shutdown_daemon_runtime(self: &Arc<Self>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // 仅等待或接管当前实例名下的工作状态，确保关闭过程幂等。
        let _credential_update = self.account.credential_update.lock_or_recover();
        self.cancel_ringfind_timeout();
        self.account.bootstrap_epoch.invalidate();
        self.stop_unified_service();
        self.stop_clipboard_monitor();
        let _ = self.cleanup_ephemeral_history();
    }
}

pub(crate) fn runtime_build_id() -> &'static str {
    option_env!("CLIPBOARD_SYNC_BUILD_ID").unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod native_mode_tests {
    use super::*;

    #[test]
    fn desktop_runtime_defaults_to_sdk_owned_transport_before_start() {
        let dir = std::env::temp_dir().join(format!("native-runtime-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig::load_readonly(&dir);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let runtime = Runtime::from_parts(config, db, Some("CAFEBABE".into())).unwrap();
        assert!(runtime.engine.config().network.manage_wlan);
        assert_eq!(runtime.engine.snapshot().state, interconnect_core::sdk::EngineState::Created);
        assert!(runtime.engine.sessions().is_none());
        assert!(runtime.transport.xiaomi_inbound.lock().unwrap().is_none());
        assert!(runtime.session_bindings.lock().unwrap().is_none());
        assert!(runtime.engine.topics().is_enabled(&interconnect_core::sdk::TopicKey::Static(u32::from(crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID)))
            == (runtime.cross_device_flow_enabled() && runtime.clipboard_sync_enabled()));
        assert!(runtime.session_bindings().is_err(), "未启动时不能凭空装配独立的业务代次");
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn screen_locked_clipboard_event_cannot_replay_after_generation_stops() {
        let dir = std::env::temp_dir().join(format!("native-clipboard-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = AppConfig::load_readonly(&dir);
        config.cross_device_flow_enabled = true;
        config.clipboard_sync_enabled = true;
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let runtime = Runtime::from_parts(config, db, Some("CAFEBABE".into())).unwrap();
        runtime.set_screen_locked(true);
        let stop = interconnect_core::driver_api::StopToken::default();
        assert!(runtime.handle_xiaomi_clipboard_event(&stop, XiaomiInboundClipboardEvent {
            kind: "text".into(), text: "旧代次测试".into(), source_device_id: "A1B2C3D4".into(),
            source_device_name: "测试设备".into(), source_device_type: "phone".into(),
            path: String::new(), file_name: String::new(), mime_type: "text/plain".into(), sequence_id: 1, created_at_ms: 1,
        }));
        assert_eq!(runtime.clipboard.pending_screen_lock_events.lock().unwrap().len(), 1);
        stop.request_stop();
        assert_eq!(runtime.set_screen_locked(false), 0);
        assert!(runtime.daemon_history_records().unwrap().is_empty());
        drop(runtime);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
