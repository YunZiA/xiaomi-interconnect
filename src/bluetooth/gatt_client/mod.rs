//! Xiaomi HyperOS 手机的 BLE GATT 客户端。
//!
//! 连接手机、定位 0xFCC0（HyperOS 4）/ 0xFDAA（MIUI、老 HyperOS）服务，
//! 在写特征上发送帧、在通知特征上接收帧。平台差异（BlueZ / WinRT）收敛在
//! `backend` 模块里：本文件只保留与平台无关的
//!
//! 1. `BleDataFormatter`（0x55AA）与遗留 `0xFDAA` 分帧、重组；
//! 2. 分片写入与 ACK 节流；
//! 3. 通知订阅与后台订阅者循环。
//!
//! 协议实现（剪贴板长文本、MiShare、响铃）在 `clipboard_gatt` / `mishare_gatt` /
//! `ringfind_gatt` 中，全部走同一份 `GattClient`。

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use super::bluez_adapter::{Adapter, Address};

#[cfg(target_os = "linux")]
mod linux_backend;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod stub_backend;
#[cfg(target_os = "windows")]
mod winrt_backend;

#[cfg(target_os = "linux")]
use linux_backend as backend;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
use stub_backend as backend;
#[cfg(target_os = "windows")]
use winrt_backend as backend;

/// 按 BLE 地址粒度的 GATT 会话锁注册表。
///
/// Windows BLE 支持多 LE 链路并发：不同设备的 GATT 会话互不阻塞。同一设备的
/// 连接→订阅→写→响应状态机仍由各自的锁串行保护（WinRT 句柄复用与协议时序都
/// 要求单设备串行）。键为会话建立时的广播地址：BLE 随机私有地址（RPA）轮换后
/// 同一手机理论上会短暂对应不同键，最坏情况是该手机短时间内出现两个并发 GATT
/// 客户端，手机 BLE 栈可正常承受。注册条目随已知设备增长，数量有界、不回收。
static GATT_SESSION_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<Address, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// 获取设备级 GATT 会话锁；同一地址始终返回同一把锁。
pub fn gatt_session_lock(addr: Address) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = GATT_SESSION_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(locks.entry(addr).or_default())
}

static HIGH_PRIORITY_GATT_PENDING: AtomicUsize = AtomicUsize::new(0);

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

/// 平台无关的通知流：底层是 `mpsc`，同时持有平台侧的转发任务句柄（Windows 没有转发任务）。
pub struct GattNotifications {
    rx: mpsc::Receiver<Vec<u8>>,
    forwarder: Option<JoinHandle<()>>,
}

impl GattNotifications {
    pub(crate) fn new(rx: mpsc::Receiver<Vec<u8>>, forwarder: Option<JoinHandle<()>>) -> Self {
        Self { rx, forwarder }
    }

    /// 等待下一条通知；通道关闭时返回 `None`。
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    async fn stop_forwarder(&mut self) {
        if let Some(handle) = self.forwarder.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for GattNotifications {
    fn drop(&mut self) {
        if let Some(handle) = self.forwarder.take() {
            handle.abort();
        }
    }
}

/// 已连接的 GATT 客户端：写特征 + 通知特征，平台句柄藏在 `link` 里。
pub struct GattClient {
    pub address: Address,
    pub seq: AtomicU16,
    pub is_fdaa: bool,
    link: backend::Link,
}

impl GattClient {
    /// Connect to target device and locate Xiaomi 0xFCC0 / 0xFDAA characteristics.
    pub async fn connect(adapter: &Adapter, preferred_addr: Address) -> Result<Self> {
        let (link, address, is_fdaa) = backend::Link::open(adapter, preferred_addr).await?;
        Ok(Self {
            address,
            seq: AtomicU16::new(0),
            is_fdaa,
            link,
        })
    }

    /// 订阅通知特征；返回的流在 drop 时释放订阅。
    pub async fn subscribe_notifications(&self) -> Result<GattNotifications> {
        self.link.subscribe().await
    }

    /// Send a byte payload to Primary Characteristic formatted with either 0xFDAA framing
    /// (`is_fdaa == true`) or BleDataFormatter (`0x55AA`, `is_fdaa == false`),
    /// automatically fragmenting into safe MTU chunks if needed.
    pub async fn write_payload(&self, data: &[u8]) -> Result<()> {
        self.write_payload_paced(data, 400, Duration::from_millis(12))
            .await
    }

    /// Synchronized BLE GATT writer for MiShare file data blocks:
    /// uses ATT Write Request (write-with-response) fragments so each fragment waits
    /// for the phone's radio-level ATT Write Response ACK instead of buffering ahead.
    /// This keeps PC UI progress 1:1 synchronized with the phone's received progress.
    pub async fn write_stream_payload(&self, data: &[u8]) -> Result<()> {
        if self.is_fdaa {
            return self
                .write_payload_paced(data, 400, Duration::from_millis(30))
                .await;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunk_size = self.link.frame_payload_capacity(400);
        let chunks: Vec<&[u8]> = data.chunks(chunk_size).collect();
        let total_chunks = chunks.len();

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut flags = 0u8;
            if idx == 0 {
                flags |= 0x80;
            }
            if idx + 1 == total_chunks {
                flags |= 0x40;
            }
            let buf = build_fcc0_fragment(seq, idx as u8, flags, chunk);

            if seq <= 20 || seq % 200 == 0 {
                info!(%self.address, seq, idx, total_chunks, bytes = buf.len(), "Writing ACK-paced BleDataFormatter fragment to GATT");
            }
            if self.link.write_fragment(&buf, true).await.is_err() {
                self.link
                    .write_fragment(&buf, false)
                    .await
                    .context("Characteristic write failed")?;
                sleep(Duration::from_millis(30)).await;
            }
        }
        Ok(())
    }

    async fn write_payload_paced(
        &self,
        data: &[u8],
        requested_chunk: usize,
        inter_fragment_delay: Duration,
    ) -> Result<()> {
        if self.is_fdaa {
            let framed = encode_fdaa_payload(data);
            let chunk_size = self.link.fragment_capacity(requested_chunk);
            let chunks: Vec<&[u8]> = framed.chunks(chunk_size).collect();
            let total_chunks = chunks.len();
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let is_last = idx == total_chunks - 1;
                debug!(%self.address, idx, total_chunks, bytes = chunk.len(), "Writing 0xFDAA fragment to GATT");
                self.link
                    .write_fragment(chunk, false)
                    .await
                    .context("Characteristic write failed")?;
                if !is_last {
                    sleep(inter_fragment_delay).await;
                }
            }
            return Ok(());
        }

        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunk_size = self.link.frame_payload_capacity(requested_chunk);
        let chunks: Vec<&[u8]> = data.chunks(chunk_size).collect();
        let total_chunks = chunks.len();

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut flags = 0u8;
            if idx == 0 {
                flags |= 0x80;
            }
            if idx + 1 == total_chunks {
                flags |= 0x40;
            }
            let buf = build_fcc0_fragment(seq, idx as u8, flags, chunk);

            if seq <= 5 || seq % 200 == 0 {
                debug!(%self.address, seq, idx, total_chunks, bytes = buf.len(), "Writing BleDataFormatter fragment to GATT");
            }
            match self.link.write_fragment(&buf, false).await {
                Ok(()) => {
                    if seq <= 5 || seq % 200 == 0 {
                        debug!(%self.address, seq, idx, "Successfully wrote BleDataFormatter fragment to GATT");
                    }
                }
                Err(err) => {
                    // 实测 464 次写失败根因均为「对象已关闭」（链路已断），同碎片
                    // 重写无法恢复；直接失败让上层整轮重试接管，不在此处补救。
                    warn!(%self.address, seq, idx, ?err, "Failed to write BleDataFormatter fragment to GATT");
                    return Err(err).context("Characteristic write failed");
                }
            }

            if idx + 1 < total_chunks {
                sleep(inter_fragment_delay).await;
            }
        }
        Ok(())
    }
}

/// 构造一个 `0x55AA` 帧（8 字节头 + payload）。
fn build_fcc0_fragment(seq: u16, chunk_idx: u8, flags: u8, chunk: &[u8]) -> Vec<u8> {
    let total_len = 8 + chunk.len();
    let header_len = 8usize;
    let mut buf = Vec::with_capacity(total_len);
    buf.push(0x55);
    buf.push(0xAA);
    buf.push(((total_len >> 4) & 0xFF) as u8);
    buf.push((((total_len & 0x0F) << 4) | (header_len & 0x0F)) as u8);
    buf.push((seq >> 8) as u8);
    buf.push((seq & 0xFF) as u8);
    buf.push(chunk_idx);
    buf.push(flags);
    buf.extend_from_slice(chunk);
    buf
}

mod clipboard_gatt;
pub(crate) mod clipboard_priority;
pub(crate) use clipboard_gatt::is_clipboard_poll_preempted;
mod mirror_gatt;
pub use mirror_gatt::MirrorBleNegotiatedEndpoint;
mod mishare_gatt;
mod ringfind_gatt;
