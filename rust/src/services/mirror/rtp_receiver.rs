//! RTP video stream receiver and H.264/HEVC NALU reassembly pipeline.
//!
//! Parses RFC 3550 RTP packets and RFC 6184 H.264 payload format:
//! - Single NAL unit packets.
//! - Fragmentation Unit (FU-A) packet reassembly into contiguous NALUs.
//! - Extraction of SPS, PPS, IDR keyframes for VA-API decoder pipeline.

use anyhow::{bail, Result};
use tracing::warn;

/// Common H.264 NALU types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NaluType {
    SliceNonIdr = 1,
    SliceIdr = 5,
    Sei = 6,
    Sps = 7,
    Pps = 8,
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
            28 => Self::FuA,
            _ => Self::Unknown,
        }
    }
}

/// Parsed standard RTP packet header (RFC 3550).
#[derive(Debug, Clone)]
pub struct RtpHeader {
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub marker: bool,
}

/// Reassembled complete NALU packet ready for hardware decoding.
#[derive(Debug, Clone)]
pub struct NaluPacket {
    pub nalu_type: NaluType,
    pub data: Vec<u8>,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
}

/// RTP packet parser and NALU reassembly engine.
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

    /// Parse an RFC 3550 RTP packet header.
    pub fn parse_rtp_header(packet: &[u8]) -> Result<(RtpHeader, &[u8])> {
        if packet.len() < 12 {
            bail!("RTP packet too short: {} < 12 bytes", packet.len());
        }

        let first = packet[0];
        let version = (first >> 6) & 0x03;
        if version != 2 {
            bail!("Unsupported RTP version: {}", version);
        }

        let marker = (packet[1] & 0x80) != 0;
        let payload_type = packet[1] & 0x7F;
        let sequence_number = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);

        let header = RtpHeader {
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            marker,
        };

        Ok((header, &packet[12..]))
    }

    /// Ingest an incoming RTP packet and yield a complete NALU when ready.
    pub fn ingest_packet(&mut self, packet: &[u8]) -> Result<Option<NaluPacket>> {
        let (header, payload) = Self::parse_rtp_header(packet)?;
        if payload.is_empty() {
            return Ok(None);
        }

        // Sequence number continuity check
        if let Some(expected) = self.expected_seq {
            if header.sequence_number != expected {
                warn!(
                    received = header.sequence_number,
                    expected, "RTP sequence discontinuity / packet loss detected"
                );
            }
        }
        self.expected_seq = Some(header.sequence_number.wrapping_add(1));

        let timestamp_us = ((header.timestamp as u64) * 1000) / 90; // Standard 90kHz video clock
        let nalu_type = NaluType::from(payload[0]);

        match nalu_type {
            NaluType::FuA => {
                // Fragmentation Unit A (RFC 6184 Section 5.8)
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
                    // Reconstruct original NAL header: (indicator & 0xE0) | (header & 0x1F)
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
                    // Middle fragment without start fragment (lost packet)
                    Ok(None)
                }
            }
            single_type => {
                // Single NAL unit packet
                let is_keyframe = single_type == NaluType::SliceIdr || single_type == NaluType::Sps;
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
