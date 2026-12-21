//! Xiaomi NetBus `TransPackMesh` framing.
//!
//! `MiplayTransportSession` carries a byte stream over Xiaomi's KCP fork.  The
//! stream is not the MiConnect protobuf directly: `TransPackMesh::EncodeData`
//! prepends a compact four-byte transport header before handing the buffer to
//! the Miplay governor.
//!
//! The current native encoder builds the first 16-bit word as `0x0401` and
//! inserts the five-bit `TransDataType` at bits 3..7.  On little-endian Android
//! this becomes:
//!
//! ```text
//! byte 0: bits 0..2 = protocol marker/version 1
//!         bits 3..7 = TransDataType (0..31)
//! byte 1: low nibble = header length (4 for the unextended form)
//! bytes 2..3: total frame length, unsigned 16-bit big-endian
//! bytes 4..: payload
//! ```
//!
//! Native `DecodeData` supports buffering partial/multiple frames.  KCP is used
//! in message mode in this project, so this module deliberately accepts exactly
//! one complete TransPack frame at a time and rejects trailing bytes.

use anyhow::{bail, Context};

pub const TRANS_PACKET_BASE_HEADER_LEN: usize = 4;
pub const TRANS_PACKET_PROTOCOL_MARKER: u8 = 1;
pub const TRANS_PACKET_MAX_DATA_TYPE: u8 = 0x1f;
pub const TRANS_PACKET_MAX_FRAME_LEN: usize = u16::MAX as usize;
pub const TRANS_PACKET_MAX_PAYLOAD_LEN: usize =
    TRANS_PACKET_MAX_FRAME_LEN - TRANS_PACKET_BASE_HEADER_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedTransPacket<'a> {
    pub data_type: u8,
    /// Optional bytes between the fixed four-byte header and the payload.
    /// The current Xiaomi encoder emits no extension, but the low nibble of
    /// byte 1 explicitly allows a header length greater than four.
    pub header_extension: &'a [u8],
    pub payload: &'a [u8],
}

/// Encodes the exact unextended frame produced by Xiaomi's current
/// `TransPackMesh::EncodeData` implementation.
pub fn encode_trans_packet(data_type: u8, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data_type > TRANS_PACKET_MAX_DATA_TYPE {
        bail!("Xiaomi TransPack data type {data_type} exceeds the five-bit wire field");
    }
    if payload.is_empty() {
        // Native OnDecodeData requires at least five total bytes.  Refusing an
        // empty frame also avoids creating a packet that the peer will drop.
        bail!("refusing to encode an empty Xiaomi TransPack payload");
    }
    if payload.len() > TRANS_PACKET_MAX_PAYLOAD_LEN {
        bail!(
            "Xiaomi TransPack payload is too large: {} > {}",
            payload.len(),
            TRANS_PACKET_MAX_PAYLOAD_LEN
        );
    }

    let total_len = payload
        .len()
        .checked_add(TRANS_PACKET_BASE_HEADER_LEN)
        .context("Xiaomi TransPack frame length overflow")?;
    let total_len = u16::try_from(total_len).context("Xiaomi TransPack frame exceeds u16")?;

    let mut frame = Vec::with_capacity(total_len as usize);
    frame.push(TRANS_PACKET_PROTOCOL_MARKER | (data_type << 3));
    frame.push(TRANS_PACKET_BASE_HEADER_LEN as u8);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Decodes one complete Xiaomi `TransPackMesh` frame.
pub fn decode_trans_packet(frame: &[u8]) -> anyhow::Result<DecodedTransPacket<'_>> {
    if frame.len() < TRANS_PACKET_BASE_HEADER_LEN + 1 {
        bail!(
            "Xiaomi TransPack frame is too short: {} < {}",
            frame.len(),
            TRANS_PACKET_BASE_HEADER_LEN + 1
        );
    }

    let marker = frame[0] & 0x07;
    if marker != TRANS_PACKET_PROTOCOL_MARKER {
        bail!(
            "unexpected Xiaomi TransPack protocol marker {marker}; expected {TRANS_PACKET_PROTOCOL_MARKER}"
        );
    }
    let data_type = (frame[0] >> 3) & TRANS_PACKET_MAX_DATA_TYPE;

    // Native OnDecodeData masks the low nibble. The high nibble is currently
    // zero in EncodeData and is reserved/unknown, so fail closed rather than
    // silently accepting semantics we have not recovered.
    if frame[1] & 0xf0 != 0 {
        bail!("unsupported Xiaomi TransPack header flags");
    }
    let header_len = usize::from(frame[1] & 0x0f);
    if header_len < TRANS_PACKET_BASE_HEADER_LEN {
        bail!(
            "invalid Xiaomi TransPack header length {header_len}; minimum is {TRANS_PACKET_BASE_HEADER_LEN}"
        );
    }

    let declared_len = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
    if declared_len != frame.len() {
        bail!(
            "Xiaomi TransPack declared length {declared_len} does not match message length {}",
            frame.len()
        );
    }
    if header_len >= declared_len {
        bail!("Xiaomi TransPack frame has no payload after its header");
    }

    Ok(DecodedTransPacket {
        data_type,
        header_extension: &frame[TRANS_PACKET_BASE_HEADER_LEN..header_len],
        payload: &frame[header_len..declared_len],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_protocol_vector_matches_native_encoder_disassembly() {
        assert_eq!(
            encode_trans_packet(1, &[1, 2, 3, 4]).unwrap(),
            [0x09, 0x04, 0x00, 0x08, 1, 2, 3, 4]
        );
    }

    #[test]
    fn known_data_types_are_inserted_into_bits_three_through_seven() {
        assert_eq!(encode_trans_packet(1, &[0xaa]).unwrap()[0], 0x09);
        assert_eq!(encode_trans_packet(2, &[0xaa]).unwrap()[0], 0x11);
        assert_eq!(encode_trans_packet(4, &[0xaa]).unwrap()[0], 0x21);
        assert_eq!(encode_trans_packet(31, &[0xaa]).unwrap()[0], 0xf9);
    }

    #[test]
    fn round_trip_preserves_type_extension_and_payload() {
        let frame = encode_trans_packet(4, b"clipboard").unwrap();
        let decoded = decode_trans_packet(&frame).unwrap();
        assert_eq!(decoded.data_type, 4);
        assert!(decoded.header_extension.is_empty());
        assert_eq!(decoded.payload, b"clipboard");
    }

    #[test]
    fn decoder_accepts_native_style_extended_header() {
        let frame = [0x11, 0x06, 0x00, 0x09, 0xaa, 0xbb, 1, 2, 3];
        let decoded = decode_trans_packet(&frame).unwrap();
        assert_eq!(decoded.data_type, 2);
        assert_eq!(decoded.header_extension, [0xaa, 0xbb]);
        assert_eq!(decoded.payload, [1, 2, 3]);
    }

    #[test]
    fn rejects_empty_oversized_or_invalid_frames() {
        assert!(encode_trans_packet(1, &[]).is_err());
        assert!(encode_trans_packet(32, &[1]).is_err());
        assert!(encode_trans_packet(1, &vec![0; TRANS_PACKET_MAX_PAYLOAD_LEN + 1]).is_err());

        assert!(decode_trans_packet(&[0x09, 0x04, 0, 4]).is_err());
        assert!(decode_trans_packet(&[0x08, 0x04, 0, 5, 1]).is_err());
        assert!(decode_trans_packet(&[0x09, 0x14, 0, 5, 1]).is_err());
        assert!(decode_trans_packet(&[0x09, 0x03, 0, 5, 1]).is_err());
        assert!(decode_trans_packet(&[0x09, 0x04, 0, 6, 1]).is_err());
        assert!(decode_trans_packet(&[0x09, 0x05, 0, 5, 1]).is_err());
    }
}
