//! 显式绑定到 [`Runtime`] 的跨设备同步与传输协调。

use super::Runtime;
use super::XiaomiInboundService;
use crate::host::lock_policy::{CriticalMutex, CriticalRwLock, LatchMutex};
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

mod ble_run_state;
mod ble_credentials;
mod ble_outbound_clipboard;
mod mishare_listener;


impl Runtime {
    /// 请求 BLE 拉取循环立即强制同步所有已知设备的状态（UI「刷新状态」按钮入口）。
    /// BLE 未运行时静默忽略：此时没有可触发的 GATT 会话，快照仍会照常刷新。
    pub(crate) fn request_ble_refresh(self: &Arc<Self>) {
        let Some(generation) = self.transport.current_generation() else {
            tracing::debug!("Manual device refresh ignored: BLE runtime is not running");
            return;
        };
        if !generation.ble_run_state.is_running() {
            tracing::debug!("Manual device refresh ignored: BLE runtime is not running");
            return;
        }
        let sent = generation.sessions.with(|sessions| {
            sessions
                .ble_refresh_tx
                .as_ref()
                .is_some_and(|tx| tx.send(()).is_ok())
        });
        if !sent {
            tracing::debug!("Manual device refresh ignored: BLE refresh channel unavailable");
        }
    }
}

/// 单次服务运行代次的对端路由、认证与学习态集合（随代次原子创建与销毁）。
#[derive(Default)]
pub(super) struct GenerationPeers {
    pub(super) connected_xiaomi_devices: HashSet<String>,
    pub(super) sdk_peer_aliases: HashMap<String, crate::continuity::netbus::peer::ShortDeviceId>,
    pub(super) ble_authenticated_devices: HashSet<String>,
    pub(super) ble_device_endpoints:
        HashMap<String, interconnect_core::driver_api::BleEndpoint>,
    /// 当已认证的 BLE GATT 拉取成功投递过剪贴板文本时置位。
    pub(super) ble_clipboard_peers: HashSet<String>,
    pub(super) ble_learned_d2d: HashMap<String, ([u8; 32], u32)>,
}

/// 单次服务运行代次的活跃会话、通道发送端与在途任务协调表（随代次原子创建与销毁）。
#[derive(Default)]
pub(super) struct GenerationSessions {
    /// 「强制刷新设备状态」信号：UI 触发后唤醒 BLE 拉取循环立即做一轮
    /// 00150323 设备信息同步。BLE 未运行时为 None，刷新请求被忽略。
    pub(super) ble_refresh_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    pub(super) ble_native_fetch_tx: Option<tokio::sync::mpsc::Sender<ble_inbound::NativeBleFetch>>,
    pub(super) ble_admission: Option<BleAdmission>,
    /// 正在进行的蓝牙响铃会话唤醒信号，供用户点击停止时立即在同连接上发送 StopRing。
    pub(super) ble_ringfind_sessions:
        HashMap<String, Arc<crate::services::ringfind::remote_state::BleRingAttempt>>,
    /// 正在进行的蓝牙个人热点会话唤醒信号，供用户点击关闭时在同连接上取消或发送关闭帧。
    pub(super) ble_hotspot_sessions:
        HashMap<String, Arc<crate::services::hotspot::remote_state::BleHotspotAttempt>>,
    /// 各设备在途的自动连接热点 Wi-Fi 后台任务取消标志。
    pub(super) hotspot_wifi_tasks: HashMap<String, Arc<AtomicBool>>,
    /// 同网拦截手机 P2P 投屏（`52020`）后的反向 WLAN 接管每设备协调状态。
    pub(super) lan_cast_takeover:
        HashMap<crate::continuity::netbus::peer::ShortDeviceId, LanCastTakeoverPeerState>,
}

/// 单次服务运行代次的 RAII 所有权根，承载全部仅在本次服务启动期间有效的传输与会话状态。
///
/// 停止或切换代次时由 [`TransportState`] 原子取出并立即调用 [`Self::shutdown`]，
/// 确保即使后台任务仍短暂持有旧代次的 `Arc` 克隆，也能立刻感知取消信号，
/// 且迟到写入仅落入旧代次实例，绝不污染新代次。
pub(crate) struct ServiceGeneration {
    pub(super) sdk_generation: u64,
    pub(super) stop: crate::runtime::service_bus::ServiceStopToken,
    pub(super) discovery: Option<Arc<crate::continuity::discovery::mdns::ContinuityDiscovery>>,
    pub(super) p2p_client: interconnect_core::sdk::protocol::p2p::P2pClient,
    pub(super) ble_run_state: ble_run_state::BleRunState,
    pub(super) peers: CriticalRwLock<GenerationPeers>,
    pub(super) sessions: LatchMutex<GenerationSessions>,
}

impl ServiceGeneration {
    pub(super) fn new(
        sdk_generation: u64,
        stop: crate::runtime::service_bus::ServiceStopToken,
        discovery: Option<Arc<crate::continuity::discovery::mdns::ContinuityDiscovery>>,
        p2p_client: interconnect_core::sdk::protocol::p2p::P2pClient,
    ) -> Self {
        Self {
            sdk_generation,
            stop,
            discovery,
            p2p_client,
            ble_run_state: Default::default(),
            peers: CriticalRwLock::new(GenerationPeers::default(), "服务代次对端路由表"),
            sessions: LatchMutex::new(GenerationSessions::default()),
        }
    }

    /// 幂等触发本代次的全部停止令牌与热点连网取消标志，并释放通道发送端。
    pub(super) fn shutdown(&self) {
        self.stop.request_stop();
        self.ble_run_state.stop();
        self.p2p_client.stop_token().request_stop();
        let flags: Vec<Arc<AtomicBool>> = self.sessions.with(|sessions| {
            sessions.ble_refresh_tx = None;
            sessions.ble_native_fetch_tx = None;
            sessions.ble_admission = None;
            sessions
                .hotspot_wifi_tasks
                .drain()
                .map(|(_, flag)| flag)
                .collect()
        });
        for flag in flags {
            flag.store(true, Ordering::Release);
        }
    }
}

impl Drop for ServiceGeneration {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 守护进程常驻传输状态，归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct TransportState {
    // 串行化服务意图变更、线程启停与身份引导回调。
    pub(super) lifecycle: CriticalMutex<()>,
    pub(super) client: MilinkClient,
    pub(super) ble_roles: Arc<interconnect_core::sdk::ble::BleRoles>,
    pub(super) ble_outbound_clipboard: ble_outbound_clipboard::BleOutboundClipboardState,
    pub(super) mishare_tcp_listener: CriticalMutex<mishare_listener::MiShareListener>,
    pub(super) service_requested: AtomicBool,
    pub(super) service_start_count: AtomicU64,
    /// BLE GATT 长文本拉取连续两次未取得正文的累计次数，供诊断页展示。
    pub(super) ble_long_text_refusals: AtomicU64,
    /// 仅在用户选择“连接 Wi-Fi”后保存原网络，关闭对应热点或停止服务时消费。
    #[cfg(target_os = "macos")]
    pub(super) hotspot_return: LatchMutex<Option<hotspot::HotspotReturn>>,
    pub(super) xiaomi_inbound: CriticalMutex<Option<XiaomiInboundService>>,
    /// 当前活跃的服务运行代次；停止或切换时原子取出并立即触发旧代次 `shutdown()`。
    pub(super) generation: CriticalRwLock<Option<Arc<ServiceGeneration>>>,
}

impl TransportState {
    /// 读取当前活跃的服务运行代次句柄。
    pub(super) fn current_generation(&self) -> Option<Arc<ServiceGeneration>> {
        self.generation.read().ok().and_then(|slot| slot.clone())
    }

    /// 原子安装新代次，并立即对被替换的旧代次执行 `shutdown()`。
    pub(super) fn install_generation(
        &self,
        next: Arc<ServiceGeneration>,
    ) -> Option<Arc<ServiceGeneration>> {
        let previous = match self.generation.write() {
            Ok(mut slot) => slot.replace(next),
            Err(error) => {
                tracing::error!(%error, "服务运行代次锁已中毒，拒绝安装新代次");
                next.shutdown();
                None
            }
        };
        if let Some(old) = previous.as_ref() {
            old.shutdown();
        }
        previous
    }

    /// 原子卸下当前代次，并立即对旧代次执行 `shutdown()`。
    pub(super) fn take_generation(&self) -> Option<Arc<ServiceGeneration>> {
        let mut previous = None;
        self.generation.teardown(|slot| {
            previous = slot.take();
        });
        if let Some(old) = previous.as_ref() {
            old.shutdown();
        }
        previous
    }
}

/// 单台对端同网拦截手机 P2P 投屏（`52020`）后的反向 WLAN 接管协调状态。
pub(super) struct LanCastTakeoverPeerState {
    /// 最近一次收到同网 `52020` 拦截事件的时间戳，用于尾随静默窗口合并连续试探。
    pub(super) last_intercept_at: std::time::Instant,
    /// 最近一次反向接管成功进入媒体流或由本机取消的时间戳；对端提前拆链未出流时不写入，避免阻塞下一轮重试接管。
    pub(super) last_settled_at: Option<std::time::Instant>,
    /// 当前在途接管工作者的代次标识（`None` 表示无在途工作者）。
    pub(super) active_worker_id: Option<u64>,
    /// 累计收到的同网 `52020` 拦截序号，供在途工作者感知手机是否发起了新一轮 P2P 试探。
    pub(super) intercept_seq: u64,
}

pub(super) fn inferred_clipboard_file_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "ico" => "image/ico",
        "svg" | "svgz" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "3gp" | "3g2" | "3gpp" => "video/3gpp",
        "m4v" => "video/m4v",
        "mpg" | "mpeg" | "mpe" => "video/mpeg",
        "mp4" => "video/mp4",
        "mov" | "qt" => "video/quicktime",
        "wmv" => "video/x-ms-wmv",
        "avi" => "video/x-msvideo",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

pub(crate) use self::devices::{
    default_automatic_device, discovered_device_snapshots, fallback_persisted_kcp_addr,
    is_same_lan_subnet, load_peer_d2d_key, resolve_visible_device,
    save_peer_d2d_key, select_freshest_d2d, select_mishare_target, DiscoveredDeviceSnapshot,
};

impl Runtime {
    pub(crate) fn local_ble_short_id(&self) -> [u8; 4] {
        use crate::continuity::sdk::host_adapter::HostAdapter;
        self.sdk_host.snapshot().local_device.local_ble_short_id.to_bytes()
    }

    pub(crate) fn identity_is_ready_for_realtime(self: &Arc<Self>) -> bool {
        matches!(
            self.transport.client.state(),
            crate::runtime::sync_state::SyncState::AwaitingTrustedIdentity {
                identity_enrolled: true,
                ..
            } | crate::runtime::sync_state::SyncState::MessageCenterReady { .. }
        )
    }

    pub(crate) fn start_mdns_service(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if (self.device_mode().is_independent() || self.identity_plan().secondary.is_some())
            && !self.sdk_host.identity_enrolled()
        {
            // 保留启动意图，等待账号对应的独立身份就绪，期间不能发布临时短标识。
            return Ok(());
        }
        self.start_xiaomi_inbound_service().context("启动 SDK 发现与会话代次")?;
        let stop = self.engine.stop_token().context("互传监听所属 SDK 代次已结束")?;
        self.file_transfer.set_inbound_enabled(self.cross_device_flow_enabled());
        self.refresh_lan_receiver();
        if self.device_mode().is_independent()
            || !self.owns_business(crate::host::device_profile::Business::Receive) {
            // 独立身份只接受经过认证的业务路由，不开放电脑兼容模式的 Express TCP 入口。
            return Ok(());
        }
        #[cfg(not(test))]
        let bind_addr = std::net::SocketAddr::from((
            [0, 0, 0, 0],
            crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
        ));
        #[cfg(test)]
        let bind_addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        if let Err(error) = self
            .transport
            .mishare_tcp_listener
            .lock()
            .and_then(|mut listener| listener.start(self.file_transfer.clone(), bind_addr, stop))
        {
            // 专用 TCP 不可用不影响其他 SDK 线路；未成功绑定时下次启动可以重试。
            tracing::warn!(%error, "启动 MiShare TCP 监听失败");
            self.set_last_error(format!("MiShare TCP 监听失败：{error}"));
        }
        Ok(())
    }

    pub(crate) fn ensure_realtime_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle = self.transport.lifecycle.lock()?;
        self.ensure_realtime_service_locked()
    }

    fn ensure_realtime_service_locked(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if !self.transport.service_requested.load(Ordering::Acquire) {
            return Ok(());
        }
        self.start_mdns_service()
    }

    pub(crate) fn start_unified_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle = self.transport.lifecycle.lock()?;
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        self.transport
            .service_requested
            .store(true, Ordering::Release);
        if let Err(error) = self.start_mdns_service() {
            self.transport
                .service_requested
                .store(false, Ordering::Release);
            self.stop_xiaomi_inbound_service();
            self.file_transfer.set_inbound_enabled(false);
            return Err(error);
        }
        self.service_changed();
        Ok(())
    }

    pub(crate) fn stop_unified_service(self: &Arc<Self>) {
        // 先清除请求意图并向引擎发出非阻塞停止信号，避免正在 `Starting` 中等待硬件/驱动的
        // `start_unified_service()` 持续占用 `transport.lifecycle`，导致关开关、退登或退出卡死。
        self.transport
            .service_requested
            .store(false, Ordering::Release);
        self.engine.request_stop();
        self.file_transfer.cancel_active_transfers();
        self.transport.lifecycle.teardown(|_| {
            self.transport
                .service_requested
                .store(false, Ordering::Release);
            self.stop_xiaomi_inbound_service();
            self.file_transfer.set_inbound_enabled(false);
            self.transport
                .mishare_tcp_listener
                .teardown(|listener| listener.stop());
            self.service_changed();
        });
    }

}

mod ble_inbound;
pub(super) use ble_inbound::BleAdmission;
mod ble_poll_scheduler;
mod clipboard_sync;
pub(super) mod devices;
mod mirror_cast;
mod mishare;
mod hotspot;
mod ringfind;

#[cfg(test)]
mod generation_isolation_tests {
    use super::*;
    use crate::continuity::netbus::peer::ShortDeviceId;
    use crate::runtime::service_bus::ServiceStopToken;
    use crate::services::clipboard::history::OutboundClipboardHistory;
    use crate::services::hotspot::remote_state::BleHotspotAttempt;
    use crate::services::ringfind::remote_state::BleRingAttempt;
    use interconnect_core::driver_api::{BleAddressKind, BleEndpointScope};

    #[test]
    fn switching_service_generation_isolates_stale_writes_and_triggers_all_cancellations() {
        let dir = std::env::temp_dir().join(format!(
            "service-generation-isolation-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = Runtime::open_for_test(&dir).unwrap();

        let stop1 = ServiceStopToken::default();
        let p2p1 = runtime.build_p2p_client(
            stop1.clone(),
            Arc::new(OutboundClipboardHistory::new()),
        );
        let g1 = Arc::new(ServiceGeneration::new(1, stop1, None, p2p1));
        runtime.transport.install_generation(Arc::clone(&g1));

        let ble_run_gen1 = g1.ble_run_state.start().expect("G1 BLE 运行态应可启动");
        assert!(g1.ble_run_state.is_running());

        let peer_short = ShortDeviceId::from_hex("A1B2C3D4").unwrap();
        let endpoint = BleEndpointScope::default().issue(
            vec![0xAA; 16],
            None,
            BleAddressKind::Unknown,
        );
        {
            let mut peers = g1.peers.write().unwrap();
            peers.connected_xiaomi_devices.insert("A1B2C3D4".into());
            peers.sdk_peer_aliases.insert("LEGACY01".into(), peer_short);
            peers.ble_authenticated_devices.insert("A1B2C3D4".into());
            peers.ble_device_endpoints.insert("A1B2C3D4".into(), endpoint.clone());
            peers.ble_clipboard_peers.insert("A1B2C3D4".into());
            peers.ble_learned_d2d.insert("A1B2C3D4".into(), ([0x11; 32], 7));
        }

        let (refresh_tx, _refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let (fetch_tx, _fetch_rx) = tokio::sync::mpsc::channel(4);
        let ring = runtime.plugin_host.ringfind.impl_handle();
        let ring_token = ring.begin_remote("A1B2C3D4", "A1B2C3D4", true);
        let ring_attempt = Arc::new(BleRingAttempt::new(ring, ring_token, true));
        let (hs_token, _) = runtime
            .plugin_host
            .hotspot
            .begin_open("A1B2C3D4", "A1B2C3D4", 0, 0);
        let hs_attempt = Arc::new(BleHotspotAttempt::new(
            runtime.plugin_host.hotspot.clone(),
            hs_token,
            true,
        ));
        let wifi_cancel = Arc::new(AtomicBool::new(false));
        g1.sessions.with(|sessions| {
            sessions.ble_refresh_tx = Some(refresh_tx);
            sessions.ble_native_fetch_tx = Some(fetch_tx);
            sessions.ble_admission = Some(BleAdmission::new(ble_run_gen1, 1));
            sessions
                .ble_ringfind_sessions
                .insert("A1B2C3D4".into(), ring_attempt);
            sessions
                .ble_hotspot_sessions
                .insert("A1B2C3D4".into(), hs_attempt);
            sessions
                .hotspot_wifi_tasks
                .insert("A1B2C3D4".into(), Arc::clone(&wifi_cancel));
            sessions.lan_cast_takeover.insert(
                peer_short,
                LanCastTakeoverPeerState {
                    last_intercept_at: std::time::Instant::now(),
                    last_settled_at: None,
                    active_worker_id: Some(1),
                    intercept_seq: 1,
                },
            );
        });

        // 保留悬空 Arc 模拟后台线程在代次切换后仍持有旧代次句柄。
        let stale_g1 = Arc::clone(&g1);
        drop(g1);

        let stop2 = ServiceStopToken::default();
        let p2p2 = runtime.build_p2p_client(
            stop2.clone(),
            Arc::new(OutboundClipboardHistory::new()),
        );
        let g2 = Arc::new(ServiceGeneration::new(2, stop2, None, p2p2));
        let replaced = runtime.transport.install_generation(Arc::clone(&g2));
        assert!(replaced.is_some());
        drop(replaced);

        // 即使 stale_g1 仍存活，切代时旧代次的所有停止令牌与取消标志也必须立即触发。
        assert!(stale_g1.stop.is_stopped());
        assert!(!stale_g1.ble_run_state.is_running());
        assert!(stale_g1.p2p_client.stop_token().is_stopped());
        assert!(wifi_cancel.load(Ordering::Acquire));
        assert!(!g2.stop.is_stopped());
        assert!(!g2.p2p_client.stop_token().is_stopped());
        assert!(runtime.p2p_client().is_ok());

        // 模拟旧代次后台任务迟到写入：仅落入 stale_g1，绝不污染 G2。
        {
            let mut stale_peers = stale_g1.peers.write().unwrap();
            stale_peers.connected_xiaomi_devices.insert("DEADBEEF".into());
            stale_peers
                .sdk_peer_aliases
                .insert("STALE01".into(), peer_short);
            stale_peers.ble_authenticated_devices.insert("DEADBEEF".into());
            stale_peers
                .ble_device_endpoints
                .insert("DEADBEEF".into(), endpoint);
            stale_peers.ble_clipboard_peers.insert("DEADBEEF".into());
            stale_peers
                .ble_learned_d2d
                .insert("DEADBEEF".into(), ([0x22; 32], 9));
        }
        stale_g1.sessions.with(|stale_sessions| {
            stale_sessions
                .hotspot_wifi_tasks
                .insert("DEADBEEF".into(), Arc::new(AtomicBool::new(false)));
            stale_sessions.lan_cast_takeover.insert(
                ShortDeviceId::from_hex("DEADBEEF").unwrap(),
                LanCastTakeoverPeerState {
                    last_intercept_at: std::time::Instant::now(),
                    last_settled_at: None,
                    active_worker_id: Some(2),
                    intercept_seq: 2,
                },
            );
        });

        // 断言 G2 全部路由表与会话表零残留、未受旧代次迟到写入污染。
        {
            let g2_peers = g2.peers.read().unwrap();
            assert!(g2_peers.connected_xiaomi_devices.is_empty());
            assert!(g2_peers.sdk_peer_aliases.is_empty());
            assert!(g2_peers.ble_authenticated_devices.is_empty());
            assert!(g2_peers.ble_device_endpoints.is_empty());
            assert!(g2_peers.ble_clipboard_peers.is_empty());
            assert!(g2_peers.ble_learned_d2d.is_empty());
        }
        g2.sessions.with(|g2_sessions| {
            assert!(g2_sessions.ble_refresh_tx.is_none());
            assert!(g2_sessions.ble_native_fetch_tx.is_none());
            assert!(g2_sessions.ble_admission.is_none());
            assert!(g2_sessions.ble_ringfind_sessions.is_empty());
            assert!(g2_sessions.ble_hotspot_sessions.is_empty());
            assert!(g2_sessions.hotspot_wifi_tasks.is_empty());
            assert!(g2_sessions.lan_cast_takeover.is_empty());
        });

        // 卸下 G2 后，G2 的停止令牌同样立即触发且不再有活跃 P2P 客户端。
        runtime.transport.take_generation();
        assert!(g2.stop.is_stopped());
        assert!(g2.p2p_client.stop_token().is_stopped());
        assert!(runtime.p2p_client().is_err());

        drop(stale_g1);
        drop(g2);
        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(dir);
    }
}
