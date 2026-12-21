//! BlueZ GATT Client for Xiaomi HyperOS phones.
//!
//! Connects to nearby Xiaomi phones, discovers the 0xFDAA service,
//! targets Primary Characteristic (00000007-09da-4bed-9652-f507366fcfc5) for writes
//! and Notify Characteristic (00000009-09da-4bed-9652-f507366fcfc5) for notifications.
//!
//! Implements:
//! 1. NetBus logical channel handshake (`LOGI_CONN_REQUEST`, medium_type = 2).
//! 2. Pulling long text via RequestThumbnailInfo / RequestTextContent.
//! 3. Continuous background subscriber streaming clipboard notifications.
#![cfg_attr(not(target_os = "linux"), allow(unused_imports, dead_code))]

use anyhow::{bail, Context, Result};
use super::bluez_adapter::{Adapter, Address};
#[cfg(target_os = "linux")]
use bluer::gatt::remote::Characteristic;
#[cfg(target_os = "linux")]
use bluer::Device;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_stream::StreamExt;
use tracing::{debug, info, warn};

static GATT_SESSION_MUTEX: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
static HIGH_PRIORITY_GATT_PENDING: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// RAII guard that marks an interactive BLE GATT operation (MiShare / RingFind)
/// as pending or active so background clipboard pulls yield immediately.
pub struct HighPriorityGattGuard;

impl HighPriorityGattGuard {
    pub fn enter() -> Self {
        HIGH_PRIORITY_GATT_PENDING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for HighPriorityGattGuard {
    fn drop(&mut self) {
        HIGH_PRIORITY_GATT_PENDING.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn is_high_priority_gatt_pending() -> bool {
    HIGH_PRIORITY_GATT_PENDING.load(Ordering::Acquire) > 0
}

use super::constants::{
    GATT_CHAR_NOTIFY_UUID, GATT_CHAR_PRIMARY_UUID, XIAOMI_BLE_SERVICE_UUID,
    XIAOMI_BLE_SERVICE_UUID_FCC0,
};

/// Wrap payload in Xiaomi Lyra `BleDataFormatter` framing (Magic 0x55AA).
pub fn encode_ble_data_formatter(payload: &[u8], seq: u16) -> Vec<u8> {
    let total_len = 8 + payload.len();
    let header_len = 8;
    let mut buf = Vec::with_capacity(8 + payload.len());
    buf.push(0x55);
    buf.push(0xAA);
    buf.push(((total_len >> 4) & 0xFF) as u8);
    buf.push((((total_len & 0x0F) << 4) | (header_len & 0x0F)) as u8);
    buf.push((seq >> 8) as u8);
    buf.push((seq & 0xFF) as u8);
    buf.push(0x00); // packet_type
    buf.push(0xC0); // flags: first = 1 (bit 7), last = 1 (bit 6)
    buf.extend_from_slice(payload);
    buf
}
/// Strip Xiaomi Lyra `BleDataFormatter` framing (Magic 0x55AA) if present.
pub fn decode_ble_data_formatter(data: &[u8]) -> &[u8] {
    if data.len() >= 8 && data[0] == 0x55 && data[1] == 0xAA {
        let header_len = (data[3] & 0x0F) as usize;
        let flags = data[7];
        let has_crc = (flags & 0x20) != 0;
        let payload_start = header_len.min(data.len());
        let payload_end = if has_crc && data.len() >= payload_start + 4 {
            data.len() - 4
        } else {
            data.len()
        };
        &data[payload_start..payload_end]
    } else {
        data
    }
}

/// Encode payload with legacy 0xFDAA framing (`bt/l.java:87-152`, `BleGattServer.java:100-135, 274-288`):
/// byte-stuff `0xFE -> [0xFE, 0x00]` and `0xFF -> [0xFE, 0x01]`, then prepend
/// `[0xFF, (stuffed_len >> 8) as u8, (stuffed_len & 0xFF) as u8]`.
pub fn encode_fdaa_payload(payload: &[u8]) -> Vec<u8> {
    let mut stuffed = Vec::with_capacity(payload.len() + 16);
    for &b in payload {
        match b {
            0xFE => stuffed.extend_from_slice(&[0xFE, 0x00]),
            0xFF => stuffed.extend_from_slice(&[0xFE, 0x01]),
            other => stuffed.push(other),
        }
    }
    let stuffed_len = stuffed.len();
    let mut out = Vec::with_capacity(3 + stuffed_len);
    out.push(0xFF);
    out.push(((stuffed_len >> 8) & 0xFF) as u8);
    out.push((stuffed_len & 0xFF) as u8);
    out.extend_from_slice(&stuffed);
    out
}

/// Strip `[0xFF, len_hi, len_lo]` if present and unstuff `[0xFE, 0x00] -> 0xFE`, `[0xFE, 0x01] -> 0xFF`
/// (as well as `[0xFF, 0xFE] -> 0xFF` from `bt/l.java:87-121`).
pub fn decode_fdaa_payload(data: &[u8]) -> Vec<u8> {
    let body = if data.len() >= 3 && data[0] == 0xFF && data[1] < 0xFE {
        &data[3..]
    } else {
        data
    };
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        let b = body[i];
        if b == 0xFE && i + 1 < body.len() {
            match body[i + 1] {
                0x00 => {
                    out.push(0xFE);
                    i += 2;
                    continue;
                }
                0x01 => {
                    out.push(0xFF);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        } else if b == 0xFF && i + 1 < body.len() && body[i + 1] == 0xFE {
            let next_is_escape = i + 2 < body.len() && (body[i + 2] == 0x00 || body[i + 2] == 0x01);
            if !next_is_escape {
                out.push(0xFF);
                i += 2;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    out
}

/// Reassembler for multi-chunk GATT payloads framed with either `0x55AA` (`BleDataFormatter`)
/// or `0xFDAA` (`[0xFF, len_hi, len_lo]` + byte stuffing).
#[derive(Default)]
pub struct GattFrameReassembler {
    fcc0_chunks: std::collections::BTreeMap<u8, Vec<u8>>,
    fcc0_seq: Option<u16>,
    fcc0_total_chunks: Option<usize>,
    fdaa_buf: Vec<u8>,
    fdaa_remaining: usize,
}

impl GattFrameReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.fcc0_chunks.clear();
        self.fcc0_seq = None;
        self.fcc0_total_chunks = None;
        self.fdaa_buf.clear();
        self.fdaa_remaining = 0;
    }
    /// Feed a single GATT notification or write chunk; returns `Some(payload)` once a complete
    /// frame has been reassembled and unframed.
    pub fn feed(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        if data.is_empty() {
            return None;
        }

        let is_fdaa_start = data.len() >= 3
            && data[0] == 0xFF
            && data[1] < 0xFE
            && !(data.len() >= 5 && data[3] == 0x55 && data[4] == 0xAA);

        if is_fdaa_start {
            self.fdaa_buf.clear();
            let declared_len = ((data[1] as usize) << 8) | (data[2] as usize);
            let body = &data[3..];
            if declared_len == 0 {
                self.fdaa_remaining = 0;
                return Some(Vec::new());
            }
            if body.len() >= declared_len {
                self.fdaa_remaining = 0;
                return Some(decode_fdaa_payload(&body[..declared_len]));
            } else {
                self.fdaa_buf.extend_from_slice(body);
                self.fdaa_remaining = declared_len - body.len();
                return None;
            }
        }

        if self.fdaa_remaining > 0 {
            if data.len() < self.fdaa_remaining {
                self.fdaa_buf.extend_from_slice(data);
                self.fdaa_remaining -= data.len();
                return None;
            } else if data.len() == self.fdaa_remaining {
                self.fdaa_buf.extend_from_slice(data);
                self.fdaa_remaining = 0;
                let stuffed = std::mem::take(&mut self.fdaa_buf);
                return Some(decode_fdaa_payload(&stuffed));
            } else {
                self.fdaa_buf.clear();
                self.fdaa_remaining = 0;
                return None;
            }
        }

        let stripped = if data.len() >= 5 && data[0] == 0xFF && data[3] == 0x55 && data[4] == 0xAA {
            &data[3..]
        } else {
            data
        };

        if stripped.len() >= 8 && stripped[0] == 0x55 && stripped[1] == 0xAA {
            let header_len = (stripped[3] & 0x0F) as usize;
            let seq = u16::from_be_bytes([stripped[4], stripped[5]]);
            let chunk_idx = stripped[6];
            let flags = stripped[7];
            let is_first = (flags & 0x80) != 0;
            let is_last = (flags & 0x40) != 0;
            let has_crc = (flags & 0x20) != 0;
            let payload_start = header_len.min(stripped.len());
            let payload_end = if has_crc && stripped.len() >= payload_start + 4 {
                stripped.len() - 4
            } else {
                stripped.len()
            };
            let chunk_data = &stripped[payload_start..payload_end];

            if is_first && is_last {
                self.fcc0_chunks.clear();
                self.fcc0_seq = None;
                self.fcc0_total_chunks = None;
                return Some(chunk_data.to_vec());
            }

            if is_first {
                let matches_inflight = self
                    .fcc0_seq
                    .is_some_and(|s| s == seq || s == seq.wrapping_add(1));
                if !matches_inflight {
                    self.fcc0_chunks.clear();
                    self.fcc0_total_chunks = None;
                }
                self.fcc0_seq = Some(seq);
                self.fcc0_chunks.insert(0, chunk_data.to_vec());
            } else {
                if self.fcc0_seq.is_none() {
                    self.fcc0_seq = Some(seq);
                }
                self.fcc0_chunks.insert(chunk_idx, chunk_data.to_vec());
                if is_last {
                    self.fcc0_total_chunks = Some((chunk_idx as usize) + 1);
                }
            }

            if let Some(total) = self.fcc0_total_chunks {
                if (0..total as u8).all(|i| self.fcc0_chunks.contains_key(&i)) {
                    let mut out = Vec::new();
                    for i in 0..total as u8 {
                        if let Some(part) = self.fcc0_chunks.get(&i) {
                            out.extend_from_slice(part);
                        }
                    }
                    self.fcc0_chunks.clear();
                    self.fcc0_seq = None;
                    self.fcc0_total_chunks = None;
                    return Some(out);
                }
            }
            return None;
        }

        Some(stripped.to_vec())
    }
}

/// Active connected GATT client to a Xiaomi phone with access to Write (00000007)
/// and Notify (00000009) characteristics.
#[cfg(target_os = "linux")]
pub struct GattClient {
    pub device: Device,
    pub primary_char: Characteristic,
    pub notify_char: Characteristic,
    pub address: Address,
    pub seq: AtomicU16,
    pub is_fdaa: bool,
}

#[cfg(target_os = "linux")]
impl GattClient {
    /// Connect to target device and locate Xiaomi 0xFDAA characteristics.
    pub async fn connect(adapter: &Adapter, preferred_addr: Address) -> Result<Self> {
        let mut active_addr = preferred_addr;
        let mut device = adapter
            .device(active_addr)
            .context("Failed to get device from adapter")?;
        for attempt in 0..2 {
            if device.is_connected().await.unwrap_or(false) {
                break;
            }
            debug!(addr = %active_addr, attempt, "Connecting to LE device...");
            let _ = timeout(Duration::from_secs(4), device.connect()).await;
            if device.is_connected().await.unwrap_or(false) {
                break;
            }
            if attempt == 0 {
                sleep(Duration::from_millis(250)).await;
            }
        }
        if !device.is_connected().await.unwrap_or(false) {
            let target_alias = device.alias().await.unwrap_or_default();
            if !target_alias.is_empty() {
                if let Ok(addrs) = adapter.device_addresses().await {
                    for cand_addr in addrs {
                        if cand_addr == active_addr {
                            continue;
                        }
                        if let Ok(cand_dev) = adapter.device(cand_addr) {
                            if cand_dev.alias().await.unwrap_or_default() == target_alias {
                                if cand_dev.is_connected().await.unwrap_or(false) {
                                    info!(from = %active_addr, to = %cand_addr, alias = %target_alias, "Switched to already-connected sibling BLE RPA");
                                    active_addr = cand_addr;
                                    device = cand_dev;
                                    break;
                                }
                                let _ = timeout(Duration::from_secs(3), cand_dev.connect()).await;
                                if cand_dev.is_connected().await.unwrap_or(false) {
                                    info!(from = %active_addr, to = %cand_addr, alias = %target_alias, "Connected via sibling BLE RPA");
                                    active_addr = cand_addr;
                                    device = cand_dev;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        if !device.is_connected().await.unwrap_or(false) {
            bail!("BLE device {} is not connectable", active_addr);
        }
        // Wait up to 4.0 seconds for BlueZ to resolve GATT services (HyperOS 4 exposes 9 services)
        for _ in 0..80 {
            if device.is_services_resolved().await.unwrap_or(false) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        debug!(%preferred_addr, "Discovering GATT services...");
        let mut primary_char = None;
        let mut notify_char = None;
        let mut is_fdaa = false;
        // Pass 1: Prefer 0xFCC0 service for HyperOS 4.0 / Xiaomi 17
        for service in device.services().await? {
            let suuid = service.uuid().await?;
            if suuid == XIAOMI_BLE_SERVICE_UUID_FCC0 {
                for char in service.characteristics().await? {
                    let uuid = char.uuid().await?;
                    if uuid == uuid::Uuid::from_u128(0x00000001_09da_4bed_9652_f507366fcfc5) {
                        primary_char = Some(char);
                    } else if uuid == uuid::Uuid::from_u128(0x00000002_09da_4bed_9652_f507366fcfc5)
                    {
                        notify_char = Some(char);
                    }
                }
                if primary_char.is_some() && notify_char.is_some() {
                    debug!(%preferred_addr, "Found HyperOS 0xFCC0 Primary (00000001) and Notify (00000002)");
                    break;
                }
            }
        }

        // Pass 2: Fall back to legacy 0xFDAA if not resolved on 0xFCC0
        if primary_char.is_none() || notify_char.is_none() {
            primary_char = None;
            notify_char = None;
            for service in device.services().await? {
                let suuid = service.uuid().await?;
                if suuid == XIAOMI_BLE_SERVICE_UUID {
                    for char in service.characteristics().await? {
                        let uuid = char.uuid().await?;
                        if uuid == GATT_CHAR_PRIMARY_UUID {
                            primary_char = Some(char);
                        } else if uuid == GATT_CHAR_NOTIFY_UUID {
                            notify_char = Some(char);
                        }
                    }
                    if primary_char.is_some() && notify_char.is_some() {
                        is_fdaa = true;
                        debug!(%preferred_addr, "Found legacy 0xFDAA Primary (00000007) and Notify (00000009)");
                        break;
                    }
                }
            }
        }

        let primary_char = primary_char.ok_or_else(|| {
            anyhow::anyhow!(
                "GATT Primary Write characteristic not found on {}",
                preferred_addr
            )
        })?;
        let notify_char = notify_char.ok_or_else(|| {
            anyhow::anyhow!("GATT Notify characteristic not found on {}", preferred_addr)
        })?;

        info!(preferred_addr = %active_addr, "Located Xiaomi Continuity Primary and Notify characteristics");
        Ok(Self {
            device,
            primary_char,
            notify_char,
            address: active_addr,
            seq: AtomicU16::new(0),
            is_fdaa,
        })
    }

    /// Send a byte payload to Primary Characteristic formatted with either 0xFDAA framing
    /// (`is_fdaa == true`) or BleDataFormatter (`0x55AA`, `is_fdaa == false`),
    /// automatically fragmenting into safe MTU chunks if needed.
    pub async fn write_payload(&self, data: &[u8]) -> Result<()> {
        self.write_payload_paced(data, 400, Duration::from_millis(12)).await
    }

    /// Synchronized BLE GATT writer for MiShare file data blocks:
    /// uses ATT Write Request (`WriteOp::Request`, write-with-response) with 450-byte fragments
    /// so each fragment waits for the phone's radio-level ATT Write Response ACK instead of
    /// buffering ahead in `bluetoothd`'s `write-without-response` queue.
    /// This keeps PC UI progress 1:1 synchronized with the phone's received progress.
    pub async fn write_stream_payload(&self, data: &[u8]) -> Result<()> {
        if self.is_fdaa {
            return self
                .write_payload_paced(data, 400, Duration::from_millis(30))
                .await;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunks: Vec<&[u8]> = data.chunks(400).collect();
        let total_chunks = chunks.len();
        let req = bluer::gatt::remote::CharacteristicWriteRequest {
            op_type: bluer::gatt::WriteOp::Request,
            ..Default::default()
        };

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let is_first = idx == 0;
            let is_last = idx == total_chunks - 1;
            let mut flags = 0u8;
            if is_first {
                flags |= 0x80;
            }
            if is_last {
                flags |= 0x40;
            }

            let total_len = 8 + chunk.len();
            let header_len = 8;
            let mut buf = Vec::with_capacity(8 + chunk.len());
            buf.push(0x55);
            buf.push(0xAA);
            buf.push(((total_len >> 4) & 0xFF) as u8);
            buf.push((((total_len & 0x0F) << 4) | (header_len & 0x0F)) as u8);
            buf.push((seq >> 8) as u8);
            buf.push((seq & 0xFF) as u8);
            buf.push(idx as u8);
            buf.push(flags);
            buf.extend_from_slice(chunk);

            if seq <= 20 || seq % 200 == 0 {
                info!(%self.address, seq, idx, total_chunks, bytes = buf.len(), "Writing ACK-paced BleDataFormatter fragment to GATT");
            }
            match self.primary_char.write_ext(&buf, &req).await {
                Ok(()) => {
                    if seq <= 5 || seq % 200 == 0 {
                        debug!(%self.address, seq, idx, "Phone ACKed BleDataFormatter fragment over GATT");
                    }
                }
                Err(_) => {
                    self.primary_char
                        .write(&buf)
                        .await
                        .context("Characteristic write failed")?;
                    sleep(Duration::from_millis(30)).await;
                }
            }
        }
        Ok(())
    }

    async fn write_payload_paced(
        &self,
        data: &[u8],
        chunk_size: usize,
        inter_fragment_delay: Duration,
    ) -> Result<()> {
        if self.is_fdaa {
            let framed = encode_fdaa_payload(data);
            let chunks: Vec<&[u8]> = framed.chunks(chunk_size).collect();
            let total_chunks = chunks.len();
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let is_last = idx == total_chunks - 1;
                debug!(%self.address, idx, total_chunks, bytes = chunk.len(), "Writing 0xFDAA fragment to GATT");
                self.primary_char
                    .write(chunk)
                    .await
                    .context("Characteristic write failed")?;
                if !is_last {
                    sleep(inter_fragment_delay).await;
                }
            }
            return Ok(());
        }

        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunks: Vec<&[u8]> = data.chunks(chunk_size).collect();
        let total_chunks = chunks.len();

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let is_first = idx == 0;
            let is_last = idx == total_chunks - 1;
            let mut flags = 0u8;
            if is_first {
                flags |= 0x80;
            }
            if is_last {
                flags |= 0x40;
            }

            let total_len = 8 + chunk.len();
            let header_len = 8;
            let mut buf = Vec::with_capacity(8 + chunk.len());
            buf.push(0x55);
            buf.push(0xAA);
            buf.push(((total_len >> 4) & 0xFF) as u8);
            buf.push((((total_len & 0x0F) << 4) | (header_len & 0x0F)) as u8);
            buf.push((seq >> 8) as u8);
            buf.push((seq & 0xFF) as u8);
            buf.push(idx as u8);
            buf.push(flags);
            buf.extend_from_slice(chunk);

            if seq <= 5 || seq % 200 == 0 {
                debug!(%self.address, seq, idx, total_chunks, bytes = buf.len(), "Writing BleDataFormatter fragment to GATT");
            }
            match self.primary_char.write(&buf).await {
                Ok(()) => {
                    if seq <= 5 || seq % 200 == 0 {
                        debug!(%self.address, seq, idx, "Successfully wrote BleDataFormatter fragment to GATT");
                    }
                }
                Err(err) => {
                    warn!(%self.address, seq, idx, ?err, "Failed to write BleDataFormatter fragment to GATT");
                    return Err(err).context("Characteristic write failed");
                }
            }

            if !is_last {
                sleep(inter_fragment_delay).await;
            }
        }
        Ok(())
    }

}

#[cfg(target_os = "linux")]
mod clipboard_gatt;
#[cfg(target_os = "linux")]
mod mishare_gatt;
#[cfg(target_os = "linux")]
mod ringfind_gatt;

/// Active GATT subscriber connection to a single Xiaomi phone.
#[cfg(target_os = "linux")]
pub struct GattClientSubscriber {
    #[allow(dead_code)]
    target_addr: Address,
    alive: Arc<AtomicBool>,
    worker_handle: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl GattClientSubscriber {
    /// Connect to target phone, perform NetBus handshake, and stream notifications from 00000009.
    pub fn start(
        adapter: Arc<Adapter>,
        target_addr: Address,
        inbound_tx: mpsc::Sender<(Address, Vec<u8>)>,
    ) -> Self {
        let alive = Arc::new(AtomicBool::new(true));
        let is_alive = Arc::clone(&alive);

        let worker_handle = tokio::spawn(async move {
            info!(%target_addr, "Initiating GATT subscriber connection to Xiaomi phone");
            let mut retry_delay = Duration::from_secs(1);
            let mut consecutive_failures = 0;

            while is_alive.load(Ordering::Acquire) {
                match Self::connect_and_listen(&adapter, target_addr, &inbound_tx, &is_alive).await
                {
                    Ok(()) => {
                        debug!(%target_addr, "GATT session completed normally");
                        consecutive_failures = 0;
                        retry_delay = Duration::from_secs(1);
                    }
                    Err(err) => {
                        consecutive_failures += 1;
                        debug!(%target_addr, ?err, "GATT subscriber session disconnected or failed");
                        if consecutive_failures >= 3 {
                            debug!(%target_addr, "Retiring stale BLE address after 3 failures");
                            is_alive.store(false, Ordering::Release);
                            break;
                        }
                        sleep(retry_delay).await;
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(10));
                    }
                }
            }
        });

        Self {
            target_addr,
            alive,
            worker_handle: Some(worker_handle),
        }
    }

    async fn connect_and_listen(
        adapter: &Adapter,
        addr: Address,
        tx: &mpsc::Sender<(Address, Vec<u8>)>,
        is_alive: &AtomicBool,
    ) -> Result<()> {
        let client = GattClient::connect(adapter, addr).await?;

        info!(%addr, "Subscribing to Notify Characteristic");
        let notify_stream = client
            .notify_char
            .notify()
            .await
            .context("Failed to subscribe to notify")?;
        tokio::pin!(notify_stream);
        info!(%addr, "Subscribed successfully, performing handshake and listening for clipboard events");

        // Perform initial NetBus logical channel handshake after subscribing to notifications
        if let Err(err) = client
            .handshake_universal_clipboard(None, None, None, None, None)
            .await
        {
            warn!(%addr, ?err, "GATT logical channel handshake warning");
        }
        while is_alive.load(Ordering::Acquire) {
            tokio::select! {
                item = notify_stream.next() => {
                    let Some(data) = item else {
                        warn!(%addr, "Notification stream closed by peer");
                        break;
                    };
                    info!(%addr, bytes = data.len(), "Received GATT notification from phone");
                    if tx.send((addr, data)).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }

        Ok(())
    }

    /// Check whether subscriber thread is still actively running.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Stop subscriber.
    pub async fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.await;
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for GattClientSubscriber {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

#[cfg(not(target_os = "linux"))]
pub struct GattClient {
    pub address: Address,
    pub seq: AtomicU16,
    pub is_fdaa: bool,
}

#[cfg(not(target_os = "linux"))]
impl GattClient {
    pub async fn connect(_adapter: &Adapter, _preferred_addr: Address) -> Result<Self> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn write_payload(&self, _data: &[u8]) -> Result<()> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn handshake_universal_clipboard(
        &self,
        _d2d_keys: Option<&DirectionalD2dKeys>,
        _peer_key_index: Option<u32>,
        _local_cred: Option<&(String, Vec<u8>)>,
        _local_device_id: Option<&str>,
        _local_device_name: Option<&str>,
    ) -> Result<()> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn pull_long_text(
        &self,
        _sequence_id: u8,
        _d2d_keys: Option<&DirectionalD2dKeys>,
        _peer_key_index: Option<u32>,
        _local_cred: Option<&(String, Vec<u8>)>,
        _identity: Option<DeviceIdentity>,
        _adv_keys: &[([u8; 32], String)],
    ) -> Result<String> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
    pub async fn fetch_long_text(
        _adapter: Arc<Adapter>,
        _addr: Address,
        _sequence_id: u8,
        _d2d_keys: Option<DirectionalD2dKeys>,
        _peer_key_index: Option<u32>,
        _local_cred: Option<(String, Vec<u8>)>,
        _identity: Option<DeviceIdentity>,
        _adv_keys: &[([u8; 32], String)],
    ) -> Result<String> {
        anyhow::bail!("BlueZ is only supported on Linux")
    }
}

#[cfg(not(target_os = "linux"))]
pub struct GattClientSubscriber;

#[cfg(not(target_os = "linux"))]
impl GattClientSubscriber {
    pub fn start(
        _adapter: Arc<Adapter>,
        _target_addr: Address,
        _inbound_tx: mpsc::Sender<(Address, Vec<u8>)>,
    ) -> Self {
        Self
    }
    pub fn is_alive(&self) -> bool {
        false
    }
    pub async fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fdaa_payload_roundtrip_and_reassembly() {
        let original = vec![0x01, 0xFE, 0x00, 0xFF, 0x01, 0xFF, 0xFE, 0x42];
        let encoded = encode_fdaa_payload(&original);
        assert_eq!(encoded[0], 0xFF);
        let stuffed_len = ((encoded[1] as usize) << 8) | (encoded[2] as usize);
        assert_eq!(stuffed_len, encoded.len() - 3);
        assert_eq!(decode_fdaa_payload(&encoded), original);

        // Multi-chunk 0xFDAA reassembly
        let mut reassembler = GattFrameReassembler::new();
        let mid = encoded.len() / 2;
        assert!(reassembler.feed(&encoded[..mid]).is_none());
        assert_eq!(reassembler.feed(&encoded[mid..]), Some(original));
    }

}
