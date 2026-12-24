//! GATT 线路分帧与错误分类，不依赖平台驱动。

pub use crate::domain::failure::GattPeerDisconnected;

pub fn is_gatt_peer_disconnected(error: &anyhow::Error) -> bool {
    error.downcast_ref::<GattPeerDisconnected>().is_some()
}

pub fn retry_gatt_transport_error(error: &anyhow::Error, retry_timeout: bool) -> bool {
    if is_gatt_peer_disconnected(error) {
        return false;
    }
    let message = format!("{error:#}");
    message.contains("Not Connected")
        || message.contains("Not connected")
        || message.contains("GATT 链路已失效")
        || message.contains("外设已断开")
        || (retry_timeout && (message.contains("timed out") || message.contains("超时")))
}

#[cfg(test)]
mod peer_disconnect_tests {
    use super::*;

    #[test]
    fn explicit_peer_shutdown_never_retries_even_with_transport_context() {
        let refused = anyhow::Error::new(GattPeerDisconnected).context("connection timed out");
        assert!(!retry_gatt_transport_error(&refused, true));
        assert!(!retry_gatt_transport_error(&refused, false));
        assert!(retry_gatt_transport_error(
            &anyhow::anyhow!("Not Connected"),
            false
        ));
    }

    #[test]
    fn corebluetooth_chinese_disconnect_and_timeout_errors_follow_retry_policy() {
        for disconnect_msg in ["GATT 链路已失效", "CoreBluetooth 外设已断开"] {
            assert!(retry_gatt_transport_error(
                &anyhow::anyhow!("{disconnect_msg}"),
                false
            ));
            assert!(retry_gatt_transport_error(
                &anyhow::anyhow!("{disconnect_msg}"),
                true
            ));
            let wrapped = anyhow::Error::new(GattPeerDisconnected).context(disconnect_msg);
            assert!(!retry_gatt_transport_error(&wrapped, false));
            assert!(!retry_gatt_transport_error(&wrapped, true));
        }

        let timeout_err = anyhow::anyhow!("CoreBluetooth GATT 写入超时");
        assert!(!retry_gatt_transport_error(&timeout_err, false));
        assert!(retry_gatt_transport_error(&timeout_err, true));
        let wrapped_timeout =
            anyhow::Error::new(GattPeerDisconnected).context("CoreBluetooth GATT 写入超时");
        assert!(!retry_gatt_transport_error(&wrapped_timeout, true));
    }
}

/// 将载荷封装为 Lyra `BleDataFormatter` 单帧（魔数 0x55AA）。
pub fn encode_ble_data_formatter(payload: &[u8], seq: u16) -> Vec<u8> {
    super::ingress::encode_ble_0x55aa_frame(seq, 0, 0xC0, payload)
}

/// 如果存在 `BleDataFormatter` 帧头，则返回去除帧头及 CRC 的载荷。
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

/// 按旧版 0xFDAA 格式编码（`bt/l.java:87-152`、`BleGattServer.java:100-135, 274-288`）：
/// 对 0xFE 和 0xFF 分别做字节转义，并在前面加入 `[0xFF, 长度高字节, 长度低字节]`。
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

/// 去除可选长度头，按旧版规则反转义；兼容 `bt/l.java:87-121` 中的 `[0xFF, 0xFE]`。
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

/// GATT 多片段重组器，兼容 0x55AA 与带长度头及字节转义的 0xFDAA。每条物理连接独立使用。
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

    /// 输入单个通知或写入片段；仅在完整帧重组结束时返回载荷。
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
