//! 单进程运行时装配与生命周期管理。
//!
//! 本模块持有主引擎和按业务分配的身份实例，由同一 [`Runtime`] 管理，
//! 统一协调桌面宿主适配、身份提供、插件业务总线、剪贴板/历史存储及跨设备传输状态。
pub mod sync_state;

use self::account::AccountState;
use self::clipboard_store::ClipboardState;
use self::history::clear_ephemeral_clipboard_content;
use self::history::HistoryState;
use self::sync::TransportState;
use crate::application_events::{Changes, Domain};
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::HardwareDescriptor;
use crate::host::clipboard::ClipboardMonitor;
use crate::host::config::AppConfig;
use crate::host::lock_policy::{CacheMutex, CriticalMutex, CriticalRwLock, LatchMutex};
use crate::host::storage::Database;
use crate::runtime::sync_state::MilinkClient;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

mod account;
mod clipboard_source;
mod clipboard_delivery;
mod clipboard_publication;
mod configuration;
mod cloud_peer;
mod device_profile;
mod join_code;
pub(crate) mod clipboard_store;
pub(crate) use self::clipboard_store as clipboard;
pub(crate) mod control_plane;
pub(crate) mod radio_diagnostics;
mod history;
mod host_adapter;
mod driver_factory;
mod identity_provider;
mod identities;
mod notifications;
pub mod plugins;
#[cfg(test)]
mod plugins_mirror_tests;
pub mod service_bus;
mod service_events;
mod service_registration;
mod p2p_services;
mod service_threads;
mod sdk_errors;
mod native_remote;
mod native_activity;
mod native_clipboard;
mod ui_commands;
pub(crate) mod updater;
mod wifi_self_test;
pub(crate) use ui_commands::{CommandError, CommandResult};
pub(crate) mod sync;

pub use self::service_bus::{XiaomiInboundClipboardEvent, XiaomiServiceMessage};

struct XiaomiInboundService {
    handle: std::thread::JoinHandle<()>,
    stop: service_bus::ServiceStopToken,
    sdk_generation: u64,
}

/// 仅包含启动后不可变的实例参数，不镜像用户可动态修改的设置。
pub(crate) struct RuntimeStaticConfig {
    pub(crate) data_dir: std::path::PathBuf,
    pub(crate) device_id: String,
    pub(crate) sync_port: u16,
    pub(crate) poll_interval_ms: u64,
}

impl From<&AppConfig> for RuntimeStaticConfig {
    fn from(config: &AppConfig) -> Self {
        Self { data_dir: config.data_dir.clone(), device_id: config.device_id.clone(), sync_port: config.sync_port,
            poll_interval_ms: config.poll_interval_ms }
    }
}

pub(crate) struct Runtime {
    pub(crate) config: RuntimeStaticConfig,
    pub(crate) service_bus: Arc<service_bus::RuntimeServiceBus>,
    p2p_driver: Arc<crate::platform::wifi_p2p::PlatformWifiP2pDriver>,
    p2p_policy: Arc<interconnect_core::sdk::P2pPolicy>,
    pcmanager_lan_probe: Option<interconnect_core::sdk::LanFallbackProbeStatus>,
    engine: Arc<interconnect_core::sdk::InterconnectEngine>,
    lan_receiver: device_profile::lan_receiver::LanReceiver,
    identities: identities::IdentityManager,
    settings: Arc<configuration::Configuration>,
    sdk_host: Arc<host_adapter::ApplicationHostAdapter>,
    identity_provider: Arc<identity_provider::ApplicationIdentityProvider>,
    account: AccountState,
    history: HistoryState,
    clipboard: ClipboardState,
    transport: TransportState,
    last_error: CacheMutex<Option<String>>,
    pub(crate) file_transfer: Arc<crate::services::file_transfer::FileTransferEngine>,
    /// 手机互传服务一次只接受一个发送任务，跨批次也必须串行。
    mishare_send_lock: CriticalMutex<()>,
    /// 由插件宿主承载的业务服务（`shared_channel`、`deviceprofile` 等）。
    pub(crate) plugin_host: Arc<crate::runtime::plugins::PluginHost>,
    notification_icons: Arc<crate::host::app_icon_cache::AppIconCache>,
    device_images: Arc<crate::host::device_image_cache::DeviceImageCache>,
    updater: Arc<updater::RuntimeUpdater>,
    wifi_self_test: Arc<wifi_self_test::WifiSelfTestManager>,
    idle_memory: Arc<crate::host::memory::IdleMemoryCoordinator>,
    _idle_trim_hook: LatchMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 投屏触发本机身份认证起止时通知桌面 IPC 广播主窗口保序守卫的回调。
    mirror_unlock_guard_sink: LatchMutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>,
    closed: AtomicBool,
    pub(crate) changes: Arc<Changes>,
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

    /// 唤醒当前运行代次的 SDK 业务线程（若正在运行）。
    pub(crate) fn wake_business_loop(&self) {
        self.service_bus.wake_business_loop();
    }
    /// 打开隔离的本地存储与状态，不启动后台线程也不访问系统剪贴板；由宿主显式决定何时启动运行时。
    pub(crate) fn open(data_dir: &Path) -> anyhow::Result<Arc<Self>> {
        Self::open_internal(data_dir, false)
    }

    /// 打开供单元测试使用的隔离运行时：使用内存凭据库并跳过真实外部身份引导任务。
    #[cfg(test)]
    pub(crate) fn open_for_test(data_dir: &Path) -> anyhow::Result<Arc<Self>> {
        Self::open_internal(data_dir, true)
    }

    fn open_internal(data_dir: &Path, test_isolation: bool) -> anyhow::Result<Arc<Self>> {
        let config = AppConfig::load_or_default(data_dir.to_path_buf());
        if !test_isolation {
            crate::i18n::set_language_preference(config.language);
        }
        let _ = crate::services::clipboard::history::clear_outbound_staging_dir(&config.data_dir);
        let db = Arc::new(Database::open(&config.db_path())?);
        if !config.persist_clipboard_history {
            db.clear_all_history()?;
            clear_ephemeral_clipboard_content(&config.data_dir)?;
        }
        db.clean_expired(config.ttl_seconds)?;
        let local_lyra_device_id = if config.device_mode.is_independent() {
            None
        } else {
            LinuxDeviceProfile::load_or_create(
                &BootstrapPaths::for_data_dir(&config.data_dir).profile,
                &HardwareDescriptor::from(crate::host::device_descriptor::hardware_identity_strings()),
            ).ok().map(|profile| profile.device_id_short_hex())
        };
        let runtime = Self::from_parts_inner(
            config,
            db,
            local_lyra_device_id,
            test_isolation,
        )?;
        if !test_isolation {
            runtime.spawn_adapter_info_refresher();
        }
        Ok(runtime)
    }

    #[cfg(test)]
    fn from_parts(
        config: AppConfig,
        db: Arc<Database>,
        local_lyra_device_id: Option<String>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::from_parts_inner(config, db, local_lyra_device_id, true)
    }

    fn from_parts_inner(
        config: AppConfig,
        db: Arc<Database>,
        local_lyra_device_id: Option<String>,
        test_isolation: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let mut engine_config = interconnect_core::sdk::EngineConfig::new(config.data_dir.clone());
        // 桌面默认由 SDK 原生 Engine 独占 WLAN、发现及 BLE 角色，不启动旧 WLAN 服务。
        engine_config.network.manage_wlan = true;
        engine_config.network.p2p_preference = interconnect_core::sdk::P2pPreference::parse(
            &std::env::var("MISHARE_P2P").unwrap_or_default(),
        );
        Self::from_parts_with_engine_inner(
            config,
            db,
            local_lyra_device_id,
            engine_config,
            None,
            test_isolation,
        )
    }

    #[cfg(test)]
    fn from_parts_with_engine(
        config: AppConfig,
        db: Arc<Database>,
        local_lyra_device_id: Option<String>,
        engine_config: interconnect_core::sdk::EngineConfig,
        ble_factory: Option<Arc<dyn interconnect_core::sdk::ble::BleDriverFactory>>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::from_parts_with_engine_inner(
            config,
            db,
            local_lyra_device_id,
            engine_config,
            ble_factory,
            true,
        )
    }

    fn from_parts_with_engine_inner(
        config: AppConfig,
        db: Arc<Database>,
        local_lyra_device_id: Option<String>,
        engine_config: interconnect_core::sdk::EngineConfig,
        ble_factory: Option<Arc<dyn interconnect_core::sdk::ble::BleDriverFactory>>,
        test_isolation: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let client = MilinkClient::new();
        let monitor = ClipboardMonitor::new();
        let download_dir = config.resolved_download_dir();
        let file_transfer = Arc::new(crate::services::file_transfer::FileTransferEngine::new(
            download_dir,
            &config.data_dir,
        ));
        let service_bus = Arc::new(service_bus::RuntimeServiceBus::default());
        // 每个 Runtime 仅挂载一次插件业务服务并发布宿主实例，供同步会话分发器直接调用。
        let plugin_host = crate::runtime::plugins::PluginHost::with_data_dir_for_mode(
            config.device_id.clone(),
            config.device_name.clone(),
            &config.data_dir,
            service_bus.clone(),
            config.device_mode,
        );
        let pcmanager_lan_probe = if !test_isolation
            && engine_config.network.p2p_preference == interconnect_core::sdk::P2pPreference::Auto
        {
            crate::services::file_transfer::channel_adapter::pcmanager_probe_from_env(
                std::env::var("MISHARE_PCMANAGER_LAN_PROBE").ok().as_deref(),
            )
        } else {
            None
        };
        crate::services::file_transfer::channel_adapter::register(
            &plugin_host.registry,
            file_transfer.clone(),
        )?;
        let initial_direct_mode = config.network_direct.wifi_direct_mode(config.device_mode);
        let initial_advanced = config.network_direct.network_advanced(config.device_mode);
        let initial_prefer_lan = initial_direct_mode
            == crate::host::device_profile::WifiDirectMode::LanOnly
            || initial_advanced.prefer_lan_when_concurrent;
        crate::services::file_transfer::channel_adapter::configure(
            &plugin_host.registry,
            config.device_mode,
            pcmanager_lan_probe,
        )?;
        crate::services::mirror::channel_adapter::configure_wlan_profile(
            &plugin_host.registry,
            config.device_mode,
            initial_prefer_lan,
        )?;
        if let Some(ref lyra_id) = local_lyra_device_id {
            if !lyra_id.trim().is_empty() {
                plugin_host.remote_file.set_local_device_id(lyra_id.trim());
                plugin_host.set_notification_id(lyra_id.trim().to_owned());
            }
        }
        file_transfer.set_inbound_enabled(config.cross_device_flow_enabled);
        file_transfer.set_device_mode(config.device_mode);
        service_registration::configure_identity(&plugin_host, &config)?;
        let settings = Arc::new(configuration::Configuration::new(config.clone()));
        let p2p_driver = crate::platform::wifi_p2p::PlatformWifiP2pDriver::default();
        #[cfg(all(target_os = "windows", not(test)))]
        let p2p_driver = if std::env::var("MISHARE_WINDOWS_VIRTUAL_GO").as_deref() == Ok("0") {
            p2p_driver.without_virtual_go()
        } else {
            p2p_driver
        };
        let p2p_driver = Arc::new(p2p_driver);
        let sdk_host = Arc::new(host_adapter::ApplicationHostAdapter::new(
            &config,
            local_lyra_device_id.as_deref(),
            p2p_driver.clone(),
        ).with_transfer(settings.clone(), &file_transfer));
        let credential = Arc::new(CriticalMutex::new(None, "账号授权凭据"));
        let identity_provider = Arc::new(identity_provider::ApplicationIdentityProvider {
            data_dir: config.data_dir.clone(),
            host: sdk_host.clone(),
            credential: credential.clone(),
        });
        let engine = Arc::new(interconnect_core::sdk::InterconnectEngine::with_registry(
            engine_config,
            sdk_host.clone(),
            identity_provider.clone(),
            interconnect_core::sdk::DriverSet { ble: None, wifi_p2p: Some(p2p_driver.clone()) },
            plugin_host.registry.clone(),
            plugin_host.route_policy(),
        )?);
        if let Some(factory) = ble_factory {
            engine.register_ble_driver_factory(factory)?;
        } else if !test_isolation {
            crate::runtime::driver_factory::register_ble_extensions(&engine, p2p_driver.clone(), sdk_host.clone())?;
        }
        plugin_host.bind_native_engine(&engine);
        crate::services::notify_trans::topic_handler::register(&engine, plugin_host.notify_trans.clone())?;
        let p2p_policy = engine.p2p_policy();
        p2p_policy.rate_coordinator().set_settings(initial_advanced);
        file_transfer.set_rate_coordinator(Arc::clone(p2p_policy.rate_coordinator()));
        plugin_host.bind_mirror_p2p_hooks(p2p_driver.clone(), p2p_policy.clone());
        let ble_roles = engine.ble_roles();
        plugin_host.invalidate_sessions();
        let changes = Arc::new(Changes::default());
        let progress = changes.clone();
        file_transfer.observe_progress(move |id| match id {
            Some(id) => progress.transfer(id),
            None => progress.notify(Domain::Transfer),
        });
        let hotspot = changes.clone();
        plugin_host.hotspot.observe_state(move || hotspot.notify(Domain::Hotspot));
        let ring = changes.clone();
        plugin_host.ringfind.impl_handle().observe_state(move || ring.notify(Domain::Ring));
        let mirror = changes.clone();
        let cast_for_stream = Arc::downgrade(&plugin_host.cast);
        plugin_host.cast.observe_state(move || {
            mirror.notify(Domain::Mirror);
            if let Some(cast) = cast_for_stream.upgrade() {
                cast.try_notify_streaming_state();
            }
        });
        let icons = changes.clone();
        let notification_icons = crate::host::app_icon_cache::AppIconCache::new(&config.data_dir, move || {
            icons.notify(Domain::Notification);
            icons.notify(Domain::Mirror);
        });
        let recent_icons = notification_icons.clone();
        let recent_changes = changes.clone();
        plugin_host.mirror_cast.observe_recent_apps(move |_peer, entries| {
            for entry in entries {
                if !entry.icon_bytes.is_empty() {
                    let _ = recent_icons.store_bytes(&entry.package_name, &entry.icon_bytes);
                }
            }
            recent_changes.notify(Domain::Mirror);
        });
        #[cfg(test)]
        let idle_memory = if test_isolation {
            crate::host::memory::IdleMemoryCoordinator::new_isolated()
        } else {
            Arc::clone(crate::host::memory::IdleMemoryCoordinator::global())
        };
        #[cfg(not(test))]
        let idle_memory = {
            let _ = test_isolation;
            Arc::clone(crate::host::memory::IdleMemoryCoordinator::global())
        };
        let runtime = Arc::new(Self {
            service_bus,
            p2p_driver,
            p2p_policy,
            engine: engine.clone(),
            lan_receiver: Default::default(),
            identities: Default::default(),
            plugin_host,
            notification_icons,
            device_images: crate::host::device_image_cache::DeviceImageCache::new(&config.data_dir),
            updater: Arc::new(updater::RuntimeUpdater::new(&config.data_dir)),
            wifi_self_test: Arc::new(wifi_self_test::WifiSelfTestManager::default()),
            idle_memory: Arc::clone(&idle_memory),
            _idle_trim_hook: LatchMutex::new(None),
            mirror_unlock_guard_sink: LatchMutex::new(None),
            config: RuntimeStaticConfig::from(&config),
            settings: settings.clone(),
            sdk_host,
            identity_provider,
            pcmanager_lan_probe,
            file_transfer,
            mishare_send_lock: CriticalMutex::new((), "互传发送串行锁"),
            last_error: CacheMutex::new(None, "运行时诊断"),
            closed: AtomicBool::new(false),
            changes,
            account: AccountState::new(&config, db.clone(), credential, test_isolation),
            history: HistoryState::new(db, config.data_dir.clone(), config.max_history, settings.clone()),
            clipboard: ClipboardState {
                monitor: CriticalMutex::new(monitor, "系统剪贴板监听器"),
                clipboard_monitor_running: AtomicBool::new(false),
                clipboard_monitor_thread: CriticalMutex::new(None, "剪贴板监听线程"),
                clipboard_polling_suspended: AtomicBool::new(false),
                recent_xiaomi_events: CacheMutex::new(
                    clipboard_delivery::ClipboardDeliveryBook::default(),
                    "剪贴板近期去重缓存",
                ),
                outbound: clipboard_publication::ClipboardPublisher::new(engine, settings),
                tray_flash_requested: AtomicBool::new(false),
                tray_flash_changed: tokio::sync::Notify::new(),
                restore_state: CacheMutex::new_default("剪贴板恢复状态"),
                screen_locked: AtomicBool::new(false),
                pending_screen_lock_events: CacheMutex::new(
                    VecDeque::new(),
                    "锁屏暂存剪贴板事件",
                ),
            },
            transport: TransportState {
                lifecycle: CriticalMutex::new((), "互联服务生命周期"),
                client,
                ble_roles,
                ble_outbound_clipboard: Default::default(),
                mishare_tcp_listener: CriticalMutex::new(Default::default(), "互传 TCP 监听"),
                service_requested: AtomicBool::new(false),
                service_start_count: AtomicU64::new(0),
                ble_long_text_refusals: AtomicU64::new(0),
                #[cfg(target_os = "macos")]
                hotspot_return: LatchMutex::new(None),
                xiaomi_inbound: CriticalMutex::new(None, "小米入站服务"),
                generation: CriticalRwLock::new(None, "服务运行代次"),
            },
        });
        if config.device_mode.is_independent() {
            runtime.replace_plugin_identity();
        }
        runtime.register_native_clipboard()?;
        let weak_runtime = Arc::downgrade(&runtime);
        let trim_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(owner) = weak_runtime.upgrade() {
                if !owner.is_closed() {
                    owner.trim_idle_memory();
                }
            }
        });
        idle_memory.register_trim_hook(Arc::downgrade(&trim_hook));
        runtime._idle_trim_hook.with(|slot| *slot = Some(trim_hook));
        runtime.plugin_host.notify_trans.set_notification_sink(Arc::new(plugins::DesktopNotificationSink(Arc::downgrade(&runtime))));
        let weak_unlock = Arc::downgrade(&runtime);
        runtime
            .plugin_host
            .mirror_cast
            .set_unlock_request_callback(Arc::new(move |peer_id, source| {
                if let Some(owner) = weak_unlock.upgrade() {
                    owner.spawn_mirror_unlock_async(peer_id.to_owned(), source);
                }
            }));
        let weak_auth = Arc::downgrade(&runtime);
        let armed_peers: LatchMutex<std::collections::HashSet<String>> =
            LatchMutex::new(std::collections::HashSet::new());
        runtime
            .plugin_host
            .trust_service
            .set_local_auth_observer(Arc::new(move |peer_id, event| {
                use crate::services::trust_service::LocalAuthLifecycle;
                let Some(owner) = weak_auth.upgrade() else {
                    return;
                };
                let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
                if key.is_empty() {
                    return;
                }
                match event {
                    LocalAuthLifecycle::Started => {
                        if !owner.plugin_host.mirror_cast.is_mirror_unlock_active(peer_id) {
                            return;
                        }
                        let should_enable = armed_peers.with(|armed| {
                            let was_empty = armed.is_empty();
                            armed.insert(key);
                            was_empty && !armed.is_empty()
                        });
                        if should_enable {
                            owner.notify_mirror_unlock_guard(true);
                        }
                    }
                    LocalAuthLifecycle::Finished => {
                        let (was_armed, should_disable) = armed_peers.with(|armed| {
                            let removed = armed.remove(&key);
                            (removed, removed && armed.is_empty())
                        });
                        if !was_armed {
                            return;
                        }
                        // 本机 Touch ID 刚结束即刻触发投屏窗回焦，不等远端验签回包（零延迟），
                        // 并标记当前槽位已回焦以避免解锁结果返回后再二次递增代次。
                        owner
                            .plugin_host
                            .mirror_cast
                            .mark_mirror_unlock_focus_requested(peer_id);
                        owner
                            .plugin_host
                            .mirror_cast
                            .request_window_focus_for(peer_id);
                        if should_disable {
                            owner.notify_mirror_unlock_guard(false);
                        }
                    }
                }
            }));
        Ok(runtime)
    }

    /// 注册投屏解锁主窗口保序守卫回调（由守护进程装配层绑定到 IPC 广播）。
    pub(crate) fn set_mirror_unlock_guard_sink(&self, sink: Arc<dyn Fn(bool) + Send + Sync>) {
        self.mirror_unlock_guard_sink
            .with(|slot| *slot = Some(sink));
    }

    fn notify_mirror_unlock_guard(&self, active: bool) {
        if let Some(sink) = self.mirror_unlock_guard_sink.with(|slot| slot.clone()) {
            sink(active);
        }
    }

    pub(crate) fn set_last_error(self: &Arc<Self>, error: impl Into<String>) {
        *self.last_error.lock() = Some(error.into());
        self.changes.notify(Domain::Device);
    }

    fn service_changed(&self) {
        for domain in [Domain::Device, Domain::Mirror, Domain::Relay, Domain::Ring, Domain::Hotspot] {
            self.changes.notify(domain);
        }
    }

    fn account_changed(&self) {
        for domain in Domain::ALL {
            self.changes.notify(domain);
        }
    }

    pub(crate) fn device_name(&self) -> String {
        self.settings.read().map(|config| config.device_name.clone()).unwrap_or_else(|_| crate::paths::default_device_name().into())
    }

    pub(crate) fn clipboard_sync_enabled(&self) -> bool {
        self.settings.read().is_ok_and(|config| config.clipboard_sync_enabled)
    }

    pub(crate) fn mishare_save_dir(&self) -> Option<String> {
        self.settings.read().ok()?.mishare_save_dir.clone()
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
        self.changes.notify(Domain::Relay);
    }


    /// 获取当前运行代次的中心角色链接入口。
    pub(crate) fn ble_central(&self) -> Option<Arc<interconnect_core::sdk::ble::BleSessionManager>> {
        self.engine.ble_sessions()
    }

    /// 当前是否已挂载可用 BLE 适配器句柄。
    pub(crate) fn has_ble_central(&self) -> bool {
        self.transport.ble_roles.link().is_some()
    }


    /// 配置提交后同步宿主和服务注册表，再通知快照订阅者。
    pub(crate) fn update_config(
        &self,
        update: impl FnOnce(&mut AppConfig),
    ) -> anyhow::Result<AppConfig> {
        self.settings.update(update, |next| {
            let switching = self.device_mode() != next.device_mode;
            if let Err(error) = self.sdk_host.update_config(next) {
                self.engine.request_stop();
                return Err(error);
            }
            let clipboard_enabled = next.cross_device_flow_enabled && next.clipboard_sync_enabled;
            if switching {
                service_registration::configure_identity(&self.plugin_host, next)?;
            }
            self.sync_business_owners(next)?;
            if !clipboard_enabled {
                if let Some(publisher) = self.engine.ble_advertisement_publisher() {
                    // 并发关闭可能先撤销广播句柄，此时旧 A2 随代次一起释放。
                    let _ = publisher.publish_a2(Vec::new());
                }
            }
            self.engine.notify_host_changed()?;
            self.changes.notify(Domain::Settings);
            Ok(())
        })
    }

    pub(crate) fn set_device_name(self: &Arc<Self>, device_name: &str) -> anyhow::Result<()> {
        let device_name = AppConfig::validate_device_name(device_name)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        if self.device_name() == device_name {
            return Ok(());
        }
        self.update_config(|config| config.device_name.clone_from(&device_name))?;
        self.plugin_host.set_local_device_name(&device_name);
        if let Some(name) = self.business_device_name(crate::host::device_profile::Business::Mirror) {
            self.plugin_host.mirror_cast.set_local_device_name(&name);
        }
        {
            let _lifecycle = self.transport.lifecycle.lock()?;
            self.refresh_lan_receiver();
        }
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

    pub(crate) fn tray_flash_enabled(&self) -> bool {
        self.settings.read().is_ok_and(|config| config.tray_flash_enabled)
    }

    pub(crate) fn set_tray_flash_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.update_config(|config| config.tray_flash_enabled = enabled)?;
        self.clipboard.tray_flash_changed.notify_one();
        Ok(())
    }

    /// 读取当前持久化的应用语言偏好。
    pub(crate) fn language(&self) -> crate::i18n::LanguagePreference {
        self.settings
            .read()
            .map(|config| config.language)
            .unwrap_or_default()
    }

    /// 持久化应用语言偏好、同步当前进程语言镜像并通知设置与托盘订阅者。
    pub(crate) fn set_language(
        &self,
        language: crate::i18n::LanguagePreference,
    ) -> anyhow::Result<()> {
        self.update_config(|config| config.language = language)?;
        #[cfg(not(test))]
        {
            crate::i18n::set_language_preference(language);
            if let Err(err) = crate::host::windows_context_menu::sync_if_enabled() {
                tracing::warn!(%err, "切换语言后同步 Windows 右键互传菜单文案失败");
            }
        }
        self.clipboard.tray_flash_changed.notify_one();
        Ok(())
    }

    pub(crate) fn cross_device_flow_enabled(&self) -> bool {
        self.settings.read().is_ok_and(|config| config.cross_device_flow_enabled)
    }

    pub(crate) fn notification_relay_enabled(&self) -> bool {
        self.settings.read().is_ok_and(|config| config.notification_relay_enabled)
            && self.business_mode(crate::host::device_profile::Business::Notification).is_some()
    }

    pub(crate) fn mirror_relay_enabled(&self) -> bool {
        self.settings.read().is_ok_and(|config| config.mirror_relay_enabled)
            && self.business_mode(crate::host::device_profile::Business::Mirror).is_some()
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
    }

    /// 终止全部活跃的投屏/应用流转会话并恢复手机扬声器外放。
    pub(crate) fn stop_all_mirror_sessions(&self) {
        self.plugin_host.mirror_cast.retire_displays("");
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
            self.p2p_policy.revoke_active_p2p_sessions();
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
        self.changes.notify(Domain::Relay);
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
        self.changes.notify(Domain::Mirror);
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
        self.device_mode() == crate::host::device_profile::DeviceMode::XiaomiPad
    }

    pub(crate) fn set_spoof_as_pad(self: &Arc<Self>, enabled: bool) -> anyhow::Result<()> {
        use crate::host::device_profile::DeviceMode;
        // 旧界面只认识平板开关。回写已关闭状态时不能把独立身份意外切回小米电脑。
        if !enabled && !self.spoof_as_pad() {
            return Ok(());
        }
        self.set_device_mode(if enabled { DeviceMode::XiaomiPad } else { DeviceMode::XiaomiPc })
    }

    /// 订阅当前活跃交互客户端（主窗口与确认弹窗）数量变化。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn subscribe_interactive_clients(&self) -> tokio::sync::watch::Receiver<usize> {
        self.idle_memory.subscribe_interactive_clients()
    }

    /// 登记一个活跃交互客户端连接，返回 RAII 守卫在连接断开时自动递减计数并协调空闲回收。
    pub(crate) fn enter_interactive_client(
        &self,
    ) -> crate::host::memory::InteractiveClientGuard {
        self.idle_memory.enter_interactive_client()
    }

    /// 在无交互界面连接时主动收紧后台运行时的非必要缓存占用。
    pub(crate) fn trim_idle_memory(&self) {
        self.history.trim_idle_memory();
        self.clipboard.outbound.trim_idle_memory();
    }

    pub(crate) fn shutdown_daemon_runtime(self: &Arc<Self>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // 仅等待或接管当前实例名下的工作状态，确保关闭过程幂等。
        self.account.credential_update.teardown(|_| {
            self.plugin_host.ringfind.impl_handle().clear_remote();
            self.account.bootstrap_epoch.invalidate();
            crate::services::notify_trans::mipush_cloud::deactivate_account_session(&self.plugin_host.notify_trans.cloud);
            self.stop_unified_service();
            self.stop_clipboard_monitor();
            let _ = self.cleanup_ephemeral_history();
            self.service_changed();
        });
    }
}

pub(crate) fn runtime_build_id() -> &'static str {
    option_env!("INTERCONNECT_BUILD_ID").unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod native_mode_tests {
    use super::*;
    use std::sync::Mutex;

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
        assert!(runtime.transport.generation.read().unwrap().is_none());
        assert!(runtime.engine.topics().is_enabled(&interconnect_core::sdk::TopicKey::Static(u32::from(crate::services::clipboard::topic_wire::UNIVERSAL_CLIPBOARD_TOPIC_ID)))
            == (runtime.cross_device_flow_enabled() && runtime.clipboard_sync_enabled()));
        assert!(runtime.p2p_client().is_err(), "未启动时不能凭空装配独立的业务代次");
        assert!(!runtime.is_screen_locked());
        runtime.set_screen_locked(true);
        assert!(runtime.is_screen_locked());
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
            path: String::new(), file_name: String::new(), mime_type: "text/plain".into(), sequence_id: 1, sequence_known: true, created_at_ms: 1,
        }));
        assert_eq!(runtime.clipboard.pending_screen_lock_events.lock().len(), 1);
        stop.request_stop();
        assert_eq!(runtime.set_screen_locked(false), 0);
        assert!(runtime.daemon_history_records().unwrap().is_empty());
        runtime.shutdown_daemon_runtime();
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct BlockingFirstOpenBleFactory {
        calls: std::sync::atomic::AtomicUsize,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl BlockingFirstOpenBleFactory {
        fn new() -> (Arc<Self>, std::sync::mpsc::Receiver<()>) {
            let (tx, rx) = std::sync::mpsc::channel();
            (
                Arc::new(Self {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    entered: Mutex::new(Some(tx)),
                }),
                rx,
            )
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Acquire)
        }
    }

    impl interconnect_core::sdk::ble::BleDriverFactory for BlockingFirstOpenBleFactory {
        fn open(
            &self,
        ) -> interconnect_core::driver_api::BoxFuture<
            '_,
            anyhow::Result<Arc<dyn interconnect_core::driver_api::BleDriver>>,
        > {
            let attempt = self.calls.fetch_add(1, Ordering::AcqRel);
            if attempt == 0 {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { anyhow::bail!("测试无硬件 BLE") })
            }
        }
    }

    fn open_test_runtime_with_ble_factory(
        prefix: &str,
        ble_factory: Arc<dyn interconnect_core::sdk::ble::BleDriverFactory>,
    ) -> (std::path::PathBuf, Arc<Runtime>) {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig::load_readonly(&dir);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let mut engine_config = interconnect_core::sdk::EngineConfig::new(dir.clone());
        engine_config.network.manage_wlan = true;
        engine_config.network.discovery_enabled = false;
        engine_config.network.bind_port = 0;
        let runtime = Runtime::from_parts_with_engine(
            config,
            db,
            Some("CAFEBABE".into()),
            engine_config,
            Some(ble_factory),
        )
        .unwrap();
        (dir, runtime)
    }

    #[test]
    fn start_unified_service_retries_when_identity_bootstrap_cancels_startup() {
        let (factory, entered_rx) = BlockingFirstOpenBleFactory::new();
        let (dir, runtime) =
            open_test_runtime_with_ble_factory("sdk-start-retry-fixture", factory.clone());
        runtime.sdk_host.replace_account(Some("fixture-account")).unwrap();
        runtime.engine.notify_host_changed().unwrap();
        assert_eq!(runtime.engine.snapshot().identity_revision, 2);

        let starter = Arc::clone(&runtime);
        let handle = std::thread::spawn(move || starter.start_unified_service());
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        runtime.sdk_host.identity_ready(None).unwrap();
        runtime.engine.notify_host_changed().unwrap();
        runtime.ensure_realtime_service().unwrap();

        handle.join().unwrap().unwrap();
        let snapshot = runtime.engine.snapshot();
        assert!(runtime.transport.service_requested.load(Ordering::Acquire));
        assert_eq!(snapshot.state, interconnect_core::sdk::EngineState::Running);
        assert_eq!(snapshot.identity_revision, 3);
        assert!(runtime
            .transport
            .generation
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|g| g.discovery.is_some()));
        assert_eq!(factory.call_count(), 2);

        runtime.shutdown_daemon_runtime();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn start_unified_service_does_not_retry_cancelled_start_after_shutdown() {
        let (factory, entered_rx) = BlockingFirstOpenBleFactory::new();
        let (dir, runtime) =
            open_test_runtime_with_ble_factory("sdk-start-shutdown-fixture", factory.clone());

        let starter = Arc::clone(&runtime);
        let handle = std::thread::spawn(move || starter.start_unified_service());
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        runtime.shutdown_daemon_runtime();

        assert!(handle.join().unwrap().is_err());
        assert_eq!(factory.call_count(), 1);
        assert!(!runtime.transport.service_requested.load(Ordering::Acquire));
        assert_eq!(
            runtime.engine.snapshot().state,
            interconnect_core::sdk::EngineState::Stopped
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn start_unified_service_does_not_retry_cancelled_start_when_host_poisoned() {
        let (factory, entered_rx) = BlockingFirstOpenBleFactory::new();
        let (dir, runtime) =
            open_test_runtime_with_ble_factory("sdk-start-poison-fixture", factory.clone());

        let starter = Arc::clone(&runtime);
        let handle = std::thread::spawn(move || starter.start_unified_service());
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = runtime.account.same_account_hash.lock().unwrap();
            panic!("模拟账号发现状态锁异常中断");
        }));
        runtime.engine.request_stop();

        assert!(handle.join().unwrap().is_err());
        assert_eq!(factory.call_count(), 1);
        assert!(!runtime.transport.service_requested.load(Ordering::Acquire));

        runtime.shutdown_daemon_runtime();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_unified_service_cancels_in_flight_startup_without_deadlock() {
        let (factory, entered_rx) = BlockingFirstOpenBleFactory::new();
        let (dir, runtime) =
            open_test_runtime_with_ble_factory("sdk-stop-in-flight-fixture", factory.clone());

        let starter = Arc::clone(&runtime);
        let handle = std::thread::spawn(move || starter.start_unified_service());
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        runtime.stop_unified_service();

        assert!(handle.join().unwrap().is_err());
        assert_eq!(factory.call_count(), 1);
        assert!(!runtime.transport.service_requested.load(Ordering::Acquire));
        assert_eq!(
            runtime.engine.snapshot().state,
            interconnect_core::sdk::EngineState::Stopped
        );

        runtime.start_unified_service().unwrap();
        assert!(runtime.transport.service_requested.load(Ordering::Acquire));
        assert_eq!(
            runtime.engine.snapshot().state,
            interconnect_core::sdk::EngineState::Running
        );
        assert_eq!(factory.call_count(), 2);

        runtime.shutdown_daemon_runtime();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finish_identity_bootstrap_from_tokio_worker_restarts_service_without_timeout() {
        use interconnect_core::driver_api::{
            BleAdapterInfo, BleAddress, BleAdvConfig, BleAdvertiseSession, BleCapabilities,
            BleDriver, BleEndpoint, BlePeerPolicy, BleScanConfig, BleScanSession, BoxFuture,
            ConnectionAdmission, GattConnection, GattConnectionId, GattConnector, GattNotification,
            GattPeripheralLifetime, GattPeripheralNotifier, GattPeripheralSession, GattResult,
            GattServiceConfig,
        };

        struct AsyncWorkerPeripheral {
            lifetime: GattPeripheralLifetime,
            worker: Option<tokio::task::JoinHandle<()>>,
        }

        impl GattPeripheralNotifier for AsyncWorkerPeripheral {
            fn supports_connection_target(&self) -> bool { true }
            fn connection_active(&self, id: &GattConnectionId) -> bool {
                self.lifetime.connection_endpoint(id).is_some()
            }
            fn queue_notifications(&self, _: Vec<GattNotification>) -> GattResult<()> { Ok(()) }
        }

        impl GattPeripheralSession for AsyncWorkerPeripheral {
            fn deactivate(&self) {
                self.lifetime.invalidate();
            }
            fn stop(&mut self) -> BoxFuture<'_, ()> {
                Box::pin(async move {
                    self.lifetime.invalidate();
                    if let Some(worker) = self.worker.take() {
                        let _ = worker.await;
                    }
                })
            }
        }

        struct AsyncPeripheralDriver {
            ready_tx: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
        }

        impl GattConnector for AsyncPeripheralDriver {
            fn endpoint_for_address(&self, _: BleAddress) -> Option<BleEndpoint> { None }
            fn owns_endpoint(&self, _: &BleEndpoint) -> bool { false }
            fn is_connected<'a>(&'a self, _: &'a BleEndpoint) -> BoxFuture<'a, bool> {
                Box::pin(async { false })
            }
            fn open<'a>(
                &'a self,
                _: BleEndpoint,
                _: ConnectionAdmission<'a>,
                _: &'a dyn BlePeerPolicy,
            ) -> BoxFuture<'a, anyhow::Result<GattConnection>> {
                Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
            }
        }

        impl BleDriver for AsyncPeripheralDriver {
            fn capabilities(&self) -> BleCapabilities {
                BleCapabilities { serve: true, ..Default::default() }
            }
            fn local_adapter_info(&self) -> Option<BleAdapterInfo> { None }
            fn start_scanner(&self, _: BleScanConfig) -> BoxFuture<'_, anyhow::Result<Box<dyn BleScanSession>>> {
                Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
            }
            fn start_advertiser(&self, _: BleAdvConfig) -> BoxFuture<'_, anyhow::Result<Box<dyn BleAdvertiseSession>>> {
                Box::pin(async { anyhow::bail!("测试仅使用外设角色") })
            }
            fn start_peripheral(
                &self,
                config: GattServiceConfig,
            ) -> BoxFuture<'_, anyhow::Result<Box<dyn GattPeripheralSession>>> {
                Box::pin(async move {
                    config.validate()?;
                    let lifetime = GattPeripheralLifetime::default();
                    let worker_lifetime = lifetime.clone();
                    let ready = self.ready_tx.lock().unwrap().take();
                    let worker = tokio::spawn(async move {
                        if let Some(tx) = ready {
                            let _ = tx.send(());
                        }
                        worker_lifetime.stopped().await;
                    });
                    Ok(Box::new(AsyncWorkerPeripheral {
                        lifetime,
                        worker: Some(worker),
                    }) as Box<dyn GattPeripheralSession>)
                })
            }
        }

        struct AsyncPeripheralBleFactory {
            ready_tx: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
        }

        impl interconnect_core::sdk::ble::BleDriverFactory for AsyncPeripheralBleFactory {
            fn open(&self) -> BoxFuture<'_, anyhow::Result<Arc<dyn BleDriver>>> {
                let ready_tx = Arc::clone(&self.ready_tx);
                Box::pin(async move {
                    Ok(Arc::new(AsyncPeripheralDriver { ready_tx }) as Arc<dyn BleDriver>)
                })
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "runtime-bootstrap-lifo-fixture-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = AppConfig::load_readonly(&dir);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        let mut engine_config = interconnect_core::sdk::EngineConfig::new(dir.clone());
        engine_config.network.manage_wlan = true;
        engine_config.network.discovery_enabled = false;
        engine_config.network.bind_port = 0;
        engine_config.shutdown_timeout = Duration::from_secs(2);
        let ready_tx = Arc::new(Mutex::new(None));
        let factory = Arc::new(AsyncPeripheralBleFactory {
            ready_tx: Arc::clone(&ready_tx),
        });
        let runtime = Runtime::from_parts_with_engine(
            config,
            db,
            Some("CAFEBABE".into()),
            engine_config,
            Some(factory),
        )
        .unwrap();

        runtime.sdk_host.replace_account(Some("fixture-account")).unwrap();
        runtime.engine.notify_host_changed().unwrap();

        let (tx1, rx1) = std::sync::mpsc::channel();
        *ready_tx.lock().unwrap() = Some(tx1);
        runtime.start_unified_service().unwrap();
        rx1.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        // 覆盖 1：与 schedule_identity_bootstrap 一致，经 spawn_blocking 收尾。
        let before_rev = runtime.engine.snapshot().identity_revision;
        let ticket = runtime.account.bootstrap_epoch.begin();
        let gen = ticket.generation();
        let (tx2, rx2) = std::sync::mpsc::channel();
        *ready_tx.lock().unwrap() = Some(tx2);
        let rt_for_spawn_blocking = Arc::clone(&runtime);
        crate::host::async_rt::block_on(async move {
            crate::host::async_rt::spawn(async move {
                tokio::task::spawn_blocking(move || {
                    rt_for_spawn_blocking.finish_identity_bootstrap(
                        gen,
                        Ok(crate::continuity::identity::bootstrap::BootstrapResult {
                            certificate_enrolled: true,
                            account_hash: [0x12, 0x34],
                            refreshed_credential: None,
                        }),
                    );
                })
                .await
                .unwrap();
            })
            .await
            .unwrap();
        });
        rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let snap1 = runtime.engine.snapshot();
        assert_eq!(snap1.state, interconnect_core::sdk::EngineState::Running);
        assert!(snap1.identity_revision > before_rev);
        assert_eq!(*runtime.account.same_account_hash.lock().unwrap(), Some([0x12, 0x34]));
        assert!(
            !runtime
                .last_error
                .lock()
                .as_deref()
                .unwrap_or_default()
                .contains("Start Xiaomi realtime service after identity bootstrap failed")
        );

        // 覆盖 2：直接从共享 Tokio worker 调用 finish_identity_bootstrap，验证底层 engine.stop() 防线同样生效。
        let before_rev2 = snap1.identity_revision;
        let ticket2 = runtime.account.bootstrap_epoch.begin();
        let gen2 = ticket2.generation();
        let (tx3, rx3) = std::sync::mpsc::channel();
        *ready_tx.lock().unwrap() = Some(tx3);
        let rt_for_direct_worker = Arc::clone(&runtime);
        crate::host::async_rt::block_on(async move {
            crate::host::async_rt::spawn(async move {
                rt_for_direct_worker.finish_identity_bootstrap(
                    gen2,
                    Ok(crate::continuity::identity::bootstrap::BootstrapResult {
                        certificate_enrolled: true,
                        account_hash: [0x56, 0x78],
                        refreshed_credential: None,
                    }),
                );
            })
            .await
            .unwrap();
        });
        rx3.recv_timeout(Duration::from_secs(2)).unwrap();

        let snap2 = runtime.engine.snapshot();
        assert_eq!(snap2.state, interconnect_core::sdk::EngineState::Running);
        assert!(snap2.identity_revision > before_rev2);
        assert_eq!(*runtime.account.same_account_hash.lock().unwrap(), Some([0x56, 0x78]));
        assert!(
            !runtime
                .last_error
                .lock()
                .as_deref()
                .unwrap_or_default()
                .contains("Start Xiaomi realtime service after identity bootstrap failed")
        );

        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(dir);
    }
}
