//! RTP 重排、丢包补偿与 RTCP NACK。

use super::*;

/// 构造 RFC 4585 RTCP Generic NACK（PT=205，FMT=1，16 字节）。
/// 参考 libmirror-jni.so 中 RTPSink::onPacketLost（0x172884）及
/// RTPSender::parseTSFB（0x14d68c）。
fn build_rtcp_generic_nack(media_ssrc: u32, pid: u16, blp: u16) -> [u8; 16] {
    let ssrc = media_ssrc.to_be_bytes();
    let pid_b = pid.to_be_bytes();
    let blp_b = blp.to_be_bytes();
    [
        0x81, 0xCD, 0x00, 0x03, 0xDE, 0xAD, 0xBE, 0xEF, ssrc[0], ssrc[1], ssrc[2], ssrc[3],
        pid_b[0], pid_b[1], blp_b[0], blp_b[1],
    ]
}

pub(super) struct RtpReorderBuffer {
    next_seq: Option<u16>,
    last_ssrc: u32,
    pending: std::collections::BTreeMap<u16, (std::time::Instant, Vec<u8>)>,
    nack_sent_at: std::collections::HashMap<u16, std::time::Instant>,
}

impl RtpReorderBuffer {
    pub(super) fn new() -> Self {
        Self {
            next_seq: None,
            last_ssrc: 0xDEAD_BEEF,
            pending: std::collections::BTreeMap::new(),
            nack_sent_at: std::collections::HashMap::new(),
        }
    }

    pub(super) fn ingest(&mut self, rtp_packet: &[u8]) -> Vec<Vec<u8>> {
        let Ok((hdr, _)) = RtpReceiver::parse_rtp_header(rtp_packet) else {
            return vec![rtp_packet.to_vec()];
        };
        self.last_ssrc = hdr.ssrc;
        let seq = hdr.sequence_number;
        self.nack_sent_at.remove(&seq);
        let Some(expected) = self.next_seq else {
            self.next_seq = Some(seq.wrapping_add(1));
            return vec![rtp_packet.to_vec()];
        };
        if seq == expected {
            let mut out = vec![rtp_packet.to_vec()];
            let mut cur = expected.wrapping_add(1);
            while let Some((_, pkt)) = self.pending.remove(&cur) {
                self.nack_sent_at.remove(&cur);
                out.push(pkt);
                cur = cur.wrapping_add(1);
            }
            self.next_seq = Some(cur);
            if self.pending.is_empty() {
                self.nack_sent_at.clear();
            }
            return out;
        }
        let diff = seq.wrapping_sub(expected);
        if diff < 256 {
            self.pending
                .entry(seq)
                .or_insert_with(|| (std::time::Instant::now(), rtp_packet.to_vec()));
            if self.pending.len() >= 128 {
                return self.flush_oldest();
            }
            return self.flush_expired();
        }
        if diff < 0x8000 {
            // 向前跨越至少 256 个包时，按序取出缓存并重新同步。
            let mut out = Vec::with_capacity(self.pending.len() + 1);
            while !self.pending.is_empty() {
                out.extend(self.flush_oldest());
            }
            self.nack_sent_at.clear();
            out.push(rtp_packet.to_vec());
            self.next_seq = Some(seq.wrapping_add(1));
            return out;
        }
        // 已越过 next_seq 的迟到或重复包不再进入 MPEG-TS 解复用。
        Vec::new()
    }

    /// 为 next_seq 到 pending 中最高序号之间的缺包生成 RFC 4585 RTCP Generic NACK。
    pub(super) fn pending_nacks(&mut self) -> Vec<[u8; 16]> {
        let Some(expected) = self.next_seq else {
            return Vec::new();
        };
        let Some((&max_seq, _)) = self
            .pending
            .iter()
            .max_by_key(|(&s, _)| s.wrapping_sub(expected))
        else {
            return Vec::new();
        };
        let gap = max_seq.wrapping_sub(expected);
        if gap == 0 || gap >= 128 {
            return Vec::new();
        }
        let now = std::time::Instant::now();
        let mut missing = Vec::new();
        let mut cur = expected;
        while cur != max_seq {
            if !self.pending.contains_key(&cur) {
                let should_send = self
                    .nack_sent_at
                    .get(&cur)
                    .is_none_or(|t| now.duration_since(*t) >= Duration::from_millis(5));
                if should_send {
                    missing.push(cur);
                }
            }
            cur = cur.wrapping_add(1);
        }
        if missing.is_empty() {
            return Vec::new();
        }
        let mut nacks = Vec::new();
        let mut idx = 0;
        while idx < missing.len() {
            let pid = missing[idx];
            self.nack_sent_at.insert(pid, now);
            let mut blp = 0u16;
            idx += 1;
            while idx < missing.len() {
                let delta = missing[idx].wrapping_sub(pid);
                if (1..=16).contains(&delta) {
                    blp |= 1u16 << (delta - 1);
                    self.nack_sent_at.insert(missing[idx], now);
                    idx += 1;
                } else {
                    break;
                }
            }
            nacks.push(build_rtcp_generic_nack(self.last_ssrc, pid, blp));
        }
        nacks
    }

    pub(super) fn flush_expired(&mut self) -> Vec<Vec<u8>> {
        if self.next_seq.is_none() {
            return Vec::new();
        };
        let mut out = Vec::new();
        while self
            .pending
            .values()
            .any(|(ts, _)| ts.elapsed() >= Duration::from_millis(10))
        {
            let chunk = self.flush_oldest();
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
        }
        out
    }

    fn flush_oldest(&mut self) -> Vec<Vec<u8>> {
        let Some(expected) = self.next_seq else {
            return Vec::new();
        };
        let Some((&best_seq, _)) = self
            .pending
            .iter()
            .min_by_key(|(&s, _)| s.wrapping_sub(expected))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut cur = best_seq;
        while let Some((_, pkt)) = self.pending.remove(&cur) {
            self.nack_sent_at.remove(&cur);
            out.push(pkt);
            cur = cur.wrapping_add(1);
        }
        self.next_seq = Some(cur);
        if self.pending.is_empty() {
            self.nack_sent_at.clear();
        }
        out
    }
}
