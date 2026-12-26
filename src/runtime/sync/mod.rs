//! 显式绑定到 [`Runtime`] 的跨设备同步与传输协调。

use super::Runtime;
use super::XiaomiInboundService;
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

mod ble_run_state;
mod ble_credentials;
mod ble_outbound_clipboard;
mod mishare_listener;


impl Runtime {
    /// 请求 BLE 拉取循环立即强制同步所有已知设备的状态（UI「刷新状态」按钮入口）。
    /// BLE 未运行时静默忽略：此时没有可触发的 GATT 会话，快照仍会照常刷新。
    pub(crate) fn request_ble_refresh(self: &Arc<Self>) {
        if !self.transport.ble_run_state.is_running() {
            tracing::debug!("Manual device refresh ignored: BLE runtime is not running");
            return;
        }
        let sent = self
            .transport
            .ble_refresh_tx
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|tx| tx.send(()).is_ok()))
            .unwrap_or(false);
        if !sent {
            tracing::debug!("Manual device refresh ignored: BLE refresh channel unavailable");
        }
    }
}

/// 状态归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct TransportState {
    // 串行化服务意图变更、线程启停与身份引导回调。
    pub(super) lifecycle: Mutex<()>,
    pub(super) client: MilinkClient,
    pub(super) discovery:
        Mutex<Option<Arc<crate::continuity::discovery::mdns::ContinuityDiscovery>>>,
    pub(super) ble_roles: Arc<interconnect_core::sdk::ble::BleRoles>,
    /// 「强制刷新设备状态」信号：UI 触发后唤醒 BLE 拉取循环立即做一轮
    /// 00150323 设备信息同步。BLE 未运行时为 None，刷新请求被忽略。
    pub(super) ble_refresh_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    pub(super) ble_native_fetch_tx: Mutex<Option<tokio::sync::mpsc::Sender<ble_inbound::NativeBleFetch>>>,
    pub(super) connected_xiaomi_devices: Mutex<HashSet<String>>,
    pub(super) sdk_peer_aliases: Mutex<HashMap<String, crate::continuity::netbus::peer::ShortDeviceId>>,
    pub(super) ble_authenticated_devices: Mutex<HashSet<String>>,
    pub(super) ble_device_endpoints:
        Mutex<HashMap<String, interconnect_core::driver_api::BleEndpoint>>,
    pub(super) ble_admission: Mutex<Option<BleAdmission>>,
    pub(super) ble_outbound_clipboard: ble_outbound_clipboard::BleOutboundClipboardState,
    pub(super) ble_learned_d2d: Mutex<HashMap<String, ([u8; 32], u32)>>,
    /// 正在进行的蓝牙响铃会话唤醒信号，供用户点击停止时立即在同连接上发送 StopRing。
    pub(super) ble_ringfind_sessions: Mutex<HashMap<String, Arc<crate::services::ringfind::remote_state::BleRingAttempt>>>,
    /// 正在进行的蓝牙个人热点会话唤醒信号，供用户点击关闭时在同连接上取消或发送关闭帧。
    pub(super) ble_hotspot_sessions: Mutex<HashMap<String, Arc<crate::services::hotspot::remote_state::BleHotspotAttempt>>>,
    /// 各设备在途的自动连接热点 Wi-Fi 后台任务取消标志。
    pub(super) hotspot_wifi_tasks: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// 仅在用户选择“连接 Wi-Fi”后保存原网络，关闭对应热点或停止服务时消费。
    #[cfg(target_os = "macos")]
    pub(super) hotspot_return: Mutex<Option<hotspot::HotspotReturn>>,
    pub(super) xiaomi_inbound: Mutex<Option<XiaomiInboundService>>,
    pub(super) service_start_count: AtomicU64,
    pub(super) service_requested: AtomicBool,
    pub(super) mishare_tcp_listener: Mutex<mishare_listener::MiShareListener>,
    pub(super) ble_run_state: ble_run_state::BleRunState,
    /// 当已认证的 BLE GATT 拉取成功投递过剪贴板文本时置位。
    pub(super) ble_clipboard_peers: Mutex<HashSet<String>>,
    /// BLE GATT 长文本拉取连续两次未取得正文的累计次数，供诊断页展示。
    pub(super) ble_long_text_refusals: AtomicU64,
    /// 同网拦截手机 P2P 投屏（`52020`）后的反向 WLAN 接管每设备协调状态。
    pub(super) lan_cast_takeover:
        Mutex<HashMap<crate::continuity::netbus::peer::ShortDeviceId, LanCastTakeoverPeerState>>,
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
        if self.device_mode() == crate::host::device_profile::DeviceMode::MacBook
            && !self.sdk_host.identity_enrolled()
        {
            // 保留启动意图，等待账号对应的独立身份就绪，期间不能发布临时短标识。
            return Ok(());
        }
        self.start_xiaomi_inbound_service().context("启动 SDK 发现与会话代次")?;
        let stop = self.engine.stop_token().context("互传监听所属 SDK 代次已结束")?;
        self.file_transfer.set_inbound_enabled(self.cross_device_flow_enabled());
        self.refresh_lan_receiver();
        if self.device_mode() == crate::host::device_profile::DeviceMode::MacBook {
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
        if let Err(error) = self.transport.mishare_tcp_listener.lock().unwrap_or_else(|e| e.into_inner())
            .start(self.file_transfer.clone(), bind_addr, stop)
        {
            // 专用 TCP 不可用不影响其他 SDK 线路；未成功绑定时下次启动可以重试。
            tracing::warn!(%error, "启动 MiShare TCP 监听失败");
            self.set_last_error(format!("MiShare TCP 监听失败：{error}"));
        }
        Ok(())
    }

    pub(crate) fn ensure_realtime_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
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
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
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
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
        self.transport
            .service_requested
            .store(false, Ordering::Release);
        self.stop_xiaomi_inbound_service();
        self.file_transfer.set_inbound_enabled(false);
        self.transport.mishare_tcp_listener.lock().unwrap_or_else(|e| e.into_inner()).stop();
        self.service_changed();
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
