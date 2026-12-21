//! RTP media stream receiver, MPEG-2 TS demuxer (`TSPacketizer` / `ATSParser`),
//! and H.264/HEVC NALU reassembly pipeline.
//!
//! Supports both:
//! 1. Xiaomi MiPlay / WFD MPEG-2 Transport Stream over RTP (`PT = 33` or dynamic,
//!    188-byte TS packets carrying PAT/PMT and PES-encapsulated H.264/HEVC Annex-B
//!    video + ADTS AAC / LPCM audio, matching `libmirror-jni.so` `TSPacketizer` & `ATSParser`).
//! 2. RFC 6184 bare H.264 single-NALU and FU-A fragmented RTP payloads.

use aes::cipher::{Block, BlockCipherDecrypt, KeyInit};
use aes::Aes128;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// MPEG-2 TS packet size in bytes.
pub const MPEG_TS_PACKET_LEN: usize = 188;
/// MPEG-2 TS sync byte (`'G'`).
pub const MPEG_TS_SYNC_BYTE: u8 = 0x47;
/// Standard RTP payload type for MPEG-2 Transport Stream (RFC 2250).
pub const RTP_PT_MP2T: u8 = 33;

/// Video codec negotiated or detected in PMT / Annex-B stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// Audio codec negotiated or detected in PMT / PES stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Aac,
    Pcm,
}

/// Common H.264 NALU types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NaluType {
    SliceNonIdr = 1,
    SliceIdr = 5,
    Sei = 6,
    Sps = 7,
    Pps = 8,
    Aud = 9,
    FuA = 28,
    Unknown = 0,
}

impl From<u8> for NaluType {
    fn from(byte: u8) -> Self {
        match byte & 0x1F {
            1 => Self::SliceNonIdr,
            5 => Self::SliceIdr,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            28 => Self::FuA,
            _ => Self::Unknown,
        }
    }
}

/// Parsed standard RTP packet header (RFC 3550).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpHeader {
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub marker: bool,
}

/// Reassembled complete NALU packet ready for hardware/software decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaluPacket {
    pub nalu_type: NaluType,
    pub data: Vec<u8>,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
}

/// Demuxed elementary stream frame produced by [`MpegTsDemuxer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemuxedMediaFrame {
    Video {
        codec: VideoCodec,
        /// Complete Annex-B access unit (with `00 00 00 01` start codes).
        annex_b: Vec<u8>,
        /// Individual stripped NALUs extracted from the Annex-B access unit.
        nalus: Vec<NaluPacket>,
        pts_us: u64,
        is_keyframe: bool,
    },
    Audio {
        codec: AudioCodec,
        /// ADTS AAC frame(s) or raw PCM samples.
        data: Vec<u8>,
        pts_us: u64,
    },
}

/// RTP packet parser and RFC 6184 H.264 NALU reassembly engine.
pub struct RtpReceiver {
    fu_buffer: Vec<u8>,
    fu_in_progress: bool,
    expected_seq: Option<u16>,
}

impl Default for RtpReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl RtpReceiver {
    pub fn new() -> Self {
        Self {
            fu_buffer: Vec::with_capacity(64 * 1024),
            fu_in_progress: false,
            expected_seq: None,
        }
    }

    /// Parse an RFC 3550 RTP packet header (handling CSRC list, extension header, and padding).
    pub fn parse_rtp_header(packet: &[u8]) -> Result<(RtpHeader, &[u8])> {
        if packet.len() < 12 {
            bail!("RTP packet too short: {} < 12 bytes", packet.len());
        }

        let first = packet[0];
        let version = (first >> 6) & 0x03;
        if version != 2 {
            bail!("Unsupported RTP version: {}", version);
        }
        let has_padding = (first & 0x20) != 0;
        let has_extension = (first & 0x10) != 0;
        let csrc_count = (first & 0x0F) as usize;

        let marker = (packet[1] & 0x80) != 0;
        let payload_type = packet[1] & 0x7F;
        let sequence_number = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);

        let mut offset = 12 + csrc_count * 4;
        if packet.len() < offset {
            bail!("RTP packet truncated in CSRC list");
        }
        if has_extension {
            if packet.len() < offset + 4 {
                bail!("RTP packet truncated in extension header");
            }
            let ext_words = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
            offset += 4 + ext_words * 4;
            if packet.len() < offset {
                bail!("RTP packet truncated in extension payload");
            }
        }

        let mut end = packet.len();
        if has_padding && end > offset {
            let pad_len = packet[end - 1] as usize;
            if pad_len > 0 && pad_len <= end - offset {
                end -= pad_len;
            }
        }

        let header = RtpHeader {
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            marker,
        };

        Ok((header, &packet[offset..end]))
    }

    /// Ingest an incoming RFC 6184 H.264 RTP packet and yield a complete NALU when ready.
    pub fn ingest_packet(&mut self, packet: &[u8]) -> Result<Option<NaluPacket>> {
        let (header, payload) = Self::parse_rtp_header(packet)?;
        if payload.is_empty() {
            return Ok(None);
        }

        if let Some(expected) = self.expected_seq {
            if header.sequence_number != expected {
                warn!(
                    received = header.sequence_number,
                    expected, "RTP sequence discontinuity / packet loss detected"
                );
                self.fu_in_progress = false;
                self.fu_buffer.clear();
            }
        }
        self.expected_seq = Some(header.sequence_number.wrapping_add(1));

        let timestamp_us = ((header.timestamp as u64) * 1000) / 90; // Standard 90kHz video clock
        let nalu_type = NaluType::from(payload[0]);

        match nalu_type {
            NaluType::FuA => {
                if payload.len() < 2 {
                    bail!("FU-A packet too short");
                }
                let fu_indicator = payload[0];
                let fu_header = payload[1];
                let is_start = (fu_header & 0x80) != 0;
                let is_end = (fu_header & 0x40) != 0;
                let inner_nalu_type = NaluType::from(fu_header & 0x1F);

                if is_start {
                    self.fu_buffer.clear();
                    let original_nal_header = (fu_indicator & 0xE0) | (fu_header & 0x1F);
                    self.fu_buffer.push(original_nal_header);
                    self.fu_buffer.extend_from_slice(&payload[2..]);
                    self.fu_in_progress = true;
                    Ok(None)
                } else if self.fu_in_progress {
                    self.fu_buffer.extend_from_slice(&payload[2..]);
                    if is_end {
                        self.fu_in_progress = false;
                        let data = std::mem::take(&mut self.fu_buffer);
                        let is_keyframe = inner_nalu_type == NaluType::SliceIdr;
                        Ok(Some(NaluPacket {
                            nalu_type: inner_nalu_type,
                            data,
                            timestamp_us,
                            is_keyframe,
                        }))
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                }
            }
            single_type => {
                let is_keyframe =
                    single_type == NaluType::SliceIdr || single_type == NaluType::Sps;
                Ok(Some(NaluPacket {
                    nalu_type: single_type,
                    data: payload.to_vec(),
                    timestamp_us,
                    is_keyframe,
                }))
            }
        }
    }
}

/// Split an Annex-B byte buffer (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub fn split_annex_b_nalus(annex_b: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut current_start: Option<usize> = None;
    let mut i = 0;

    while i + 3 <= annex_b.len() {
        let sc_len = if i + 4 <= annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = current_start {
                if i > start {
                    nalus.push(&annex_b[start..i]);
                }
            }
            i += sc_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = current_start {
        if start < annex_b.len() {
            nalus.push(&annex_b[start..]);
        }
    }

    nalus
}

/// Detect whether a single NALU is a keyframe / parameter set for `codec`.
pub fn is_nalu_keyframe(codec: VideoCodec, nalu: &[u8]) -> bool {
    let Some(&first) = nalu.first() else {
        return false;
    };
    match codec {
        VideoCodec::H264 => {
            let t = first & 0x1F;
            t == 5 || t == 7 || t == 8
        }
        VideoCodec::Hevc => {
            let t = (first >> 1) & 0x3F;
            // BLA_W_LP (16) .. CRA_NUT (21) or VPS (32), SPS (33), PPS (34)
            (16..=21).contains(&t) || (32..=34).contains(&t)
        }
    }
}

#[derive(Default)]
struct PesAssembler {
    buf: Vec<u8>,
    expected_pes_len_u16: Option<u16>,
    corrupted: bool,
    started: bool,
}

impl PesAssembler {
    fn reset(&mut self) {
        self.buf.clear();
        self.expected_pes_len_u16 = None;
        self.corrupted = false;
        self.started = false;
    }

    fn mark_corrupted(&mut self) {
        self.corrupted = true;
        self.started = false;
        self.buf.clear();
        self.expected_pes_len_u16 = None;
    }

    fn is_len_matched(&self) -> bool {
        match self.expected_pes_len_u16 {
            Some(len_u16) => {
                self.buf.len() >= 6 && (self.buf.len() - 6) == usize::from(len_u16)
            }
            None => self.buf.len() >= 6,
        }
    }

    fn push(&mut self, bytes: &[u8], is_start: bool) -> Option<(Vec<u8>, bool)> {
        let mut flushed = None;
        if is_start {
            if self.started && !self.buf.is_empty() {
                let is_corrupt = self.corrupted || !self.is_len_matched();
                flushed = Some((std::mem::take(&mut self.buf), is_corrupt));
            } else {
                self.buf.clear();
            }
            self.expected_pes_len_u16 = None;
            self.corrupted = false;
            self.started = true;
        } else if !self.started || self.corrupted {
            return None;
        }
        self.buf.extend_from_slice(bytes);
        if self.expected_pes_len_u16.is_none() && self.buf.len() >= 6 {
            if self.buf[0] == 0x00 && self.buf[1] == 0x00 && self.buf[2] == 0x01 {
                let pes_len = u16::from_be_bytes([self.buf[4], self.buf[5]]);
                if pes_len > 0 {
                    self.expected_pes_len_u16 = Some(pes_len);
                }
            } else {
                self.mark_corrupted();
            }
        }
        if let Some(len_u16) = self.expected_pes_len_u16 {
            if self.buf.len() > 6 + usize::from(len_u16) {
                self.mark_corrupted();
            }
        }
        flushed
    }

    fn take_if_complete(&mut self) -> Option<(Vec<u8>, bool)> {
        if self.expected_pes_len_u16.is_some() && self.is_len_matched() {
            let is_corrupt = self.corrupted;
            let data = std::mem::take(&mut self.buf);
            self.expected_pes_len_u16 = None;
            self.corrupted = false;
            self.started = false;
            return Some((data, is_corrupt));
        }
        None
    }

    fn flush(&mut self) -> Option<(Vec<u8>, bool)> {
        if !self.started || self.buf.is_empty() {
            self.reset();
            None
        } else {
            let is_corrupt = self.corrupted || !self.is_len_matched();
            self.expected_pes_len_u16 = None;
            self.corrupted = false;
            self.started = false;
            Some((std::mem::take(&mut self.buf), is_corrupt))
        }
    }
}

/// MPEG-2 Transport Stream (TS) demuxer matching `ATSParser` in `libmirror-jni.so`.
///
/// Extracts H.264 (`stream_type = 0x1B`), HEVC (`0x24`), ADTS AAC (`0x0F`), and
/// LPCM (`0x83`/`0x80`/`0x06`) elementary streams from 188-byte TS packets.
pub struct MpegTsDemuxer {
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    video_codec: VideoCodec,
    audio_pid: Option<u16>,
    audio_codec: AudioCodec,
    video_pes: PesAssembler,
    audio_pes: PesAssembler,
    ts_remainder: Vec<u8>,
    expected_rtp_seq: Option<u16>,
    video_cc: Option<u8>,
    packet_loss_count: u64,
    awaiting_keyframe: bool,
    has_emitted_keyframe: bool,
    consecutive_dropped_keyframes: u32,
    cached_vps: Option<Vec<u8>>,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
    /// 当 M4 协商启用 `wfd_type_encryp` 时按每个 PES 包重置 IV 执行 AES-128-CBC 解密的参数。
    pes_aes_cbc: Option<([u8; 16], [u8; 16])>,
}

impl Default for MpegTsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MpegTsDemuxer {
    pub fn new() -> Self {
        Self {
            pmt_pid: None,
            video_pid: None,
            video_codec: VideoCodec::H264,
            audio_pid: None,
            audio_codec: AudioCodec::Aac,
            video_pes: PesAssembler::default(),
            audio_pes: PesAssembler::default(),
            ts_remainder: Vec::with_capacity(MPEG_TS_PACKET_LEN * 2),
            expected_rtp_seq: None,
            video_cc: None,
            packet_loss_count: 0,
            awaiting_keyframe: false,
            has_emitted_keyframe: false,
            consecutive_dropped_keyframes: 0,
            cached_vps: None,
            cached_sps: None,
            cached_pps: None,
            pes_aes_cbc: None,
        }
    }

    pub fn video_codec(&self) -> VideoCodec {
        self.video_codec
    }

    pub fn set_default_video_codec(&mut self, codec: VideoCodec) {
        self.video_codec = codec;
    }

    /// 设置 PMT 尚未到达时的默认音频编解码器（对应 RTSP M4 协商结果）。
    pub fn set_default_audio_codec(&mut self, codec: AudioCodec) {
        self.audio_codec = codec;
    }

    /// 配置或清除 PES 载荷的逐包 AES-128-CBC 解密密钥与初始向量。
    pub fn set_pes_aes_cbc(&mut self, params: Option<([u8; 16], [u8; 16])>) {
        self.pes_aes_cbc = params;
    }

    pub fn packet_loss_count(&self) -> u64 {
        self.packet_loss_count
    }

    pub fn awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    pub fn cached_sps(&self) -> Option<&[u8]> {
        self.cached_sps.as_deref()
    }

    pub fn cached_pps(&self) -> Option<&[u8]> {
        self.cached_pps.as_deref()
    }

    /// Ingest an RTP packet carrying MPEG-2 TS packets (typically 1..7 × 188B TS packets per RTP packet).
    pub fn ingest_rtp_packet(&mut self, rtp_packet: &[u8]) -> Result<Vec<DemuxedMediaFrame>> {
        let (header, payload) = RtpReceiver::parse_rtp_header(rtp_packet)?;
        if let Some(expected) = self.expected_rtp_seq {
            if header.sequence_number != expected {
                self.packet_loss_count = self.packet_loss_count.saturating_add(1);
                self.video_pes.mark_corrupted();
                self.audio_pes.mark_corrupted();
                self.awaiting_keyframe = true;
                self.ts_remainder.clear();
            }
        }
        self.expected_rtp_seq = Some(header.sequence_number.wrapping_add(1));

        let mut frames = self.ingest_ts_bytes(payload)?;
        if header.marker && self.video_pes.started {
            let has_video_ts = self.video_pid.is_some_and(|vpid| {
                payload.chunks_exact(MPEG_TS_PACKET_LEN).any(|pkt| {
                    pkt[0] == MPEG_TS_SYNC_BYTE
                        && (((u16::from(pkt[1] & 0x1F) << 8) | u16::from(pkt[2])) == vpid)
                })
            });
            if has_video_ts {
                if let Some((pes, is_corrupt)) = self.video_pes.flush() {
                    self.handle_completed_video_pes(&pes, is_corrupt, &mut frames);
                }
            }
        }
        Ok(frames)
    }
    /// 输入原始 MPEG-2 TS 字节流（任意整数倍或跨包分片的 188 字节块）。
    pub fn ingest_ts_bytes(&mut self, bytes: &[u8]) -> Result<Vec<DemuxedMediaFrame>> {
        let mut frames = Vec::new();
        if bytes.is_empty() {
            return Ok(frames);
        }

        // 快速路径：无跨包残留且首字节已对齐 TS 同步字 0x47 时，直接在切片上原地消费完整 188B 分组，避免拷贝与逐包 drain。
        if self.ts_remainder.is_empty() && bytes[0] == MPEG_TS_SYNC_BYTE {
            let mut offset = 0usize;
            while offset + MPEG_TS_PACKET_LEN <= bytes.len()
                && bytes[offset] == MPEG_TS_SYNC_BYTE
            {
                let pkt: &[u8; MPEG_TS_PACKET_LEN] = bytes[offset..offset + MPEG_TS_PACKET_LEN]
                    .try_into()
                    .expect("188-byte TS slice");
                self.process_ts_packet(pkt, &mut frames);
                offset += MPEG_TS_PACKET_LEN;
            }
            if offset < bytes.len() {
                self.ts_remainder.extend_from_slice(&bytes[offset..]);
            }
            if self.ts_remainder.len() < MPEG_TS_PACKET_LEN {
                return Ok(frames);
            }
        } else {
            self.ts_remainder.extend_from_slice(bytes);
        }

        let mut cursor = 0usize;
        loop {
            let rem = &self.ts_remainder[cursor..];
            let Some(rel_sync) = rem.iter().position(|&b| b == MPEG_TS_SYNC_BYTE) else {
                self.ts_remainder.clear();
                break;
            };
            cursor += rel_sync;
            if self.ts_remainder.len() - cursor < MPEG_TS_PACKET_LEN {
                if cursor > 0 {
                    self.ts_remainder.copy_within(cursor.., 0);
                    self.ts_remainder.truncate(self.ts_remainder.len() - cursor);
                }
                break;
            }

            let mut pkt = [0u8; MPEG_TS_PACKET_LEN];
            pkt.copy_from_slice(&self.ts_remainder[cursor..cursor + MPEG_TS_PACKET_LEN]);
            cursor += MPEG_TS_PACKET_LEN;

            self.process_ts_packet(&pkt, &mut frames);
            if cursor == self.ts_remainder.len() {
                self.ts_remainder.clear();
                break;
            }
        }

        Ok(frames)
    }

    /// Flush any buffered PES packets into `DemuxedMediaFrame`s.
    pub fn flush(&mut self) -> Vec<DemuxedMediaFrame> {
        let mut out = Vec::new();
        if let Some((pes, is_corrupt)) = self.video_pes.flush() {
            self.handle_completed_video_pes(&pes, is_corrupt, &mut out);
        }
        if let Some((pes, is_corrupt)) = self.audio_pes.flush() {
            if !is_corrupt {
                if let Some(frame) = Self::decode_pes_to_frame(
                    &pes,
                    false,
                    self.video_codec,
                    self.audio_codec,
                    self.pes_aes_cbc,
                ) {
                    out.push(frame);
                }
            }
        }
        out
    }

    fn handle_completed_video_pes(
        &mut self,
        pes: &[u8],
        is_corrupt: bool,
        out: &mut Vec<DemuxedMediaFrame>,
    ) {
        if is_corrupt {
            self.packet_loss_count = self.packet_loss_count.saturating_add(1);
            self.awaiting_keyframe = true;
            if self.has_emitted_keyframe {
                self.consecutive_dropped_keyframes =
                    self.consecutive_dropped_keyframes.saturating_add(1);
            }
            return;
        }
        let Some(mut frame) = Self::decode_pes_to_frame(
            pes,
            true,
            self.video_codec,
            self.audio_codec,
            self.pes_aes_cbc,
        ) else {
            return;
        };
        if let DemuxedMediaFrame::Video {
            codec,
            annex_b,
            nalus,
            is_keyframe,
            ..
        } = &mut frame
        {
            let mut has_sps = false;
            let mut has_pps = false;
            let mut has_vcl_slice = false;
            for n in nalus.iter() {
                match *codec {
                    VideoCodec::H264 => {
                        if n.nalu_type == NaluType::Sps {
                            self.cached_sps = Some(n.data.clone());
                            has_sps = true;
                        } else if n.nalu_type == NaluType::Pps {
                            self.cached_pps = Some(n.data.clone());
                            has_pps = true;
                        } else if let Some(&first) = n.data.first() {
                            let t = first & 0x1F;
                            if (1..=5).contains(&t) {
                                has_vcl_slice = true;
                            }
                        }
                    }
                    VideoCodec::Hevc => {
                        if let Some(&first) = n.data.first() {
                            let t = (first >> 1) & 0x3F;
                            if t == 32 {
                                self.cached_vps = Some(n.data.clone());
                            } else if t == 33 {
                                self.cached_sps = Some(n.data.clone());
                                has_sps = true;
                            } else if t == 34 {
                                self.cached_pps = Some(n.data.clone());
                                has_pps = true;
                            } else if t <= 21 {
                                has_vcl_slice = true;
                            }
                        }
                    }
                }
            }
            if !has_vcl_slice {
                // Standalone CSD (VPS/SPS/PPS/SEI/AUD) without a VCL slice: parameters are now cached
                // and will be prepended onto the next keyframe slice (including mid-stream portrait/landscape resize).
                self.awaiting_keyframe = true;
                return;
            } else if *is_keyframe {
                // Prepend cached VPS/SPS/PPS to keyframes when not already present in the Access Unit
                // so hardware/software decoders never fail with "non-existing PPS referenced".
                if !has_sps || !has_pps {
                    let mut prefix = Vec::new();
                    if *codec == VideoCodec::Hevc {
                        if let Some(vps) = &self.cached_vps {
                            prefix.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                            prefix.extend_from_slice(vps);
                        }
                    }
                    if !has_sps {
                        if let Some(sps) = &self.cached_sps {
                            prefix.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                            prefix.extend_from_slice(sps);
                        }
                    }
                    if !has_pps {
                        if let Some(pps) = &self.cached_pps {
                            prefix.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                            prefix.extend_from_slice(pps);
                        }
                    }
                    if !prefix.is_empty() {
                        prefix.extend_from_slice(annex_b);
                        *annex_b = prefix;
                    }
                }
                self.awaiting_keyframe = false;
                self.has_emitted_keyframe = true;
                self.consecutive_dropped_keyframes = 0;
            } else if self.awaiting_keyframe || !self.has_emitted_keyframe {
                self.awaiting_keyframe = true;
                return;
            }
        }
        out.push(frame);
    }

    fn process_ts_packet(&mut self, pkt: &[u8; MPEG_TS_PACKET_LEN], out: &mut Vec<DemuxedMediaFrame>) {
        if pkt[0] != MPEG_TS_SYNC_BYTE {
            return;
        }
        let tei = (pkt[1] & 0x80) != 0;
        if tei {
            self.packet_loss_count = self.packet_loss_count.saturating_add(1);
            self.video_pes.mark_corrupted();
            self.audio_pes.mark_corrupted();
            self.awaiting_keyframe = true;
            return;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (u16::from(pkt[1] & 0x1F) << 8) | u16::from(pkt[2]);
        let afc = (pkt[3] >> 4) & 0x03;

        // Null packet
        if pid == 0x1FFF || (afc & 0x01) == 0 {
            return;
        }

        let mut offset = 4usize;
        let mut discontinuity_indicator = false;
        if (afc & 0x02) != 0 {
            if offset >= MPEG_TS_PACKET_LEN {
                return;
            }
            let af_len = pkt[offset] as usize;
            if af_len > 0 && offset + 1 < MPEG_TS_PACKET_LEN {
                discontinuity_indicator = (pkt[offset + 1] & 0x80) != 0;
            }
            offset = offset.saturating_add(1 + af_len);
        }
        if offset >= MPEG_TS_PACKET_LEN {
            return;
        }
        let payload = &pkt[offset..];

        // PAT (PID 0)
        if pid == 0x0000 {
            self.parse_pat(payload, pusi);
            return;
        }

        // PMT
        if Some(pid) == self.pmt_pid {
            self.parse_pmt(payload, pusi);
            return;
        }

        // Heuristic PID discovery if stream started before PAT/PMT arrived
        if self.video_pid.is_none() && self.audio_pid.is_none() && pusi && payload.len() >= 4 {
            if payload[0] == 0x00 && payload[1] == 0x00 && payload[2] == 0x01 {
                let stream_id = payload[3];
                if (0xE0..=0xEF).contains(&stream_id) {
                    self.video_pid = Some(pid);
                } else if (0xC0..=0xDF).contains(&stream_id) || stream_id == 0xBD {
                    self.audio_pid = Some(pid);
                }
            }
        }

        if Some(pid) == self.video_pid {
            let cc = pkt[3] & 0x0F;
            if !discontinuity_indicator {
                if let Some(expected_cc) = self.video_cc {
                    if cc != expected_cc {
                        if (expected_cc.wrapping_sub(1) & 0x0F) == cc {
                            // Duplicate TS packet per ISO/IEC 13818-1; ignore duplicate payload.
                            return;
                        }
                        self.video_pes.mark_corrupted();
                        self.awaiting_keyframe = true;
                        self.packet_loss_count = self.packet_loss_count.saturating_add(1);
                    }
                }
            }
            self.video_cc = Some((cc + 1) & 0x0F);

            if let Some((prev_pes, is_corrupt)) = self.video_pes.push(payload, pusi) {
                self.handle_completed_video_pes(&prev_pes, is_corrupt, out);
            }
            if let Some((done_pes, is_corrupt)) = self.video_pes.take_if_complete() {
                self.handle_completed_video_pes(&done_pes, is_corrupt, out);
            }
        } else if Some(pid) == self.audio_pid {
            if let Some((prev_pes, is_corrupt)) = self.audio_pes.push(payload, pusi) {
                if !is_corrupt {
                    if let Some(frame) = Self::decode_pes_to_frame(
                        &prev_pes,
                        false,
                        self.video_codec,
                        self.audio_codec,
                        self.pes_aes_cbc,
                    ) {
                        out.push(frame);
                    }
                }
            }
            if let Some((done_pes, is_corrupt)) = self.audio_pes.take_if_complete() {
                if !is_corrupt {
                    if let Some(frame) = Self::decode_pes_to_frame(
                        &done_pes,
                        false,
                        self.video_codec,
                        self.audio_codec,
                        self.pes_aes_cbc,
                    ) {
                        out.push(frame);
                    }
                }
            }
        }
    }

    fn parse_pat(&mut self, mut payload: &[u8], pusi: bool) {
        if pusi {
            if payload.is_empty() {
                return;
            }
            let pointer = payload[0] as usize;
            if 1 + pointer > payload.len() {
                return;
            }
            payload = &payload[1 + pointer..];
        }
        if payload.len() < 8 || payload[0] != 0x00 {
            return;
        }
        let section_len = (usize::from(payload[1] & 0x0F) << 8) | usize::from(payload[2]);
        let end = (3 + section_len).min(payload.len());
        if end < 12 {
            return;
        }
        let entries = &payload[8..end - 4]; // exclude 4-byte CRC32
        for chunk in entries.chunks_exact(4) {
            let program_num = u16::from_be_bytes([chunk[0], chunk[1]]);
            let pid = (u16::from(chunk[2] & 0x1F) << 8) | u16::from(chunk[3]);
            if program_num != 0 {
                self.pmt_pid = Some(pid);
                break;
            }
        }
    }

    fn parse_pmt(&mut self, mut payload: &[u8], pusi: bool) {
        if pusi {
            if payload.is_empty() {
                return;
            }
            let pointer = payload[0] as usize;
            if 1 + pointer > payload.len() {
                return;
            }
            payload = &payload[1 + pointer..];
        }
        if payload.len() < 12 || payload[0] != 0x02 {
            return;
        }
        let section_len = (usize::from(payload[1] & 0x0F) << 8) | usize::from(payload[2]);
        let end = (3 + section_len).min(payload.len());
        if end < 16 {
            return;
        }
        let prog_info_len = (usize::from(payload[10] & 0x0F) << 8) | usize::from(payload[11]);
        let mut pos = 12 + prog_info_len;
        let streams_end = end.saturating_sub(4); // exclude 4-byte CRC32

        while pos + 5 <= streams_end {
            let stream_type = payload[pos];
            let es_pid = (u16::from(payload[pos + 1] & 0x1F) << 8) | u16::from(payload[pos + 2]);
            let es_info_len =
                (usize::from(payload[pos + 3] & 0x0F) << 8) | usize::from(payload[pos + 4]);
            pos += 5 + es_info_len;

            match stream_type {
                0x1B => {
                    self.video_pid = Some(es_pid);
                    self.video_codec = VideoCodec::H264;
                }
                0x24 => {
                    self.video_pid = Some(es_pid);
                    self.video_codec = VideoCodec::Hevc;
                }
                0x0F | 0x11 => {
                    self.audio_pid = Some(es_pid);
                    self.audio_codec = AudioCodec::Aac;
                }
                0x83 | 0x80 | 0x06 => {
                    self.audio_pid = Some(es_pid);
                    self.audio_codec = AudioCodec::Pcm;
                }
                _ => {}
            }
        }
    }

    fn decode_pes_to_frame(
        pes: &[u8],
        is_video: bool,
        video_codec: VideoCodec,
        audio_codec: AudioCodec,
        pes_aes_cbc: Option<([u8; 16], [u8; 16])>,
    ) -> Option<DemuxedMediaFrame> {
        if pes.len() < 9 || pes[0] != 0x00 || pes[1] != 0x00 || pes[2] != 0x01 {
            return None;
        }
        let pts_dts_flags = (pes[7] >> 6) & 0x03;
        let header_data_len = pes[8] as usize;
        let payload_offset = 9 + header_data_len;
        if pes.len() <= payload_offset {
            return None;
        }

        let pts_us = if (pts_dts_flags & 0x02) != 0 && pes.len() >= 14 {
            let b0 = u64::from((pes[9] >> 1) & 0x07);
            let b1 = u64::from(pes[10]);
            let b2 = u64::from((pes[11] >> 1) & 0x7F);
            let b3 = u64::from(pes[12]);
            let b4 = u64::from((pes[13] >> 1) & 0x7F);
            let pts_90k = (b0 << 30) | (b1 << 22) | (b2 << 15) | (b3 << 7) | b4;
            (pts_90k * 1000) / 90
        } else {
            0
        };

        let raw_es = &pes[payload_offset..];
        if raw_es.is_empty() {
            return None;
        }
        let decrypted_storage =
            pes_aes_cbc.map(|(key, iv)| decrypt_pes_es_aes128_cbc(raw_es, &key, &iv));
        let es_data: &[u8] = decrypted_storage.as_deref().unwrap_or(raw_es);

        if is_video {
            let raw_nalus = split_annex_b_nalus(es_data);
            let mut nalu_packets = Vec::with_capacity(raw_nalus.len());
            let mut any_keyframe = false;
            let mut has_idr_slice = false;
            let mut has_non_idr_slice = false;
            for nalu in raw_nalus {
                if nalu.is_empty() {
                    continue;
                }
                let kf = is_nalu_keyframe(video_codec, nalu);
                if kf {
                    any_keyframe = true;
                }
                match video_codec {
                    VideoCodec::H264 => {
                        let t = nalu[0] & 0x1F;
                        if t == 5 {
                            has_idr_slice = true;
                        } else if (1..=4).contains(&t) {
                            has_non_idr_slice = true;
                        }
                    }
                    VideoCodec::Hevc => {
                        let t = (nalu[0] >> 1) & 0x3F;
                        if (16..=21).contains(&t) {
                            has_idr_slice = true;
                        } else if t < 16 {
                            has_non_idr_slice = true;
                        }
                    }
                }
                nalu_packets.push(NaluPacket {
                    nalu_type: NaluType::from(nalu[0]),
                    data: nalu.to_vec(),
                    timestamp_us: pts_us,
                    is_keyframe: kf,
                });
            }
            if nalu_packets.is_empty() {
                return None;
            }
            if !has_idr_slice && (has_non_idr_slice || any_keyframe) {
                // Parameter-set-only (SPS/PPS) or P/B-slice PES packets are only keyframes if an IDR slice is present.
                any_keyframe = false;
            }
            Some(DemuxedMediaFrame::Video {
                codec: video_codec,
                annex_b: es_data.to_vec(),
                nalus: nalu_packets,
                pts_us,
                is_keyframe: any_keyframe,
            })
        } else {
            Some(DemuxedMediaFrame::Audio {
                codec: audio_codec,
                data: es_data.to_vec(),
                pts_us,
            })
        }
    }
}

/// 按 `libmirror-jni.so` `ATSParser::Stream::onPayloadData` 规则对 PES 基本流执行逐包 AES-128-CBC 解密：
/// 每个 PES 包起始重置 IV 为 `iv`，仅解密前 `len & !0xF` 字节，末尾不足 16 字节的余数保持明文不变。
fn decrypt_pes_es_aes128_cbc(es_data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let mut out = es_data.to_vec();
    let aligned_len = out.len() & !0x0F;
    if aligned_len == 0 {
        return out;
    }
    let Ok(cipher) = Aes128::new_from_slice(key) else {
        return out;
    };
    let mut prev_block = *iv;
    for chunk in out[..aligned_len].chunks_exact_mut(16) {
        let mut cur_ct = [0u8; 16];
        cur_ct.copy_from_slice(chunk);
        let mut block = Block::<Aes128>::from(cur_ct);
        cipher.decrypt_block(&mut block);
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = block[i] ^ prev_block[i];
        }
        prev_block = cur_ct;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> [u8; MPEG_TS_PACKET_LEN] {
        let mut pkt = [0xFFu8; MPEG_TS_PACKET_LEN];
        pkt[0] = MPEG_TS_SYNC_BYTE;
        pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        if payload.len() >= 184 {
            pkt[3] = 0x10 | (cc & 0x0F); // payload only
            pkt[4..].copy_from_slice(&payload[..184]);
        } else {
            pkt[3] = 0x30 | (cc & 0x0F); // adaptation field + payload
            let stuff_total = 184 - payload.len();
            let af_len = stuff_total - 1;
            pkt[4] = af_len as u8;
            if af_len > 0 {
                pkt[5] = 0x00;
                for b in &mut pkt[6..5 + af_len] {
                    *b = 0xFF;
                }
            }
            pkt[188 - payload.len()..].copy_from_slice(payload);
        }
        pkt
    }

    fn build_pes_with_pts(stream_id: u8, pts_90k: u64, es_payload: &[u8]) -> Vec<u8> {
        let pes_payload_len = 3 + 5 + es_payload.len();
        let mut pes = Vec::with_capacity(6 + pes_payload_len);
        pes.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
        let pes_len_field = if pes_payload_len >= 0x10000 {
            0u16
        } else {
            pes_payload_len as u16
        };
        pes.extend_from_slice(&pes_len_field.to_be_bytes());
        pes.push(0x80);
        pes.push(0x80); // PTS present
        pes.push(5); // header_data_length = 5
        pes.push(0x21 | (((pts_90k >> 30) as u8 & 0x07) << 1));
        pes.push(((pts_90k >> 22) & 0xFF) as u8);
        pes.push(0x01 | (((pts_90k >> 15) as u8 & 0x7F) << 1));
        pes.push(((pts_90k >> 7) & 0xFF) as u8);
        pes.push(0x01 | (((pts_90k) as u8 & 0x7F) << 1));
        pes.extend_from_slice(es_payload);
        pes
    }

    #[test]
    fn mpeg_ts_demuxer_parses_pat_pmt_and_reassembles_h264_and_aac_pes() {
        let mut demux = MpegTsDemuxer::new();

        // 1. PAT: program 1 -> PMT PID 0x0100
        let pat_section = [
            0x00, // pointer_field
            0x00, 0xB0, 0x0D, // table_id=0, section_length=13
            0x00, 0x01, 0xC1, 0x00, 0x00, // tsid=1, version=0
            0x00, 0x01, 0xE1, 0x00, // program 1 -> PID 0x0100
            0x00, 0x00, 0x00, 0x00, // CRC32
        ];
        let pat_pkt = build_ts_packet(0x0000, true, 0, &pat_section);

        // 2. PMT: video PID 0x0101 (0x1B = H.264), audio PID 0x0102 (0x0F = AAC)
        let pmt_section = [
            0x00, // pointer_field
            0x02, 0xB0, 0x17, // table_id=2, section_length=23
            0x00, 0x01, 0xC1, 0x00, 0x00,
            0xE1, 0x01, // PCR_PID 0x0101
            0xF0, 0x00, // program_info_length = 0
            0x1B, 0xE1, 0x01, 0xF0, 0x00, // H.264 -> PID 0x0101
            0x0F, 0xE1, 0x02, 0xF0, 0x00, // AAC   -> PID 0x0102
            0x00, 0x00, 0x00, 0x00, // CRC32
        ];
        let pmt_pkt = build_ts_packet(0x0100, true, 0, &pmt_section);

        // 3. Video PES: SPS (0x67) + PPS (0x68) + IDR (0x65) at PTS = 90000 (1_000_000 us)
        let annex_b = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1F,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80,
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ];
        let video_pes = build_pes_with_pts(0xE0, 90_000, &annex_b);
        let video_pkt = build_ts_packet(0x0101, true, 0, &video_pes);

        // 4. Audio PES: ADTS AAC frame at PTS = 90000
        let adts_aac = [0xFF, 0xF9, 0x4C, 0x80, 0x01, 0x3F, 0xFC, 0xAA, 0xBB];
        let audio_pes = build_pes_with_pts(0xC0, 90_000, &adts_aac);
        let audio_pkt = build_ts_packet(0x0102, true, 0, &audio_pes);

        // Pack all 4 TS packets into a single RTP packet (PT = 33)
        let mut rtp = vec![0x80, RTP_PT_MP2T, 0x00, 0x01, 0, 1, 0x5F, 0x90, 0x12, 0x34, 0x56, 0x78];
        rtp.extend_from_slice(&pat_pkt);
        rtp.extend_from_slice(&pmt_pkt);
        rtp.extend_from_slice(&video_pkt);
        rtp.extend_from_slice(&audio_pkt);

        let frames = demux.ingest_rtp_packet(&rtp).unwrap();
        assert_eq!(frames.len(), 2);

        match &frames[0] {
            DemuxedMediaFrame::Video {
                codec,
                nalus,
                pts_us,
                is_keyframe,
                ..
            } => {
                assert_eq!(*codec, VideoCodec::H264);
                assert_eq!(nalus.len(), 3);
                assert_eq!(nalus[0].nalu_type, NaluType::Sps);
                assert_eq!(nalus[1].nalu_type, NaluType::Pps);
                assert_eq!(nalus[2].nalu_type, NaluType::SliceIdr);
                assert_eq!(*pts_us, 1_000_000);
                assert!(*is_keyframe);
            }
            other => panic!("expected video frame, got {other:?}"),
        }

        match &frames[1] {
            DemuxedMediaFrame::Audio {
                codec,
                data,
                pts_us,
            } => {
                assert_eq!(*codec, AudioCodec::Aac);
                assert_eq!(data.as_slice(), &adts_aac);
                assert_eq!(*pts_us, 1_000_000);
            }
            other => panic!("expected audio frame, got {other:?}"),
        }
    }

    #[test]
    fn mpeg_ts_demuxer_gates_p_frames_after_inter_frame_loss_and_prepends_cached_sps_pps() {
        let mut demux = MpegTsDemuxer::new();

        // 1. Initial keyframe with SPS + PPS + IDR (cc = 0, rtp seq = 10)
        let kf_annex_b = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1F,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80,
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ];
        let kf_pes = build_pes_with_pts(0xE0, 90_000, &kf_annex_b);
        let kf_ts = build_ts_packet(0x0101, true, 0, &kf_pes);
        let mut rtp1 = vec![0x80, RTP_PT_MP2T, 0x00, 10, 0, 1, 0x5F, 0x90, 0xDE, 0xAD, 0xBE, 0xEF];
        rtp1.extend_from_slice(&kf_ts);
        let out1 = demux.ingest_rtp_packet(&rtp1).unwrap();
        assert_eq!(out1.len(), 1);
        assert!(!demux.awaiting_keyframe());

        // 2. Simulate P-frame #1 (rtp seq = 11, cc = 1) lost completely in transit.
        //    P-frame #2 arrives (rtp seq = 12, cc = 2). Because P-frame #1 was lost,
        //    P-frame #2's reference frame is missing and MUST be dropped to prevent artifacts.
        let p2_annex_b = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, 0x33];
        let p2_pes = build_pes_with_pts(0xE0, 93_000, &p2_annex_b);
        let p2_ts = build_ts_packet(0x0101, true, 2, &p2_pes);
        let mut rtp2 = vec![0x80, RTP_PT_MP2T, 0x00, 12, 0, 1, 0x6B, 0x48, 0xDE, 0xAD, 0xBE, 0xEF];
        rtp2.extend_from_slice(&p2_ts);
        let out2 = demux.ingest_rtp_packet(&rtp2).unwrap();
        assert!(out2.is_empty(), "P-frame after lost reference frame must be dropped");
        assert!(demux.awaiting_keyframe());

        // 3. Recovery IDR keyframe arrives WITHOUT inline SPS/PPS (rtp seq = 13, cc = 3).
        //    Demuxer must prepend cached SPS+PPS and clear awaiting_keyframe.
        let idr_only = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x99];
        let idr_pes = build_pes_with_pts(0xE0, 96_000, &idr_only);
        let idr_ts = build_ts_packet(0x0101, true, 3, &idr_pes);
        let mut rtp3 = vec![0x80, RTP_PT_MP2T, 0x00, 13, 0, 1, 0x77, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];
        rtp3.extend_from_slice(&idr_ts);
        let out3 = demux.ingest_rtp_packet(&rtp3).unwrap();
        assert_eq!(out3.len(), 1);
        assert!(!demux.awaiting_keyframe());
        match &out3[0] {
            DemuxedMediaFrame::Video { annex_b, is_keyframe, .. } => {
                assert!(*is_keyframe);
                assert!(annex_b.starts_with(&[
                    0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1F,
                    0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80,
                ]));
            }
            other => panic!("expected recovered keyframe, got {other:?}"),
        }
    }

    #[test]
    fn mpeg_ts_demuxer_reassembles_large_idr_pes_with_u16_wrapped_pes_length() {
        let mut demux = MpegTsDemuxer::new();

        // Build a 70,000-byte IDR Annex-B frame (> 65,535 bytes so TSPacketizer sets
        // PES_packet_length = 0 and RTPSender marks the final RTP packet with Marker = 1).
        let mut large_annex_b = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1F,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80,
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21,
        ];
        large_annex_b.resize(70_000, 0xAB);

        let pes = build_pes_with_pts(0xE0, 90_000, &large_annex_b);
        assert!(pes.len() > 65_536);

        let mut ts_packets = Vec::new();
        let mut cc = 0u8;
        for (idx, chunk) in pes.chunks(184).enumerate() {
            let pkt = build_ts_packet(0x0101, idx == 0, cc, chunk);
            ts_packets.push(pkt);
            cc = (cc + 1) & 0x0F;
        }

        let mut frames = Vec::new();
        let total_chunks = ts_packets.chunks(7).len();
        for (seq, ts_group) in ts_packets.chunks(7).enumerate() {
            let is_last = seq + 1 == total_chunks;
            let marker_pt = if is_last { 0x80 | RTP_PT_MP2T } else { RTP_PT_MP2T };
            let seq_u16 = (seq as u16).to_be_bytes();
            let mut rtp = vec![0x80, marker_pt, seq_u16[0], seq_u16[1], 0, 1, 0x5F, 0x90, 0xDE, 0xAD, 0xBE, 0xEF];
            for pkt in ts_group {
                rtp.extend_from_slice(pkt);
            }
            frames.extend(demux.ingest_rtp_packet(&rtp).unwrap());
        }
        assert_eq!(frames.len(), 1);
        assert!(!demux.awaiting_keyframe());
        match &frames[0] {
            DemuxedMediaFrame::Video {
                annex_b,
                is_keyframe,
                ..
            } => {
                assert!(*is_keyframe);
                assert_eq!(annex_b.len(), 70_000);
            }
            other => panic!("expected 70KB keyframe, got {other:?}"),
        }
    }
}
