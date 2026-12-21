//! GATT 服务端按平台对端隔离分片重组。平台标识仅用于会话隔离，不代表应用层信任。

use super::GattFrameReassembler;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct InboundGattPacket {
    pub peer: String,
    pub payload: Vec<u8>,
}

#[derive(Default)]
pub struct PeerReassemblers {
    peers: HashMap<String, (Instant, GattFrameReassembler)>,
}

impl PeerReassemblers {
    pub fn remove(&mut self, peer: &str) {
        self.peers.remove(peer);
    }

    pub fn feed(&mut self, peer: &str, data: &[u8]) -> Option<InboundGattPacket> {
        if peer.is_empty() {
            return None;
        }
        let now = Instant::now();
        self.peers
            .retain(|_, (seen, _)| now.saturating_duration_since(*seen) < Duration::from_secs(60));
        if !self.peers.contains_key(peer) && self.peers.len() >= 32 {
            return None;
        }
        let (seen, reassembler) = self
            .peers
            .entry(peer.to_owned())
            .or_insert_with(|| (now, GattFrameReassembler::new()));
        *seen = now;
        reassembler.feed(data).map(|payload| InboundGattPacket {
            peer: peer.to_owned(),
            payload,
        })
    }
}

/// 单个通知能承载的最大字节数：遍历有效订阅者取最小值，无有效值时回退默认 ATT 20 字节，且不低于 20。
pub fn compute_notification_capacity(sizes: impl IntoIterator<Item = usize>) -> usize {
    let mut min_size: Option<usize> = None;
    for size in sizes {
        if size > 0 {
            min_size = Some(min_size.map_or(size, |cur| cur.min(size)));
        }
    }
    min_size.unwrap_or(20).max(20)
}

/// 构造单帧 `0x55AA`（8 字节头 + 载荷）。
pub(crate) fn encode_ble_0x55aa_frame(seq: u16, chunk_idx: u8, flags: u8, chunk: &[u8]) -> Vec<u8> {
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

/// 按每片最大载荷字节数将载荷拆分为 `0x55AA` 分片序列（首片 `0x80`、尾片 `0x40`、单片 `0xC0`）。
pub fn encode_ble_0x55aa_fragments(
    payload: &[u8],
    seq: u16,
    max_payload_per_fragment: usize,
) -> Vec<Vec<u8>> {
    let max_payload = max_payload_per_fragment.max(1);
    let chunks: Vec<&[u8]> = payload.chunks(max_payload).collect();
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            let mut flags = 0u8;
            if idx == 0 {
                flags |= 0x80;
            }
            if idx + 1 == total {
                flags |= 0x40;
            }
            encode_ble_0x55aa_frame(seq, idx as u8, flags, chunk)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_capacity_uses_min_positive_with_20_byte_floor() {
        assert_eq!(compute_notification_capacity(std::iter::empty()), 20);
        assert_eq!(compute_notification_capacity([0, 0]), 20);
        assert_eq!(compute_notification_capacity([517]), 517);
        assert_eq!(compute_notification_capacity([517, 247, 0]), 247);
        assert_eq!(compute_notification_capacity([12]), 20);
    }

    #[test]
    fn ble_0x55aa_fragments_roundtrip_through_peer_reassembler() {
        let payload: Vec<u8> = (0..1100u32).map(|i| (i % 251) as u8).collect();
        let frames = encode_ble_0x55aa_fragments(&payload, 7, 400);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0][7], 0x80);
        assert_eq!(frames[1][7], 0x00);
        assert_eq!(frames[2][7], 0x40);

        let mut reassembly = PeerReassemblers::default();
        assert!(reassembly.feed("peer-1", &frames[0]).is_none());
        assert!(reassembly.feed("peer-1", &frames[1]).is_none());
        let pkt = reassembly.feed("peer-1", &frames[2]).unwrap();
        assert_eq!(pkt.payload, payload);
    }

    #[test]
    fn interleaved_valid_fragments_keep_their_own_peer_identity() {
        let a = crate::gatt_wire::encode_fdaa_payload(b"fixture-a");
        let b = crate::gatt_wire::encode_fdaa_payload(b"fixture-b");
        let mut reassembly = PeerReassemblers::default();
        assert!(reassembly.feed("fixture-peer-a", &a[..4]).is_none());
        assert!(reassembly.feed("fixture-peer-b", &b[..4]).is_none());
        let a = reassembly.feed("fixture-peer-a", &a[4..]).unwrap();
        let b = reassembly.feed("fixture-peer-b", &b[4..]).unwrap();
        assert_eq!(
            (a.peer.as_str(), a.payload.as_slice()),
            ("fixture-peer-a", b"fixture-a".as_slice())
        );
        assert_eq!(
            (b.peer.as_str(), b.payload.as_slice()),
            ("fixture-peer-b", b"fixture-b".as_slice())
        );
    }
}
