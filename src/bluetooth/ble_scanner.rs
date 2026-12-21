//! Xiaomi HyperOS BLE scanner and advertising parser.

use anyhow::Result;
#[cfg(target_os = "linux")]
use bluer::{AdapterEvent, DiscoveryFilter, DiscoveryTransport};
use super::bluez_adapter::{Adapter, Address};
use std::sync::Arc;
use tokio::sync::mpsc;
#[cfg(target_os = "linux")]
use tokio::task::JoinHandle;
#[cfg(target_os = "linux")]
use tokio_stream::StreamExt;
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

use super::constants::XIAOMI_MANUFACTURER_ID;
#[cfg(target_os = "linux")]
use super::constants::{XIAOMI_BLE_SERVICE_UUID, XIAOMI_BLE_SERVICE_UUID_FCC0};
/// Parsed metadata from a Xiaomi BLE advertisement packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XiaomiBleAdvertisement {
    pub address: Address,
    pub rssi: Option<i16>,
    pub version: Option<(u8, u8)>,
    pub id_hash: Option<Vec<u8>>,
    pub device_type: Option<u8>,
    pub uid_hash: Option<[u8; 2]>,
    pub name: Option<String>,
    pub apps_data: Option<Vec<u8>>,
    pub raw_data: Vec<u8>,
    pub is_fcc0: bool,
    pub fcc0_a2_payload: Option<Vec<u8>>,
}

impl XiaomiBleAdvertisement {
    /// Parse Xiaomi Manufacturer Data (0x038F) TLV bytes.
    pub fn parse(address: Address, rssi: Option<i16>, bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }

        if bytes.len() >= 9 && bytes[0] == 0x03 && bytes[2] == 0x01 {
            if let Some(fcc0) = Self::parse_fcc0(address, rssi, bytes) {
                return Some(fcc0);
            }
        }

        let mut parsed = Self {
            address,
            rssi,
            version: None,
            id_hash: None,
            device_type: None,
            uid_hash: None,
            name: None,
            apps_data: None,
            raw_data: bytes.to_vec(),
            is_fcc0: false,
            fcc0_a2_payload: None,
        };
        // Skip 12-byte MiNearby block if present (bt/l.java:58-79)
        let after_nearby = if bytes.len() >= 2 && bytes[1] == 0x10 {
            let nearby_len = (bytes[0] as usize) + 2;
            if bytes.len() > nearby_len {
                &bytes[nearby_len..]
            } else {
                return None;
            }
        } else {
            bytes
        };

        // Strip Xiaomi 0x038F header prefix: [len, 0x11] (IDM) or [len, 0x12] (Lyra)
        let payload = if after_nearby.len() >= 2
            && (after_nearby[1] == 0x11 || after_nearby[1] == 0x12)
        {
            &after_nearby[2..]
        } else if after_nearby.len() >= 2 && after_nearby[0] == 0x10 && after_nearby[1] == 0x20 {
            after_nearby
        } else {
            return None;
        };

        let mut name_chunks: Vec<u8> = Vec::new();
        let mut idx = 0;
        while idx < payload.len() {
            let header = payload[idx];
            let tag = header & 0x0F;
            let len_code = (header >> 4) & 0x0F;
            idx += 1;

            match tag {
                0 => {
                    // Version (f1.java:59-94)
                    if len_code == 0 {
                        parsed.version = Some((0, 0));
                    } else if len_code == 1 && idx < payload.len() {
                        let b = payload[idx];
                        parsed.version = Some(((b >> 4) & 0x0F, b & 0x0F));
                        idx += 1;
                    } else if len_code >= 2 && idx + 2 <= payload.len() {
                        parsed.version = Some((payload[idx], payload[idx + 1]));
                        idx += (len_code as usize).min(payload.len().saturating_sub(idx));
                    } else {
                        idx = payload.len();
                    }
                }
                1 => {
                    // Apps (f1.java:95-164)
                    if len_code == 0 {
                        if idx >= payload.len() {
                            break;
                        }
                        let count = payload[idx] as usize;
                        idx += 1;
                        for _ in 0..count {
                            if idx >= payload.len() {
                                break;
                            }
                            if (payload[idx] & 0x80) != 0 || ((payload[idx] >> 6) & 0x03) == 1 {
                                idx = (idx + 2).min(payload.len());
                            } else {
                                idx += 1;
                            }
                        }
                    }
                }
                2 => {
                    // Flags (f1.java:165-182)
                    if (len_code & 0x08) != 0 {
                        idx = (idx + 1).min(payload.len());
                    }
                }
                3 => {
                    // Device Name chunk (f1.java:183-201)
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    name_chunks.extend_from_slice(&payload[idx..idx + len]);
                    idx += len;
                }
                4 => {
                    // Discovery ID / ID Hash (f1.java:202-221)
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    if len >= 1 {
                        parsed.id_hash = Some(payload[idx..idx + len].to_vec());
                    }
                    idx += len;
                }
                5 => {
                    // Device Type (f1.java:222-288)
                    if len_code == 13 {
                        if idx < payload.len() {
                            parsed.device_type = Some(payload[idx].saturating_add(16));
                            idx += 1;
                        }
                    } else if len_code == 14 {
                        if idx < payload.len() {
                            parsed.device_type = Some(payload[idx]);
                        }
                        idx = (idx + 3).min(payload.len());
                    } else {
                        parsed.device_type = Some(len_code);
                    }
                }
                6 => {
                    // SecurityMode (f1.java:289-295): 0 extra bytes
                }
                7 => {
                    // AppsData (f1.java:296-324)
                    let actual_len = if len_code == 0 {
                        if idx >= payload.len() {
                            break;
                        }
                        let ext_len = payload[idx] as usize;
                        idx += 1;
                        ext_len
                    } else {
                        len_code as usize
                    };
                    let len = actual_len.min(payload.len().saturating_sub(idx));
                    parsed.apps_data = Some(payload[idx..idx + len].to_vec());
                    idx += len;
                }
                8 => {
                    // CommonData (f1.java:325-355): 0 extra bytes per 0x_8 byte
                }
                9 => {
                    // Account UID Hash (f1.java:356-371)
                    let len = (len_code as usize).min(payload.len().saturating_sub(idx));
                    if len >= 2 {
                        let mut uid = [0u8; 2];
                        uid.copy_from_slice(&payload[idx..idx + 2]);
                        parsed.uid_hash = Some(uid);
                    }
                    idx += len;
                }
                _ => {
                    let skip_len = len_code as usize;
                    if idx + skip_len <= payload.len() {
                        idx += skip_len;
                    } else {
                        break;
                    }
                }
            }
        }
        if !name_chunks.is_empty() {
            let clean_str = String::from_utf8_lossy(&name_chunks)
                .trim_matches(|c: char| c.is_control() || c == '\0')
                .trim()
                .to_string();
            if !clean_str.is_empty() {
                parsed.name = Some(clean_str);
            }
        }

        if parsed.id_hash.is_some() || parsed.uid_hash.is_some() {
            Some(parsed)
        } else {
            None
        }
    }

    /// Parse Xiaomi BLE 5.0 extended advertisement serviceData (0xFCC0) bytes.
    pub fn parse_fcc0(address: Address, rssi: Option<i16>, bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 9 {
            return None;
        }

        let version = (bytes[2], 0);
        let id_hash = bytes[3..7].to_vec();
        let uid_hash = [bytes[7], bytes[8]];

        let mut a2_payload = None;
        let mut name = None;

        // Scan for Tag 0xA2 (MessageCenter ciphertext payload)
        let mut a2_range: Option<std::ops::Range<usize>> = None;
        for i in 0..bytes.len().saturating_sub(2) {
            if bytes[i] == 0xA2 {
                let len = bytes[i + 1] as usize;
                if i + 2 + len <= bytes.len() && len >= 8 {
                    a2_range = Some(i..(i + 2 + len));
                    a2_payload = Some(bytes[i + 2..i + 2 + len].to_vec());
                    break;
                }
            }
        }
        // Search for UTF-8 device name in payload before Tag 0xA2
        if let Some(pos_x) = bytes
            .windows(6)
            .position(|w| w == b"Xiaomi" || w == b"xiaomi")
        {
            let mut end = pos_x + 6;
            while end < bytes.len()
                && bytes[end] != 0xA2
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b' ')
            {
                end += 1;
            }

            let mut start = pos_x;
            while start > 9 {
                let prev = bytes[start - 1];
                if (prev.is_ascii_alphanumeric()
                    || prev >= 0x80
                    || prev == b' '
                    || prev == b'-'
                    || prev == b'_')
                    && prev != b'/'
                    && prev != b'\\'
                    && prev != b':'
                {
                    start -= 1;
                } else {
                    break;
                }
            }

            if let Ok(base_name) = std::str::from_utf8(&bytes[start..end]) {
                let trimmed = base_name.trim();
                if !trimmed.is_empty() {
                    let mut full_name = trimmed.to_string();
                    if full_name.ends_with("Xiaomi") || full_name.ends_with("xiaomi") {
                        for j in 0..bytes.len().saturating_sub(6) {
                            if a2_range.as_ref().is_some_and(|r| r.contains(&j)) {
                                continue;
                            }
                            if bytes[j] == 0xBC && j + 2 <= bytes.len() {
                                let len = bytes[j + 1] as usize;
                                if j + 2 + len <= bytes.len() && len >= 3 {
                                    let suffix_bytes = &bytes[j + 2..j + 2 + len];
                                    for s_idx in 0..suffix_bytes.len() {
                                        if let Ok(suffix_str) =
                                            std::str::from_utf8(&suffix_bytes[s_idx..])
                                        {
                                            let s_trim = suffix_str.trim();
                                            if !s_trim.is_empty()
                                                && s_trim
                                                    .chars()
                                                    .next()
                                                    .is_some_and(|c| c.is_ascii_digit())
                                                && s_trim
                                                    .chars()
                                                    .all(|c| c.is_ascii_alphanumeric() || c == ' ')
                                            {
                                                if !full_name.ends_with(s_trim) {
                                                    full_name = format!("{full_name} {s_trim}");
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    name = Some(full_name);
                }
            }
        }

        Some(Self {
            address,
            rssi,
            version: Some(version),
            id_hash: Some(id_hash),
            device_type: Some(1), // Phone
            uid_hash: Some(uid_hash),
            name,
            apps_data: a2_payload.clone(),
            raw_data: bytes.to_vec(),
            is_fcc0: true,
            fcc0_a2_payload: a2_payload,
        })
    }
}

/// Android `ScanSettings.SCAN_MODE_*` values used by
/// `com.miui.mishare.connectivity.ble.central.a`: foreground transfers use
/// `SCAN_MODE_LOW_LATENCY (2)`, the idle screen-off path uses
/// `SCAN_MODE_LOW_POWER (0)`.
///
/// BlueZ has no per-scan window control, so the mode only chooses whether
/// duplicate advertisement data is delivered (BlueZ `duplicate_data`) and is
/// reported through [`BleScanner::scan_mode`] for callers that gate on it.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum ScanMode {
    LowPower = 0,
    Balanced = 1,
    #[default]
    LowLatency = 2,
}

#[cfg(target_os = "linux")]
impl ScanMode {

    /// Foreground (screen-on) transfers need every advertisement the peer
    /// emits; the idle path can drop duplicates to save power.
#[cfg(target_os = "linux")]
    pub fn wants_duplicate_data(self) -> bool {
        !matches!(self, Self::LowPower)
    }
}

/// Continuous BLE scanner for HyperOS devices.
#[cfg(target_os = "linux")]
pub struct BleScanner {
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    worker_handle: Option<JoinHandle<()>>,
    scan_mode: ScanMode,
}

#[cfg(target_os = "linux")]
impl BleScanner {
    /// Start listening for Xiaomi BLE advertisements in background.
    pub async fn start(
        adapter: Arc<Adapter>,
        device_tx: mpsc::Sender<XiaomiBleAdvertisement>,
    ) -> Result<Self> {
        Self::start_with_mode(adapter, device_tx, ScanMode::LowLatency).await
    }

    pub fn scan_mode(&self) -> ScanMode {
        self.scan_mode
    }

    /// Switch between foreground and idle scan behaviour. BlueZ applies the
    /// duplicate-data filter at discovery start, so a running scanner keeps
    /// its mode and callers restart it when the screen state changes.
    pub fn wants_duplicate_data(&self) -> bool {
        self.scan_mode.wants_duplicate_data()
    }

    /// Start scanning with an explicit Android-parity scan mode.
    pub async fn start_with_mode(
        adapter: Arc<Adapter>,
        device_tx: mpsc::Sender<XiaomiBleAdvertisement>,
        scan_mode: ScanMode,
    ) -> Result<Self> {
        let filter = DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: scan_mode.wants_duplicate_data(),
            ..Default::default()
        };

        debug!("Configuring BlueZ LE discovery filter");
        let _ = adapter.set_discovery_filter(filter).await;

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);

        let worker_adapter = Arc::clone(&adapter);
        let worker_handle = tokio::spawn(async move {
            info!("Starting BLE device discovery stream");
            while !*stop_rx.borrow() {
                info!("Calling worker_adapter.discover_devices()...");
                match worker_adapter.discover_devices().await {
                    Ok(stream) => {
                        info!("worker_adapter.discover_devices() succeeded! Listening for events...");
                        tokio::pin!(stream);
                        let mut closed = false;
                        let mut watched_devices = std::collections::HashSet::new();
                        while !closed && !*stop_rx.borrow() {
                            tokio::select! {
                                res = stop_rx.changed() => {
                                    if res.is_err() || *stop_rx.borrow() {
                                        info!("BLE scanner received stop signal");
                                        return;
                                    }
                                }
                                event = stream.next() => {
                                    match event {
                                        Some(AdapterEvent::DeviceAdded(addr)) => {
                                            if let Ok(device) = worker_adapter.device(addr) {
                                                let initial_xiaomi = Self::poll_device_adv(&device, addr, &device_tx).await;
                                                if watched_devices.insert(addr) {
                                                    let tx = device_tx.clone();
                                                    let mut dev_stop_rx = stop_rx.clone();
                                                    tokio::spawn(async move {
                                                        let mut is_xiaomi = initial_xiaomi;
                                                        let mut last_poll = std::time::Instant::now();
                                                        if let Ok(events) = device.events().await {
                                                            tokio::pin!(events);
                                                            loop {
                                                                tokio::select! {
                                                                    res = dev_stop_rx.changed() => {
                                                                        if res.is_err() || *dev_stop_rx.borrow() {
                                                                            break;
                                                                        }
                                                                    }
                                                                    ev = events.next() => {
                                                                        match ev {
                                                                            Some(bluer::DeviceEvent::PropertyChanged(
                                                                                bluer::DeviceProperty::ServiceData(_)
                                                                                | bluer::DeviceProperty::ManufacturerData(_),
                                                                            )) => {
                                                                                if Self::poll_device_adv(&device, addr, &tx).await {
                                                                                    is_xiaomi = true;
                                                                                    last_poll = std::time::Instant::now();
                                                                                }
                                                                            }
                                                                            Some(bluer::DeviceEvent::PropertyChanged(
                                                                                bluer::DeviceProperty::Rssi(_)
                                                                                | bluer::DeviceProperty::Connected(_),
                                                                            )) => {
                                                                                if !is_xiaomi
                                                                                    || last_poll.elapsed()
                                                                                        >= std::time::Duration::from_secs(10)
                                                                                {
                                                                                    if Self::poll_device_adv(&device, addr, &tx).await {
                                                                                        is_xiaomi = true;
                                                                                        last_poll = std::time::Instant::now();
                                                                                    }
                                                                                }
                                                                            }
                                                                            Some(_) => {}
                                                                            None => break,
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    });
                                                }
                                            }
                                        }
                                        Some(other) => {
                                            debug!(?other, "Discovery stream emitted non-DeviceAdded event");
                                        }
                                        None => {
                                            warn!("BLE discovery stream closed; will re-initiate in 2 seconds...");
                                            closed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(?err, "Failed to initiate BlueZ device discovery, retrying in 2 seconds...");
                    }
                }

                if *stop_rx.borrow() {
                    break;
                }

                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!("BLE scanner received stop signal");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                }
            }
        });

        Ok(Self {
            stop_tx: Some(stop_tx),
            worker_handle: Some(worker_handle),
            scan_mode,
        })
    }



    async fn poll_device_adv(
        device: &bluer::Device,
        addr: Address,
        tx: &mpsc::Sender<XiaomiBleAdvertisement>,
    ) -> bool {
        let rssi = device.rssi().await.ok().flatten();
        let is_connected = device.is_connected().await.unwrap_or(false);
        if rssi.is_none() && !is_connected {
            return false;
        }
        let dev_name = device
            .name()
            .await
            .ok()
            .flatten()
            .or(device.alias().await.ok())
            .filter(|n| {
                let b = n.trim().as_bytes();
                !(b.len() == 17
                    && (b[2] == b'-' || b[2] == b':')
                    && (b[5] == b'-' || b[5] == b':')
                    && (b[8] == b'-' || b[8] == b':')
                    && (b[11] == b'-' || b[11] == b':')
                    && (b[14] == b'-' || b[14] == b':'))
            });
        // 1. Check 0xFCC0 service data (HyperOS BLE 5.0 extended advertisement)
        if let Ok(Some(sdata)) = device.service_data().await {
            if let Some(bytes) = sdata.get(&XIAOMI_BLE_SERVICE_UUID_FCC0) {
                if let Some(mut adv) = XiaomiBleAdvertisement::parse_fcc0(addr, rssi, bytes) {
                    if adv.name.is_none() {
                        adv.name = dev_name.clone();
                    }
                    debug!(%addr, ?adv.name, "Observed Xiaomi 0xFCC0 BLE device update");
                    let _ = tx.send(adv).await;
                    return true;
                }
            }
        }

        // 2. Fallback to 0x038F manufacturer data and 0xFDAA service data
        let mut full_bytes = Vec::new();
        if let Ok(Some(mdata)) = device.manufacturer_data().await {
            if let Some(bytes) = mdata.get(&XIAOMI_MANUFACTURER_ID) {
                full_bytes.extend_from_slice(bytes);
            }
        }
        if let Ok(Some(sdata)) = device.service_data().await {
            if let Some(bytes) = sdata.get(&XIAOMI_BLE_SERVICE_UUID) {
                full_bytes.extend_from_slice(bytes);
            }
        }
        if !full_bytes.is_empty() {
            if let Some(mut adv) = XiaomiBleAdvertisement::parse(addr, rssi, &full_bytes) {
                if adv.name.is_none() {
                    adv.name = dev_name;
                }
                debug!(%addr, ?adv.name, "Observed Xiaomi legacy BLE device update");
                let _ = tx.send(adv).await;
                return true;
            }
        }
        false
    }

    /// Stop scanner background worker.
    pub async fn stop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.await;
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for BleScanner {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
    }
}

#[cfg(target_os = "windows")]
pub struct BleScanner {
    watcher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementWatcher>,
}

/// 同一广播可以同时包含厂商数据与 FCC0 服务数据；优先保留带剪贴板载荷的服务数据。
#[cfg(target_os = "windows")]
fn parse_winrt_advertisement(
    advertisement: &windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisement,
    address: Address,
    rssi: Option<i16>,
) -> Option<XiaomiBleAdvertisement> {
    if let Ok(sections) = advertisement.DataSections() {
        for section in sections {
            if section.DataType().unwrap_or(0) != 0x16 {
                continue;
            }
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = crate::bluetooth::winrt::buffer_to_vec(&buf) else {
                continue;
            };
            if bytes.starts_with(&[0xC0, 0xFC]) {
                if let Some(parsed) = XiaomiBleAdvertisement::parse_fcc0(address, rssi, &bytes[2..]) {
                    return Some(parsed);
                }
            }
        }
    }

    if let Ok(sections) = advertisement.ManufacturerData() {
        for section in sections {
            if section.CompanyId().unwrap_or(0) != XIAOMI_MANUFACTURER_ID {
                continue;
            }
            let Ok(buf) = section.Data() else { continue };
            let Ok(bytes) = crate::bluetooth::winrt::buffer_to_vec(&buf) else {
                continue;
            };
            if let Some(parsed) = XiaomiBleAdvertisement::parse(address, rssi, &bytes) {
                return Some(parsed);
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
impl BleScanner {
    pub async fn start(
        _adapter: Arc<Adapter>,
        device_tx: mpsc::Sender<XiaomiBleAdvertisement>,
    ) -> Result<Self> {
        use windows::Devices::Bluetooth::Advertisement::{
            BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
            BluetoothLEScanningMode,
        };
        use windows::Foundation::TypedEventHandler;

        crate::bluetooth::winrt::ensure_com_initialized();

        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
        // HyperOS 4 的 0xFCC0 剪贴板载荷常放在扩展广播里。
        let _ = watcher.SetAllowExtendedAdvertisements(true);

        let tx = device_tx.clone();
        watcher.Received(&TypedEventHandler::new(
            move |_sender, args: windows::core::Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
                if let Some(args) = args.as_ref() {
                    let btm_addr = args.BluetoothAddress().unwrap_or(0);
                    let rssi = args.RawSignalStrengthInDBm().unwrap_or(0);
                    let address = crate::bluetooth::winrt::u64_to_addr(btm_addr);
                    if let Ok(adv) = args.Advertisement() {
                        if let Some(parsed) = parse_winrt_advertisement(&adv, address, Some(rssi)) {
                            let _ = tx.try_send(parsed);
                        }
                    }
                }
                Ok(())
            },
        ))?;

        watcher.Start()?;
        Ok(Self {
            watcher: Some(watcher),
        })
    }

    pub async fn stop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.Stop();
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for BleScanner {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.Stop();
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct BleScanner;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl BleScanner {
    pub async fn start(
        _adapter: Arc<Adapter>,
        _device_tx: mpsc::Sender<XiaomiBleAdvertisement>,
    ) -> Result<Self> {
        anyhow::bail!("Bluetooth LE scanner is not supported on this platform")
    }
    pub async fn stop(&mut self) {}
}


#[cfg(all(test, target_os = "windows"))]
mod winrt_clipboard_tests {
    use super::*;
    use crate::bluetooth::ble_advertiser::{build_fcc0_service_data, XiaomiAdvPayloadBuilder};
    use crate::bluetooth::ble_clipboard_sync::{BleClipboardCoordinator, InboundBleClipboard};
    use crate::continuity::wire::adv_crypto::AdvertisingEncryptor;
    use crate::services::clipboard::message_center::{
        encode_static_topic_message, StaticTopicRecord, UNIVERSAL_CLIPBOARD_TOPIC_ID,
    };
    use crate::services::clipboard::topic_payload::{BaseMessage, ExtendMessage, MimeCode, TopicMessage};
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisement, BluetoothLEAdvertisementDataSection,
        BluetoothLEAdvertisementDataTypes, BluetoothLEManufacturerData,
    };

    fn manufacturer_advertisement() -> BluetoothLEAdvertisement {
        crate::bluetooth::winrt::ensure_com_initialized();
        let advertisement = BluetoothLEAdvertisement::new().unwrap();
        let manufacturer = XiaomiAdvPayloadBuilder::new(1, [1, 2, 3, 4]).build();
        let buffer = crate::bluetooth::winrt::vec_to_buffer(&manufacturer).unwrap();
        let data = BluetoothLEManufacturerData::Create(XIAOMI_MANUFACTURER_ID, &buffer).unwrap();
        advertisement.ManufacturerData().unwrap().Append(&data).unwrap();
        advertisement
    }

    fn add_clipboard_service(advertisement: &BluetoothLEAdvertisement, topic: TopicMessage) {
        let payload = topic.to_message_data().unwrap();
        let encoded = encode_static_topic_message(&[StaticTopicRecord {
            topic_id: UNIVERSAL_CLIPBOARD_TOPIC_ID,
            sequence: 1,
            base_data: payload.base_data,
            extend_data: payload.extend_data,
        }])
        .unwrap();
        let encrypted = AdvertisingEncryptor::new(&[7; 32], 1)
            .encrypt_fcc0_payload(&encoded[1..]);
        let mut service_data = vec![0xC0, 0xFC];
        service_data.extend(build_fcc0_service_data([1, 2, 3, 4], [5, 6], "phone", &encrypted));
        let buffer = crate::bluetooth::winrt::vec_to_buffer(&service_data).unwrap();
        let section = BluetoothLEAdvertisementDataSection::Create(
            BluetoothLEAdvertisementDataTypes::ServiceData16BitUuids().unwrap(),
            &buffer,
        )
        .unwrap();
        advertisement.DataSections().unwrap().Append(&section).unwrap();
    }

    #[test]
    fn mixed_advertisement_delivers_inline_clipboard() {
        let advertisement = manufacturer_advertisement();
        add_clipboard_service(&advertisement, TopicMessage::new_text(4, "短文本"));
        let parsed = parse_winrt_advertisement(&advertisement, Address::default(), Some(-50))
            .expect("应识别小米广播");
        let event = BleClipboardCoordinator::new().try_decrypt_fcc0_event(
            parsed.fcc0_a2_payload.as_deref().expect("应保留 FCC0 载荷"),
            &[([7; 32], "phone".into())],
        );
        assert_eq!(
            event,
            Some(InboundBleClipboard::InlineText {
                text: "短文本".into(),
                source_name: "phone".into(),
                sequence_id: 4,
            })
        );
    }

    #[test]
    fn mixed_advertisement_delivers_advanced_clipboard_metadata() {
        let advertisement = manufacturer_advertisement();
        add_clipboard_service(
            &advertisement,
            TopicMessage {
                base: BaseMessage {
                    sequence_id: 5,
                    is_need_advance_channel: true,
                    mime_codes: vec![MimeCode::Text],
                },
                extend: ExtendMessage::Empty,
            },
        );
        let parsed = parse_winrt_advertisement(&advertisement, Address::default(), None)
            .expect("应识别小米广播");
        let event = BleClipboardCoordinator::new().try_decrypt_fcc0_event(
            parsed.fcc0_a2_payload.as_deref().expect("应保留 FCC0 载荷"),
            &[([7; 32], "phone".into())],
        );
        assert_eq!(
            event,
            Some(InboundBleClipboard::RequiresGattPull {
                source_name: "phone".into(),
                sequence_id: 5,
                item_id: 0,
                mime_code: MimeCode::Text as u8,
            })
        );
    }

    #[test]
    fn manufacturer_only_advertisement_remains_discoverable() {
        let advertisement = manufacturer_advertisement();
        let parsed = parse_winrt_advertisement(&advertisement, Address::default(), None)
            .expect("应识别旧版厂商广播");
        assert!(!parsed.is_fcc0);
        assert_eq!(parsed.id_hash.as_deref(), Some(&[1, 2, 3, 4][..]));
    }
}
