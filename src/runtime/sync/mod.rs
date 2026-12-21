//! sync operations on an explicitly owned runtime.

use super::Runtime;
use super::XiaomiInboundService;
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use base64::Engine;
use sha2::Digest;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

static WLAN_CLIPBOARD_COUNT: AtomicU64 = AtomicU64::new(0);

/// 记录一次 WLAN 剪贴板成功投递。
pub(crate) fn mark_wlan_clipboard_delivery() {
    WLAN_CLIPBOARD_COUNT.fetch_add(1, Ordering::Relaxed);
}


/// 累计 WLAN 剪贴板投递次数（诊断页展示用）。
pub(crate) fn wlan_clipboard_delivery_count() -> u64 {
    WLAN_CLIPBOARD_COUNT.load(Ordering::Relaxed)
}

impl Runtime {
    /// 请求 BLE 拉取循环立即强制同步所有已知设备的状态（UI「刷新状态」按钮入口）。
    /// BLE 未运行时静默忽略：此时没有可触发的 GATT 会话，快照仍会照常刷新。
    pub(crate) fn request_ble_refresh(self: &Arc<Self>) {
        if !self.transport.ble_running.load(Ordering::Acquire) {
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

/// State belongs to one Runtime instance; no process-global lookup.
pub(super) struct TransportState {
    // Serialize service intent, helper startup and stop, including bootstrap callbacks.
    pub(super) lifecycle: Mutex<()>,
    pub(super) client: Mutex<MilinkClient>,
    pub(super) discovery: Mutex<Option<crate::continuity::discovery::mdns::ContinuityDiscovery>>,
    pub(super) ble_scanner: Mutex<Option<crate::bluetooth::ble_scanner::BleScanner>>,
    pub(super) ble_advertiser: Mutex<Option<crate::bluetooth::ble_advertiser::BleAdvertiser>>,
    pub(super) ble_adv_update_tx: Mutex<Option<tokio::sync::mpsc::Sender<crate::bluetooth::ble_advertiser::XiaomiAdvPayloadBuilder>>>,
    /// 「强制刷新设备状态」信号：UI 触发后唤醒 BLE 拉取循环立即做一轮
    /// 00150323 设备信息同步。BLE 未运行时为 None，刷新请求被忽略。
    pub(super) ble_refresh_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    pub(super) ble_adapter: Mutex<Option<Arc<crate::bluetooth::bluez_adapter::Adapter>>>,
    // 改名重建广播时保留最近剪贴板主题，避免覆盖设备尚未拉取的内容。
    pub(super) ble_last_topic_payload: Mutex<Option<Vec<u8>>>,
    pub(super) ble_gatt_server: Mutex<Option<crate::bluetooth::gatt_server::GattServer>>,
    pub(super) connected_xiaomi_devices: Mutex<HashSet<String>>,
    pub(super) ble_authenticated_devices: Mutex<HashSet<String>>,
    pub(super) ble_device_addresses: Mutex<HashMap<String, crate::bluetooth::bluez_adapter::Address>>,
    pub(super) ble_learned_d2d: Mutex<HashMap<String, ([u8; 32], u32)>>,
    pub(super) xiaomi_inbound: Mutex<Option<XiaomiInboundService>>,
    pub(super) xiaomi_inbound_generation: AtomicU64,
    pub(super) service_running: AtomicBool,
    pub(super) service_start_count: AtomicU64,
    pub(super) service_requested: AtomicBool,
    pub(super) mishare_tcp_started: AtomicBool,
    pub(super) ble_running: AtomicBool,
    /// 平台 BLE 能力与运行时状态。由 `start_ble_discovery` 写入，快照与诊断页读取。
    pub(super) ble_status: Mutex<crate::bluetooth::capabilities::BleStatus>,
    /// 最近一次启动 BLE 运行时读到的适配器信息（名称/地址/供电状态），供诊断页展示。
    pub(super) ble_adapter_info: Mutex<Option<crate::bluetooth::bluez_adapter::AdapterInfo>>,
    /// Set once an authenticated BLE GATT pull has delivered clipboard text.
    pub(super) ble_clipboard_ready: AtomicBool,
    pub(super) ble_sequence_id: std::sync::atomic::AtomicU8,
    pub(super) ble_topic_sequence: std::sync::atomic::AtomicU8,
    pub(super) ble_adv_iv: std::sync::atomic::AtomicU16,
    /// BLE GATT 长文本拉取连续两次未取得正文的累计次数，供诊断页展示。
    pub(super) ble_long_text_refusals: AtomicU64,
}

pub(super) fn should_start_realtime_after_identity_bootstrap(
    service_requested: bool,
    certificate_enrolled: bool,
) -> bool {
    service_requested && certificate_enrolled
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
    discovered_device_values, fallback_persisted_kcp_addr, is_same_lan_subnet, load_peer_d2d_key,
    peer_did_for_short_id, save_peer_d2d_key, select_freshest_d2d,
};

impl Runtime {
    pub(super) fn local_ble_short_id(&self) -> [u8; 4] {
        if let Some(local_id) = &self.local_lyra_device_id {
            if let Ok(bytes) = hex::decode(local_id) {
                if bytes.len() == 4 {
                    return [bytes[0], bytes[1], bytes[2], bytes[3]];
                }
            }
        }
        let seed = self
            .local_lyra_device_id
            .as_deref()
            .unwrap_or(&self.config.device_id);
        let raw_digest = sha2::Sha256::digest(seed.as_bytes());
        [raw_digest[0], raw_digest[1], raw_digest[2], raw_digest[3]]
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
        let mut slot = self.transport.discovery.lock().unwrap();
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if slot.is_some() {
            return Ok(());
        }
        let discovery = crate::continuity::discovery::mdns::ContinuityDiscovery::new()
            .and_then(|discovery| {
                discovery.start_browsing()?;
                Ok(discovery)
            })
            .context("start Lyra discovery")?;
        *slot = Some(discovery);
        drop(slot);
        self.start_ble_discovery();
        // 每个 Runtime 实例仅启动一次 14930 端口 MiShare 高速 TCP 监听；
        // 入站连接准入由 `FileTransferEngine::is_inbound_enabled` 动态门控。
        if !self.transport.mishare_tcp_started.swap(true, Ordering::AcqRel) {
            let ft = Arc::clone(&self.file_transfer);
            crate::runtime::async_rt::spawn(async move {
                let bind_addr = std::net::SocketAddr::from((
                    [0, 0, 0, 0],
                    crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
                ));
                let _ = ft.start_tcp_listener(bind_addr).await;
            });
        }
        Ok(())
    }
    pub(crate) fn stop_mdns_service(self: &Arc<Self>) {
        if let Some(discovery) = self.transport.discovery.lock().unwrap().take() {
            discovery.shutdown();
        }
        *self.transport.ble_adv_update_tx.lock().unwrap() = None;
        *self.transport.ble_refresh_tx.lock().unwrap() = None;
        *self.transport.ble_last_topic_payload.lock().unwrap() = None;
        self.transport.ble_running.store(false, Ordering::Release);
        self.transport
            .ble_clipboard_ready
            .store(false, Ordering::Release);
        self.transport
            .ble_authenticated_devices
            .lock()
            .unwrap()
            .clear();
        self.transport
            .ble_device_addresses
            .lock()
            .unwrap()
            .clear();
        self.plugin_host.notify_trans.clear_reported_statuses();
        if let Some(mut scanner) = self.transport.ble_scanner.lock().unwrap().take() {
            crate::runtime::async_rt::spawn(async move {
                let _ = scanner.stop().await;
            });
        }
        if let Some(mut adv) = self.transport.ble_advertiser.lock().unwrap().take() {
            crate::runtime::async_rt::spawn(async move {
                let _ = adv.stop().await;
            });
        }
        if let Some(mut gatt) = self.transport.ble_gatt_server.lock().unwrap().take() {
            crate::runtime::async_rt::spawn(async move {
                let _ = gatt.stop().await;
            });
        }
        // 停机后保留探测到的能力，但状态回落为「未启动」，避免诊断页显示 running 却已停止。
        {
            let mut status = self.transport.ble_status.lock().unwrap();
            if let crate::bluetooth::capabilities::BleStatus::Running { capabilities, .. } = *status {
                *status = crate::bluetooth::capabilities::BleStatus::NotStarted { capabilities };
            }
        }
    }

    pub(crate) fn ensure_realtime_service(self: &Arc<Self>) -> anyhow::Result<()> {
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
        self.ensure_realtime_service_locked()
    }

    fn ensure_realtime_service_locked(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if self.transport.service_requested.load(Ordering::Acquire)
            && !self.transport.ble_running.load(Ordering::Acquire)
        {
            self.start_ble_discovery();
        }
        if !should_start_realtime_after_identity_bootstrap(
            self.transport.service_requested.load(Ordering::Acquire),
            self.identity_is_ready_for_realtime(),
        ) {
            return Ok(());
        }
        self.start_xiaomi_inbound_service()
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
            self.stop_mdns_service();
            return Err(error);
        }
        // Keep desired state enabled when the helper cannot start. The daemon's
        // bounded supervisor owns retries, independent of whether a UI is open.
        self.ensure_realtime_service_locked()
    }

    pub(crate) fn stop_unified_service(self: &Arc<Self>) {
        let _lifecycle = self.transport.lifecycle.lock().unwrap();
        self.transport
            .service_requested
            .store(false, Ordering::Release);
        self.stop_xiaomi_inbound_service();
        self.stop_mdns_service();
    }

    /// Construct the local PC's `TrustedDeviceInfoFrame` for authenticated BLE/KCP handshakes.
    pub(crate) fn build_local_trusted_device_info(
        &self,
        id: &crate::continuity::identity::cert_enrol::DeviceIdentity,
        same_account_cred: Vec<u8>,
    ) -> crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
        let short_hex = hex::encode_upper(self.local_ble_short_id());
        let adv_keys_path = self.config.data_dir.join("xiaomi").join("adv-keys.json");
        let local_adv_key = std::fs::read(&adv_keys_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| {
                v.get("local_key_base64")
                    .or_else(|| v.get("local_key"))?
                    .as_str()
                    .map(str::to_owned)
            })
            .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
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
        let (wifi_mac, _) = crate::platform::wifi_p2p::local_wifi_mac_and_freq();
        let bt_mac = crate::platform::wifi_p2p::local_bluetooth_mac();
        let mut online_codes = std::collections::HashMap::new();
        for medium in crate::platform::wifi_p2p::advertised_online_media() {
            online_codes.insert(medium, state_ver);
        }
        crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
            device_name: self.device_name(),
            device_type: if self.spoof_as_pad() { 2 } else { 4 },
            device_id: short_hex.clone(),
            device_id_short: short_hex,
            br_mac: bt_mac.clone(),
            wifi_mac,
            softbus_features: 0xbfef,
            account_id,
            business_services: crate::continuity::wire::sync_frame::linux_pc_business_services_for(
                self.effective_notification_relay_enabled(),
                self.effective_mirror_relay_enabled(),
            ),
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
            market_name: crate::paths::default_device_name().to_string(),
            medium_types: crate::platform::wifi_p2p::advertised_medium_types(256 | 128 | 32 | 2),
            model_name: crate::paths::default_device_name().to_string(),
            wifi_switch: 1,
            wifi_connect_status: 1,
            ble_switch: 1,
            lyra_switch: 1,
            bond_ble_mac: bt_mac,
            os_version: std::env::consts::OS.to_string(),
            origin_account_id: id.uid.clone(),
            kcp_port: u32::from(crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT),
            uid: id.uid.parse::<u32>().unwrap_or(0),
            ip: crate::continuity::discovery::lan_ip::preferred_lan_ipv4().unwrap_or_default(),
            ssid: crate::continuity::discovery::lan_ip::preferred_lan_ssid().unwrap_or_default(),
            ..Default::default()
        }
    }
}



mod ble_inbound;
mod ble_poll_scheduler;
mod clipboard_sync;
mod devices;
mod mishare;
mod ringfind;
