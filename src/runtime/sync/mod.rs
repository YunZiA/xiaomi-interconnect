//! 显式绑定到 [`Runtime`] 的跨设备同步与传输协调。

use super::Runtime;
use super::XiaomiInboundService;
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use sha2::Digest;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

mod ble_run_state;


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
    pub(super) client: Mutex<MilinkClient>,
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
    pub(super) ble_device_addresses:
        Mutex<HashMap<String, interconnect_core::driver_api::BleAddress>>,
    pub(super) ble_admission: Mutex<Option<BleAdmission>>,
    pub(super) ble_learned_d2d: Mutex<HashMap<String, ([u8; 32], u32)>>,
    pub(super) xiaomi_inbound: Mutex<Option<XiaomiInboundService>>,
    pub(super) service_running: AtomicBool,
    pub(super) service_start_count: AtomicU64,
    pub(super) service_requested: AtomicBool,
    pub(super) mishare_tcp_started: AtomicBool,
    pub(super) ble_run_state: ble_run_state::BleRunState,
    /// 当已认证的 BLE GATT 拉取成功投递过剪贴板文本时置位。
    pub(super) ble_clipboard_ready: AtomicBool,
    pub(super) ble_sequence_id: std::sync::atomic::AtomicU8,
    pub(super) ble_topic_sequence: std::sync::atomic::AtomicU8,
    pub(super) ble_adv_iv: std::sync::atomic::AtomicU16,
    /// BLE GATT 长文本拉取连续两次未取得正文的累计次数，供诊断页展示。
    pub(super) ble_long_text_refusals: AtomicU64,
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
    is_same_lan_subnet, load_peer_d2d_key, peer_did_for_short_id, resolve_visible_device,
    save_peer_d2d_key, select_freshest_d2d, select_mishare_target, DiscoveredDeviceSnapshot,
};

impl Runtime {
    pub(crate) fn local_ble_short_id(&self) -> [u8; 4] {
        use crate::continuity::sdk::host_adapter::HostAdapter;
        self.sdk_host.snapshot().local_device.local_ble_short_id.to_bytes()
    }

    pub(super) fn next_ble_broadcast_counters(&self) -> (u8, u8, u16) {
        let prev_seq = self
            .transport
            .ble_sequence_id
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some((cur.wrapping_add(1)) % 127)
            })
            .unwrap_or(0);
        let seq_id = (prev_seq.wrapping_add(1)) % 127;
        let prev_topic = self
            .transport
            .ble_topic_sequence
            .fetch_add(1, Ordering::AcqRel);
        let topic_seq = (prev_topic.wrapping_add(1)) & 0x0F;
        let iv = self
            .transport
            .ble_adv_iv
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let next = cur.wrapping_add(1);
                Some(if next == 0 { 1 } else { next })
            })
            .unwrap_or(1);
        (seq_id, topic_seq, iv)
    }

    pub(crate) fn identity_is_ready_for_realtime(self: &Arc<Self>) -> bool {
        matches!(
            self.transport.client.lock().unwrap().state(),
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
        self.start_xiaomi_inbound_service().context("启动 SDK 发现与会话代次")?;
        self.file_transfer.set_inbound_enabled(self.cross_device_flow_enabled());
        // 每个 Runtime 实例仅启动一次 14930 端口 MiShare 高速 TCP 监听；
        // 入站连接准入由 `FileTransferEngine::is_inbound_enabled` 动态门控。
        if !self
            .transport
            .mishare_tcp_started
            .swap(true, Ordering::AcqRel)
        {
            let ft = Arc::clone(&self.file_transfer);
            crate::host::async_rt::spawn(async move {
                let bind_addr = std::net::SocketAddr::from((
                    [0, 0, 0, 0],
                    crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                ));
                let _ = ft.start_tcp_listener(bind_addr).await;
            });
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
        Ok(())
    }

    pub(crate) fn stop_unified_service(self: &Arc<Self>) {
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
        self.transport
            .service_requested
            .store(false, Ordering::Release);
        self.stop_xiaomi_inbound_service();
        self.file_transfer.set_inbound_enabled(false);
    }

    /// 为已认证的 BLE / KCP 握手构建本机的 `TrustedDeviceInfoFrame`。
    pub(crate) fn build_local_trusted_device_info(
        &self,
        id: &crate::continuity::identity::cert_enrol::DeviceIdentity,
        same_account_cred: Vec<u8>,
    ) -> crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
        let short_hex = hex::encode_upper(self.local_ble_short_id());
        let adv_keys_path = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(
            &self.config.data_dir,
        )
        .adv_keys;
        let local_adv_key =
            crate::continuity::auth::adv_key_store::AdvKeyStore::read_local_key(&adv_keys_path)
                .map(|k| k.to_vec())
                .unwrap_or_else(|| vec![0_u8; 32]);
        let account_id = {
            use sha2::Sha256;
            hex::encode(Sha256::digest(id.uid.as_bytes()))
        };
        // 基数从 30000 提到 41000：让手机按“更新的设备信息”刷新缓存里的
        // medium_types（旧值里有 32，会一直触发 Wi-Fi Direct 询问）。
        let state_ver = 51000
            + ((std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                % 2700) as u32);
        use crate::continuity::sdk::host_adapter::HostAdapter;
        let network = self.sdk_host.local_network_identity();
        let local = self.sdk_host.snapshot().local_device;
        let mut online_codes = std::collections::HashMap::new();
        for medium in self.p2p_policy.advertised_online_media() {
            online_codes.insert(medium, state_ver);
        }
        crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
            device_name: local.device_name,
            device_type: local.device_type as i32,
            device_id: short_hex.clone(),
            device_id_short: short_hex,
            br_mac: network.bluetooth_mac.clone(),
            wifi_mac: network.wifi_mac,
            softbus_features: 0xbfef,
            account_id,
            business_services: local.capabilities.business_services,
            adv_key: local_adv_key,
            trusted_group: Some(crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                same_account_credential: same_account_cred,
                ..Default::default()
            }),
            state_version: state_ver,
            mdns_online_code: state_ver,
            online_codes,
            build_region: "cn".to_string(),
            market_name: local.model_name.clone(),
            medium_types: self.p2p_policy.advertised_medium_types(
                256 | 128 | 32 | 2,
            ),
            model_name: local.model_name,
            wifi_switch: 1,
            wifi_connect_status: 1,
            ble_switch: 1,
            lyra_switch: 1,
            bond_ble_mac: network.bluetooth_mac,
            os_version: std::env::consts::OS.to_string(),
            origin_account_id: id.uid.clone(),
            kcp_port: u32::from(crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT),
            uid: id.uid.parse::<u32>().unwrap_or(0),
            ip: network.ip,
            ssid: network.ssid,
            ..Default::default()
        }
    }
}

mod ble_inbound;
pub(super) use ble_inbound::BleAdmission;
mod ble_poll_scheduler;
mod clipboard_sync;
mod devices;
mod mirror_cast;
mod mishare;
mod ringfind;
