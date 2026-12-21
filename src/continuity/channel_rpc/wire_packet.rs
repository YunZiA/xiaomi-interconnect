use super::*;

pub fn wrap_file_stream_data(packet_id: u32, offset: usize, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() || data.len() > CHANNEL_FILE_DATA_CHUNK_LEN {
        bail!("invalid Xiaomi Channel file data block length");
    }

    let node_len = 48_usize
        .checked_add(data.len())
        .context("Xiaomi Channel file data node length overflow")?;
    let root_len = 10_usize
        .checked_add(node_len)
        .context("Xiaomi Channel file data root length overflow")?;
    let mut result = Vec::with_capacity(root_len + 8);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&0xffff_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(root_len)?.to_be_bytes());
    result.extend_from_slice(&3_u16.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&3_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(node_len)?.to_be_bytes());
    append_tlv_u32(&mut result, 0, packet_id);
    append_tlv_u64(&mut result, 1, u64::try_from(offset)?);
    append_tlv_u32(&mut result, 2, u32::try_from(data.len())?);
    append_tlv_bytes(&mut result, 3, data)?;
    debug_assert_eq!(result.len(), root_len + 8);
    Ok(result)
}

pub fn wrap_file_stream_state(packet_id: u32, state: u32, item_id: u16) -> Vec<u8> {
    let mut result = Vec::with_capacity(52);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&0xffff_u16.to_be_bytes());
    result.extend_from_slice(&44_u32.to_be_bytes());
    result.extend_from_slice(&2_u16.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&2_u16.to_be_bytes());
    result.extend_from_slice(&34_u32.to_be_bytes());
    append_tlv_u32(&mut result, 0, packet_id);
    append_tlv_u32(&mut result, 1, state);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&2_u16.to_be_bytes());
    result.extend_from_slice(&2_u32.to_be_bytes());
    result.extend_from_slice(&item_id.to_be_bytes());
    debug_assert_eq!(result.len(), 52);
    result
}

/// Validates the Channel SDK's initial receive acceptance for a file stream.
///
/// This is a Packet type-2 control envelope with packet id zero, accepted
/// state two, and the stream-wide item selector `0xffff`. Keeping this parser
/// strict prevents an ordinary business protobuf or an error response from
/// being mistaken for permission to disclose file bytes.
pub fn parse_file_stream_accept(control: &[u8]) -> anyhow::Result<()> {
    if control != wrap_file_stream_state(0, 2, 0xffff) {
        bail!(
            "invalid Xiaomi Channel file stream acceptance frame ({} bytes)",
            control.len()
        );
    }
    Ok(())
}

pub fn parse_file_stream_success(control: &[u8]) -> anyhow::Result<()> {
    if control != wrap_file_stream_state(0, 3, 0xffff) {
        bail!(
            "invalid Xiaomi Channel file stream completion frame ({} bytes)",
            control.len()
        );
    }
    Ok(())
}

pub(crate) fn parse_negotiation_request(bytes: &[u8], server_channel_id: u32) -> anyhow::Result<()> {
    pub(crate) const PREFIX: &[u8] = &[
        0x01, 0x01, 0xff, 0xff, 0, 0, 0, 0x2e, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0x24, 0, 0x03, 0, 0,
        0, 0, 0, 0x04,
    ];
    pub(crate) const SUFFIX: &[u8] = &[
        0, 0x03, 0, 0x01, 0, 0, 0, 0x04, 0, 0, 0, 0x01, 0, 0x03, 0, 0x02, 0, 0, 0, 0x04, 0, 0,
        0xff, 0,
    ];
    if bytes.len() != PREFIX.len() + 4 + SUFFIX.len()
        || !bytes.starts_with(PREFIX)
        || !bytes.ends_with(SUFFIX)
    {
        bail!("invalid Xiaomi Channel socket negotiation request");
    }
    let channel_id = u32::from_be_bytes(
        bytes[PREFIX.len()..PREFIX.len() + 4]
            .try_into()
            .expect("four-byte channel id"),
    );
    if channel_id != server_channel_id {
        bail!("Xiaomi Channel socket negotiation id mismatch");
    }
    Ok(())
}

pub fn build_negotiation_request(server_channel_id: u32) -> Vec<u8> {
    let mut result = vec![
        0x01, 0x01, 0xff, 0xff, 0, 0, 0, 0x2e, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0x24, 0, 0x03, 0, 0,
        0, 0, 0, 0x04,
    ];
    result.extend_from_slice(&server_channel_id.to_be_bytes());
    result.extend_from_slice(&[
        0, 0x03, 0, 0x01, 0, 0, 0, 0x04, 0, 0, 0, 0x01, 0, 0x03, 0, 0x02, 0, 0, 0, 0x04, 0, 0,
        0xff, 0,
    ]);
    result
}

pub(crate) fn build_negotiation_response(server_channel_id: u32) -> Vec<u8> {
    let mut result = vec![
        0x01, 0x01, 0xff, 0xff, 0, 0, 0, 0x22, 0, 0x04, 0x01, 0, 0, 0x04, 0, 0, 0, 0x18, 0, 0x03,
        0, 0, 0, 0, 0, 0x04,
    ];
    result.extend_from_slice(&server_channel_id.to_be_bytes());
    result.extend_from_slice(&[0, 0x03, 0, 0x01, 0, 0, 0, 0x04, 0, 0, 0xff, 0]);
    result
}

pub fn parse_negotiation_response(bytes: &[u8], server_channel_id: u32) -> anyhow::Result<()> {
    if bytes != build_negotiation_response(server_channel_id) {
        bail!("invalid Xiaomi Channel socket negotiation response");
    }
    Ok(())
}

pub(crate) fn send_channel_message(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    message: &ChannelMessage,
) -> anyhow::Result<()> {
    send_encrypted_packet(session, key, &wrap_packet_bytes(&message.encode_to_vec())?)
}

pub(crate) fn receive_channel_message(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
) -> anyhow::Result<ChannelMessage> {
    let packet = receive_encrypted_business_packet(session, key, BUSINESS_PACKET_TIMEOUT)?;
    let payload = unwrap_packet_bytes(&packet)?;
    let message = ChannelMessage::decode(payload)
        .context("decode Xiaomi universalClipboard business response")?;
    // Native HyperOS encoders preserve unknown/default fields that prost
    // intentionally drops on re-encode. The socket packet is already
    // authenticated and each supported response below is validated by type,
    // sequence, status, bounds and required fields, so byte-for-byte protobuf
    // canonicalization would reject genuine phones without adding security.
    Ok(message)
}

pub fn wrap_packet_bytes(payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    if payload.len() > MAX_CHANNEL_BUSINESS_PACKET_LEN {
        bail!("Xiaomi Channel business packet is too large");
    }
    let root_len = u32::try_from(
        18_usize
            .checked_add(payload.len())
            .context("Xiaomi Channel Packet::FromBytes root length overflow")?,
    )?;
    let nodes_len = u32::try_from(
        8_usize
            .checked_add(payload.len())
            .context("Xiaomi Channel Packet::FromBytes node length overflow")?,
    )?;
    let payload_len = u32::try_from(payload.len())?;
    let mut result = Vec::with_capacity(26 + payload.len());
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&0xffff_u16.to_be_bytes());
    result.extend_from_slice(&root_len.to_be_bytes());
    result.extend_from_slice(&1_u16.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&1_u16.to_be_bytes());
    result.extend_from_slice(&nodes_len.to_be_bytes());
    result.extend_from_slice(&5_u16.to_be_bytes());
    result.extend_from_slice(&0_u16.to_be_bytes());
    result.extend_from_slice(&payload_len.to_be_bytes());
    result.extend_from_slice(payload);
    Ok(result)
}

/// Exact TLV emitted by `Packet::FromFile` in Xiaomi Channel SDK 4.1.
///
/// Unlike Packet::FromBytes this envelope contains only stream metadata. Raw
/// bytes follow in flow-controlled socket packets after the receiver accepts
/// the stream.
pub(crate) fn wrap_packet_file_metadata(
    content_len: usize,
    content_type: &str,
    file_name: &str,
) -> anyhow::Result<Vec<u8>> {
    if content_len == 0 || content_len > MAX_CHANNEL_FILE_LEN {
        bail!("invalid Xiaomi Channel file length {content_len}");
    }
    if content_type.is_empty()
        || content_type.len() > 255
        || file_name.is_empty()
        || file_name.len() > 1024
        || content_type.as_bytes().contains(&0)
        || file_name.as_bytes().contains(&0)
    {
        bail!("invalid Xiaomi Channel file metadata");
    }

    let file_fields_len = Some(16_usize)
        .and_then(|value| value.checked_add(8 + content_type.len()))
        .and_then(|value| value.checked_add(8 + file_name.len()))
        .and_then(|value| value.checked_add(8))
        .context("Xiaomi Channel file metadata length overflow")?;
    let file_choice_len = 10_usize
        .checked_add(file_fields_len)
        .context("Xiaomi Channel file choice length overflow")?;
    let file_node_len = 24_usize
        .checked_add(8 + file_choice_len)
        .context("Xiaomi Channel file node length overflow")?;
    let root_len = 10_usize
        .checked_add(file_node_len)
        .context("Xiaomi Channel file root length overflow")?;

    let mut result = Vec::with_capacity(root_len + 8);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&0xffff_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(root_len)?.to_be_bytes());
    // Root one-of: PacketType::FILE (2).
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_node_len)?.to_be_bytes());
    // Packet id, then the Channel SDK security-enabled marker.
    append_tlv_u32(&mut result, 0, 0);
    append_tlv_u32(&mut result, 1, FILE_PACKET_SECURITY_ENABLED);
    // File payload one-of, alternative zero.
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&2_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_choice_len)?.to_be_bytes());
    result.extend_from_slice(&0_u16.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&0_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_fields_len)?.to_be_bytes());
    append_tlv_u64(&mut result, 0, u64::try_from(content_len)?);
    append_tlv_bytes(&mut result, 1, content_type.as_bytes())?;
    append_tlv_bytes(&mut result, 2, file_name.as_bytes())?;
    append_tlv_bytes(&mut result, 3, &[])?;
    debug_assert_eq!(result.len(), root_len + 8);
    Ok(result)
}

/// 编码带显式 `tag`（字段 3）的 `Packet::FromFile` TLV，供 MiShare 将文件数据流
/// 与 `FileSendRequest.file_info[i].id` 关联。
pub fn wrap_packet_file_metadata_with_tag(
    content_len: usize,
    content_type: &str,
    file_name: &str,
    tag: &str,
) -> anyhow::Result<Vec<u8>> {
    if content_len == 0 || (content_len as u64) > MAX_MISHARE_STREAM_FILE_LEN {
        bail!("invalid Xiaomi Channel file length {content_len}");
    }
    if content_type.len() > 255
        || file_name.is_empty()
        || file_name.len() > 1024
        || tag.len() > 255
        || content_type.as_bytes().contains(&0)
        || file_name.as_bytes().contains(&0)
        || tag.as_bytes().contains(&0)
    {
        bail!("invalid Xiaomi Channel file metadata");
    }

    let file_fields_len = Some(16_usize)
        .and_then(|value| value.checked_add(8 + content_type.len()))
        .and_then(|value| value.checked_add(8 + file_name.len()))
        .and_then(|value| value.checked_add(8 + tag.len()))
        .context("Xiaomi Channel file metadata length overflow")?;
    let file_choice_len = 10_usize
        .checked_add(file_fields_len)
        .context("Xiaomi Channel file choice length overflow")?;
    let file_node_len = 24_usize
        .checked_add(8 + file_choice_len)
        .context("Xiaomi Channel file node length overflow")?;
    let root_len = 10_usize
        .checked_add(file_node_len)
        .context("Xiaomi Channel file root length overflow")?;

    let mut result = Vec::with_capacity(root_len + 8);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&0xffff_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(root_len)?.to_be_bytes());
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_node_len)?.to_be_bytes());
    append_tlv_u32(&mut result, 0, 0);
    append_tlv_u32(&mut result, 1, FILE_PACKET_SECURITY_ENABLED);
    result.extend_from_slice(&0x0101_u16.to_be_bytes());
    result.extend_from_slice(&2_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_choice_len)?.to_be_bytes());
    result.extend_from_slice(&0_u16.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&0_u16.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_fields_len)?.to_be_bytes());
    append_tlv_u64(&mut result, 0, u64::try_from(content_len)?);
    append_tlv_bytes(&mut result, 1, content_type.as_bytes())?;
    append_tlv_bytes(&mut result, 2, file_name.as_bytes())?;
    append_tlv_bytes(&mut result, 3, tag.as_bytes())?;
    debug_assert_eq!(result.len(), root_len + 8);
    Ok(result)
}

pub(crate) fn append_tlv_u32(bytes: &mut Vec<u8>, key: u16, value: u32) {
    bytes.extend_from_slice(&3_u16.to_be_bytes());
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&4_u32.to_be_bytes());
    bytes.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn append_tlv_u64(bytes: &mut Vec<u8>, key: u16, value: u64) {
    bytes.extend_from_slice(&4_u16.to_be_bytes());
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&8_u32.to_be_bytes());
    bytes.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn append_tlv_bytes(bytes: &mut Vec<u8>, key: u16, value: &[u8]) -> anyhow::Result<()> {
    bytes.extend_from_slice(&5_u16.to_be_bytes());
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&u32::try_from(value.len())?.to_be_bytes());
    bytes.extend_from_slice(value);
    Ok(())
}

pub fn unwrap_packet_bytes(bytes: &[u8]) -> anyhow::Result<&[u8]> {
    if bytes.len() < 26 || bytes.len() > MAX_CHANNEL_BUSINESS_PACKET_LEN + 26 {
        bail!("invalid Xiaomi Channel Packet::FromBytes length");
    }
    let root_len = u32::from_be_bytes(bytes[4..8].try_into().expect("four-byte root length"));
    let nodes_len = u32::from_be_bytes(bytes[14..18].try_into().expect("four-byte node length"));
    let payload_len =
        u32::from_be_bytes(bytes[22..26].try_into().expect("four-byte payload length"));
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || bytes[8..10] != [0, 1]
        || bytes[10..14] != [0x01, 0, 0, 1]
        || bytes[18..22] != [0, 5, 0, 0]
        || usize::try_from(root_len)? != bytes.len() - 8
        || usize::try_from(nodes_len)? != bytes.len() - 18
        || usize::try_from(payload_len)? != bytes.len() - 26
    {
        bail!("invalid Xiaomi Channel Packet::FromBytes envelope");
    }
    Ok(&bytes[26..])
}

pub(crate) struct ReceivedFileMetadata {
    pub(crate) packet_id: u32,
    pub(crate) content_len: usize,
    pub(crate) content_type: String,
}

/// Strict inverse of [`wrap_packet_file_metadata`]. Xiaomi's Channel SDK uses
/// a fixed TLV tree here; accepting a looser layout could confuse an ordinary
/// byte packet with a file stream.
pub(crate) fn parse_packet_file_metadata(bytes: &[u8]) -> anyhow::Result<ReceivedFileMetadata> {
    if bytes.len() < 100 || bytes.len() > 100 + 255 + 1024 {
        bail!("invalid Xiaomi Channel Packet::FromFile length");
    }
    let root_len = usize::try_from(u32::from_be_bytes(bytes[4..8].try_into().unwrap()))?;
    let node_len = usize::try_from(u32::from_be_bytes(bytes[14..18].try_into().unwrap()))?;
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || root_len != bytes.len() - 8
        || bytes[8..10] != FILE_PACKET_TYPE.to_be_bytes()
        || bytes[10..14] != [0x01, 0x00, 0x00, FILE_PACKET_TYPE as u8]
        || node_len != bytes.len() - 18
    {
        bail!("invalid Xiaomi Channel Packet::FromFile envelope");
    }

    let mut offset = 18usize;
    let packet_id = parse_tlv_u32(bytes, &mut offset, 0)?;
    if parse_tlv_u32(bytes, &mut offset, 1)? != FILE_PACKET_SECURITY_ENABLED {
        bail!("invalid Xiaomi Channel file security marker");
    }
    if bytes.get(offset..offset + 4) != Some(&[0x01, 0x01, 0, 2][..]) {
        bail!("invalid Xiaomi Channel file payload choice");
    }
    let choice_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset + 4..offset + 8)
            .context("truncated Xiaomi Channel file choice length")?
            .try_into()
            .unwrap(),
    ))?;
    if choice_len != bytes.len().saturating_sub(offset + 8) {
        bail!("invalid Xiaomi Channel file choice length");
    }
    offset += 8;
    if bytes.get(offset..offset + 6) != Some(&[0, 0, 0x01, 0, 0, 0][..]) {
        bail!("invalid Xiaomi Channel file choice alternative");
    }
    offset += 6;
    let fields_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset..offset + 4)
            .context("truncated Xiaomi Channel file fields length")?
            .try_into()
            .unwrap(),
    ))?;
    offset += 4;
    if fields_len != bytes.len().saturating_sub(offset) {
        bail!("invalid Xiaomi Channel file fields length");
    }

    let content_len = usize::try_from(parse_tlv_u64(bytes, &mut offset, 0)?)?;
    if content_len == 0 || content_len > MAX_CHANNEL_FILE_LEN {
        bail!("invalid Xiaomi Channel file content length");
    }
    let content_type = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 1, 255)?.to_vec())
        .context("Xiaomi Channel file content type is not UTF-8")?;
    let _file_name = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 2, 1024)?.to_vec())
        .context("Xiaomi Channel file name is not UTF-8")?;
    if !parse_tlv_bytes(bytes, &mut offset, 3, 0)?.is_empty() || offset != bytes.len() {
        bail!("invalid Xiaomi Channel trailing file metadata");
    }
    Ok(ReceivedFileMetadata {
        packet_id,
        content_len,
        content_type,
    })
}

pub(crate) struct ReceivedMiShareFileMetadata {
    pub(crate) packet_id: u32,
    pub(crate) content_len: usize,
    pub(crate) file_name: String,
    pub(crate) tag: String,
}

/// Parses a `Packet::FromFile` sent by Xiaomi MiShare (`T1.l` / `Packet.fromFileStream`),
/// where `content_len` may be `-1` (`u64::MAX`, resolved from `FileSendRequest`),
/// `content_type` may be empty, and `tag` (field 3) carries `file_info.id`.
pub(crate) fn parse_mishare_packet_file_metadata(
    bytes: &[u8],
    fallback_len: Option<usize>,
) -> anyhow::Result<ReceivedMiShareFileMetadata> {
    if bytes.len() < 80 || bytes.len() > 100 + 255 + 1024 + 255 {
        bail!("invalid Xiaomi MiShare Packet::FromFile length");
    }
    let root_len = usize::try_from(u32::from_be_bytes(bytes[4..8].try_into().unwrap()))?;
    let node_len = usize::try_from(u32::from_be_bytes(bytes[14..18].try_into().unwrap()))?;
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || root_len != bytes.len() - 8
        || bytes[8..10] != FILE_PACKET_TYPE.to_be_bytes()
        || bytes[10..14] != [0x01, 0x00, 0x00, FILE_PACKET_TYPE as u8]
        || node_len != bytes.len() - 18
    {
        bail!("invalid Xiaomi MiShare Packet::FromFile envelope");
    }

    let mut offset = 18usize;
    let packet_id = parse_tlv_u32(bytes, &mut offset, 0)?;
    if parse_tlv_u32(bytes, &mut offset, 1)? != FILE_PACKET_SECURITY_ENABLED {
        bail!("invalid Xiaomi MiShare file security marker");
    }
    if bytes.get(offset..offset + 4) != Some(&[0x01, 0x01, 0, 2][..]) {
        bail!("invalid Xiaomi MiShare file payload choice");
    }
    let choice_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset + 4..offset + 8)
            .context("truncated Xiaomi MiShare file choice length")?
            .try_into()
            .unwrap(),
    ))?;
    if choice_len != bytes.len().saturating_sub(offset + 8) {
        bail!("invalid Xiaomi MiShare file choice length");
    }
    offset += 8;
    if bytes.get(offset..offset + 6) != Some(&[0, 0, 0x01, 0, 0, 0][..]) {
        bail!("invalid Xiaomi MiShare file choice alternative");
    }
    offset += 6;
    let fields_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset..offset + 4)
            .context("truncated Xiaomi MiShare file fields length")?
            .try_into()
            .unwrap(),
    ))?;
    offset += 4;
    if fields_len != bytes.len().saturating_sub(offset) {
        bail!("invalid Xiaomi MiShare file fields length");
    }

    let raw_content_len = parse_tlv_u64(bytes, &mut offset, 0)?;
    let content_len = if raw_content_len == u64::MAX || raw_content_len == 0 {
        fallback_len.unwrap_or(0)
    } else {
        usize::try_from(raw_content_len)?
    };
    if content_len == 0 || (content_len as u64) > MAX_MISHARE_STREAM_FILE_LEN {
        bail!("invalid Xiaomi MiShare file content length");
    }
    // Field 1 (content type) must still be consumed to advance the TLV offset
    // and validated as UTF-8, even though no caller needs the value.
    let _content_type = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 1, 255)?.to_vec())
        .context("Xiaomi MiShare file content type is not UTF-8")?;
    let file_name = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 2, 1024)?.to_vec())
        .context("Xiaomi MiShare file name is not UTF-8")?;
    let tag = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 3, 255)?.to_vec())
        .context("Xiaomi MiShare file tag is not UTF-8")?;
    if offset != bytes.len() {
        bail!("invalid Xiaomi MiShare trailing file metadata");
    }
    Ok(ReceivedMiShareFileMetadata {
        packet_id,
        content_len,
        file_name,
        tag,
    })
}

pub(crate) struct ReceivedDistributedFileMetadata {
    pub(crate) packet_id: u32,
    pub(crate) content_len: Option<usize>,
    pub(crate) content_type: String,
    pub(crate) file_name: String,
    pub(crate) tag: String,
}

pub(crate) fn parse_distributed_file_packet_metadata(
    bytes: &[u8],
) -> anyhow::Result<ReceivedDistributedFileMetadata> {
    if bytes.len() < 80 || bytes.len() > 100 + 255 + 1024 + 1024 {
        bail!("invalid Xiaomi DistributedFile Packet::FromFile length");
    }
    let root_len = usize::try_from(u32::from_be_bytes(bytes[4..8].try_into().unwrap()))?;
    let node_len = usize::try_from(u32::from_be_bytes(bytes[14..18].try_into().unwrap()))?;
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || root_len != bytes.len() - 8
        || bytes[8..10] != FILE_PACKET_TYPE.to_be_bytes()
        || bytes[10..14] != [0x01, 0x00, 0x00, FILE_PACKET_TYPE as u8]
        || node_len != bytes.len() - 18
    {
        bail!("invalid Xiaomi DistributedFile Packet::FromFile envelope");
    }
    let mut offset = 18usize;
    let packet_id = parse_tlv_u32(bytes, &mut offset, 0)?;
    if parse_tlv_u32(bytes, &mut offset, 1)? != FILE_PACKET_SECURITY_ENABLED {
        bail!("invalid Xiaomi DistributedFile security marker");
    }
    if bytes.get(offset..offset + 4) != Some(&[0x01, 0x01, 0, 2][..]) {
        bail!("invalid Xiaomi DistributedFile payload choice");
    }
    let choice_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset + 4..offset + 8)
            .context("truncated Xiaomi DistributedFile choice length")?
            .try_into()
            .unwrap(),
    ))?;
    if choice_len != bytes.len().saturating_sub(offset + 8) {
        bail!("invalid Xiaomi DistributedFile choice length");
    }
    offset += 8;
    if bytes.get(offset..offset + 6) != Some(&[0, 0, 0x01, 0, 0, 0][..]) {
        bail!("invalid Xiaomi DistributedFile choice alternative");
    }
    offset += 6;
    let fields_len = usize::try_from(u32::from_be_bytes(
        bytes
            .get(offset..offset + 4)
            .context("truncated Xiaomi DistributedFile fields length")?
            .try_into()
            .unwrap(),
    ))?;
    offset += 4;
    if fields_len != bytes.len().saturating_sub(offset) {
        bail!("invalid Xiaomi DistributedFile fields length");
    }
    let raw_content_len = parse_tlv_u64(bytes, &mut offset, 0)?;
    let content_len = if raw_content_len == u64::MAX || raw_content_len == 0 {
        None
    } else {
        usize::try_from(raw_content_len).ok()
    };
    let content_type = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 1, 255)?.to_vec())
        .unwrap_or_default();
    let file_name = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 2, 1024)?.to_vec())
        .unwrap_or_default();
    let tag = String::from_utf8(parse_tlv_bytes(bytes, &mut offset, 3, 1024)?.to_vec())
        .unwrap_or_default();
    if offset != bytes.len() {
        bail!("invalid Xiaomi DistributedFile trailing file metadata");
    }
    Ok(ReceivedDistributedFileMetadata {
        packet_id,
        content_len,
        content_type,
        file_name,
        tag,
    })
}

pub(crate) fn receive_distributed_file_stream(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: Option<usize>,
) -> anyhow::Result<Vec<u8>> {
    let mut result = Vec::with_capacity(expected_len.unwrap_or(64 * 1024).min(64 * 1024 * 1024));
    let mut empty_blocks = 0_u8;
    let mut saw_partial_block = false;
    loop {
        let timeout = if !result.is_empty() && saw_partial_block {
            std::time::Duration::from_millis(800)
        } else if !result.is_empty() {
            std::time::Duration::from_millis(3000)
        } else {
            BUSINESS_PACKET_TIMEOUT
        };
        let frame = match receive_encrypted_business_packet(session, key, timeout) {
            Ok(f) => f,
            Err(err) => {
                if !result.is_empty()
                    && (saw_partial_block || expected_len.is_some_and(|exp| result.len() >= exp))
                {
                    let _ = send_encrypted_packet(
                        session,
                        key,
                        &wrap_file_stream_state(packet_id, 3, 0xffff),
                    );
                    let _ = session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT);
                    return Ok(result);
                }
                return Err(err);
            }
        };
        if frame == wrap_file_stream_state(packet_id, 3, 0xffff) {
            let _ = send_encrypted_packet(session, key, &wrap_file_stream_state(packet_id, 3, 0xffff));
            let _ = session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT);
            return Ok(result);
        }
        let block = match parse_file_stream_data(&frame) {
            Ok(b) => b,
            Err(err) => {
                // Packet.fromFileStream 在 EOF (InputStream.read() == -1) 时发送 66 字节的空块/EOF 帧（data_len 可能为 0xffff_ffff）
                if !result.is_empty() && frame.len() <= 100 {
                    let _ = send_encrypted_packet(
                        session,
                        key,
                        &wrap_file_stream_state(packet_id, 3, 0xffff),
                    );
                    let _ = session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT);
                    return Ok(result);
                }
                return Err(err);
            }
        };
        if block.packet_id != packet_id {
            bail!("Xiaomi DistributedFile stream packet id mismatch");
        }
        if block.data.is_empty() {
            if !result.is_empty() || expected_len == Some(0) {
                let _ = send_encrypted_packet(session, key, &wrap_file_stream_state(packet_id, 3, 0xffff));
                let _ = session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT);
                return Ok(result);
            }
            empty_blocks = empty_blocks.saturating_add(1);
            if empty_blocks > 4 {
                bail!("too many empty Xiaomi DistributedFile stream frames");
            }
            continue;
        }
        if block.data.len() < CHANNEL_FILE_DATA_CHUNK_LEN {
            saw_partial_block = true;
        }
        result.extend_from_slice(block.data);
        if let Some(exp) = expected_len {
            if result.len() >= exp {
                if let Ok(next_frame) =
                    receive_encrypted_business_packet(session, key, std::time::Duration::from_millis(250))
                {
                    if next_frame.len() <= 100 {
                        let _ = send_encrypted_packet(
                            session,
                            key,
                            &wrap_file_stream_state(packet_id, 3, 0xffff),
                        );
                        let _ = session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT);
                    }
                }
                return Ok(result);
            }
        }
    }
}

pub(crate) fn receive_file_stream(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
) -> anyhow::Result<Vec<u8>> {
    receive_file_stream_with_progress(session, key, packet_id, expected_len, |_, _| true)
}

/// 接收 Xiaomi Channel 文件流到内存缓冲并按块回报进度（适用于剪贴板等小文件场景）。
///
/// `on_progress` 返回 `false` 时立即中止接收并返回用户取消错误。
pub(crate) fn receive_file_stream_with_progress<F>(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
    on_progress: F,
) -> anyhow::Result<Vec<u8>>
where
    F: FnMut(usize, usize) -> bool,
{
    if expected_len > 2 * 1024 * 1024 * 1024 {
        bail!("Xiaomi Channel file stream exceeds in-memory buffer limit");
    }
    let mut result = Vec::with_capacity(expected_len.min(64 * 1024 * 1024));
    receive_file_stream_to_writer(
        session,
        key,
        packet_id,
        expected_len,
        &mut result,
        on_progress,
    )?;
    Ok(result)
}

/// 将 Xiaomi Channel `Packet::FromFile` 数据流流式写入 `writer`，避免整份文件驻留内存。
///
/// 整个文件流复用单个 [`Aes256Gcm`] 实例处理加解密；`on_progress` 返回 `false` 时立即中止接收。
pub(crate) fn receive_file_stream_to_writer<W, F>(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
    writer: &mut W,
    mut on_progress: F,
) -> anyhow::Result<usize>
where
    W: Write,
    F: FnMut(usize, usize) -> bool,
{
    let cipher = new_channel_cipher(key);
    let mut written_len = 0_usize;
    let mut empty_blocks = 0_u8;
    let terminal_state = wrap_file_stream_state(packet_id, 3, 0xffff);
    loop {
        if !on_progress(written_len, expected_len) {
            bail!("MiShare transfer cancelled by user");
        }
        let frame = receive_encrypted_business_packet_with_cipher(
            session,
            &cipher,
            None,
            BUSINESS_PACKET_TIMEOUT,
        )?;
        if frame == terminal_state {
            if written_len != expected_len {
                bail!("Xiaomi Channel file stream completed before all bytes arrived");
            }
            writer
                .flush()
                .context("flush Xiaomi Channel received file stream")?;
            send_encrypted_packet_with_cipher(session, &cipher, &terminal_state)?;
            session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT)?;
            let _ = on_progress(written_len, expected_len);
            return Ok(written_len);
        }
        let block = parse_file_stream_data(&frame)?;
        if block.packet_id != packet_id {
            bail!("Xiaomi Channel file stream packet id mismatch");
        }
        if block.data.is_empty() {
            if written_len == expected_len && block.offset == expected_len {
                writer
                    .flush()
                    .context("flush Xiaomi Channel received file stream")?;
                send_encrypted_packet_with_cipher(session, &cipher, &terminal_state)?;
                session.wait_send_drained(CHANNEL_FILE_BLOCK_TIMEOUT)?;
                let _ = on_progress(written_len, expected_len);
                return Ok(written_len);
            }
            if written_len != 0 || (block.offset != 0 && block.offset != expected_len) {
                if std::env::var_os("XIAOMI_CHANNEL_TRACE").is_some() {
                    bail!(
                        "invalid Xiaomi Channel empty file stream preamble result={} value={} expected={}",
                        written_len,
                        block.offset,
                        expected_len,
                    );
                }
                bail!("invalid Xiaomi Channel empty file stream preamble");
            }
            empty_blocks = empty_blocks.saturating_add(1);
            if empty_blocks > 4 {
                bail!("too many empty Xiaomi Channel file stream frames");
            }
            continue;
        }
        if block.offset != written_len {
            bail!("Xiaomi Channel file stream offset mismatch");
        }
        let new_len = written_len
            .checked_add(block.data.len())
            .context("Xiaomi Channel received file length overflow")?;
        if new_len > expected_len || (new_len as u64) > MAX_MISHARE_STREAM_FILE_LEN {
            bail!("Xiaomi Channel file stream exceeds advertised size");
        }
        writer
            .write_all(block.data)
            .context("write Xiaomi Channel file stream chunk")?;
        written_len = new_len;
        let _ = on_progress(written_len, expected_len);
    }
}

pub(crate) struct ReceivedFileBlock<'a> {
    pub(crate) packet_id: u32,
    pub(crate) offset: usize,
    pub(crate) data: &'a [u8],
}

pub(crate) fn parse_file_stream_data(bytes: &[u8]) -> anyhow::Result<ReceivedFileBlock<'_>> {
    if bytes.len() < 66 || bytes.len() > 66 + CHANNEL_FILE_DATA_CHUNK_LEN {
        if std::env::var_os("XIAOMI_CHANNEL_TRACE").is_some() {
            let prefix_len = bytes.len().min(160);
            bail!(
                "invalid Xiaomi Channel file data frame length {} prefix={}",
                bytes.len(),
                hex::encode(&bytes[..prefix_len]),
            );
        }
        bail!("invalid Xiaomi Channel file data frame length");
    }
    let root_len = usize::try_from(u32::from_be_bytes(bytes[4..8].try_into().unwrap()))?;
    let node_len = usize::try_from(u32::from_be_bytes(bytes[14..18].try_into().unwrap()))?;
    if bytes[..4] != [0x01, 0x01, 0xff, 0xff]
        || root_len != bytes.len() - 8
        || bytes[8..14] != [0, 3, 0x01, 0, 0, 3]
        || node_len != bytes.len() - 18
    {
        bail!("invalid Xiaomi Channel file data envelope");
    }
    let mut offset = 18usize;
    let packet_id = parse_tlv_u32(bytes, &mut offset, 0)?;
    let stream_offset = usize::try_from(parse_tlv_u64(bytes, &mut offset, 1)?)?;
    let data_len = usize::try_from(parse_tlv_u32(bytes, &mut offset, 2)?)?;
    let data = parse_tlv_bytes(bytes, &mut offset, 3, CHANNEL_FILE_DATA_CHUNK_LEN)?;
    if data.len() != data_len || offset != bytes.len() {
        bail!("invalid Xiaomi Channel file data block");
    }
    Ok(ReceivedFileBlock {
        packet_id,
        offset: stream_offset,
        data,
    })
}

pub(crate) fn parse_tlv_u32(bytes: &[u8], offset: &mut usize, key: u16) -> anyhow::Result<u32> {
    let value = parse_tlv(bytes, offset, 3, key, 4, 4)?;
    Ok(u32::from_be_bytes(value.try_into().unwrap()))
}

pub(crate) fn parse_tlv_u64(bytes: &[u8], offset: &mut usize, key: u16) -> anyhow::Result<u64> {
    let value = parse_tlv(bytes, offset, 4, key, 8, 8)?;
    Ok(u64::from_be_bytes(value.try_into().unwrap()))
}

pub(crate) fn parse_tlv_bytes<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    key: u16,
    max_len: usize,
) -> anyhow::Result<&'a [u8]> {
    parse_tlv(bytes, offset, 5, key, 0, max_len)
}

pub(crate) fn parse_tlv<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    value_type: u16,
    key: u16,
    exact_len: usize,
    max_len: usize,
) -> anyhow::Result<&'a [u8]> {
    let header = bytes
        .get(*offset..*offset + 8)
        .context("truncated Xiaomi Channel TLV header")?;
    let length = usize::try_from(u32::from_be_bytes(header[4..8].try_into().unwrap()))?;
    if u16::from_be_bytes(header[..2].try_into().unwrap()) != value_type
        || u16::from_be_bytes(header[2..4].try_into().unwrap()) != key
        || (exact_len != 0 && length != exact_len)
        || length > max_len
    {
        bail!("invalid Xiaomi Channel TLV field");
    }
    let start = *offset + 8;
    let end = start
        .checked_add(length)
        .context("Xiaomi Channel TLV length overflow")?;
    let value = bytes
        .get(start..end)
        .context("truncated Xiaomi Channel TLV value")?;
    *offset = end;
    Ok(value)
}

/// 构造通道层复用的 AES-256-GCM 密码实例，避免在流式传输热路径上逐分片重复展开轮密钥。
pub fn new_channel_cipher(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("AES-256 key has fixed length")
}

pub(crate) fn decode_encrypted_fragment(bytes: &[u8], key: &[u8; 32]) -> anyhow::Result<DecodedFragment> {
    let cipher = new_channel_cipher(key);
    decode_encrypted_fragment_with_cipher(bytes, &cipher)
}

pub(crate) fn decode_encrypted_fragment_with_cipher(
    bytes: &[u8],
    cipher: &Aes256Gcm,
) -> anyhow::Result<DecodedFragment> {
    if bytes.len() < CHANNEL_PACKET_HEADER_LEN + AES_GCM_NONCE_LEN + AES_GCM_TAG_LEN {
        bail!("truncated Xiaomi Channel encrypted packet");
    }
    let flags = u16::from_le_bytes([bytes[0], bytes[1]]);
    let header_len = usize::from((flags >> 8) & 0x0f);
    let total_len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    let fragment_index = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let fragment_count = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    if flags & 0x07 != 2
        || flags & 0x4000 == 0
        || header_len != CHANNEL_PACKET_HEADER_LEN
        || total_len != bytes.len()
        || fragment_count == 0
        || fragment_count > MAX_CHANNEL_FRAGMENT_COUNT
        || fragment_index >= fragment_count
    {
        bail!("invalid Xiaomi Channel encrypted packet header");
    }
    let plaintext = cipher
        .decrypt(
            &Nonce::try_from(
                &bytes[CHANNEL_PACKET_HEADER_LEN..CHANNEL_PACKET_HEADER_LEN + AES_GCM_NONCE_LEN],
            )
            .expect("12-byte AES-GCM nonce"),
            &bytes[CHANNEL_PACKET_HEADER_LEN + AES_GCM_NONCE_LEN..],
        )
        .map_err(|_| anyhow::anyhow!("decrypt Xiaomi Channel fragment"))?;
    Ok(DecodedFragment {
        index: fragment_index,
        count: fragment_count,
        plaintext,
    })
}

pub fn encode_encrypted_fragments(
    plaintext: &[u8],
    key: &[u8; 32],
    max_plaintext_len: usize,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let cipher = new_channel_cipher(key);
    encode_encrypted_fragments_with_cipher(plaintext, &cipher, max_plaintext_len)
}

/// 使用预初始化的 [`Aes256Gcm`] 实例将明文切分并加密为 `FragmentUtils` 帧序列。
pub fn encode_encrypted_fragments_with_cipher(
    plaintext: &[u8],
    cipher: &Aes256Gcm,
    max_plaintext_len: usize,
) -> anyhow::Result<Vec<Vec<u8>>> {
    if plaintext.is_empty()
        || plaintext.len() > MAX_CHANNEL_BUSINESS_PACKET_LEN + 26
        || max_plaintext_len == 0
    {
        bail!("invalid Xiaomi Channel plaintext packet length");
    }
    let fragment_count = plaintext.len().div_ceil(max_plaintext_len);
    if fragment_count > MAX_CHANNEL_FRAGMENT_COUNT || fragment_count > usize::from(u16::MAX) {
        bail!("Xiaomi Channel packet has too many fragments");
    }
    plaintext
        .chunks(max_plaintext_len)
        .enumerate()
        .map(|(index, chunk)| {
            let mut nonce = [0_u8; AES_GCM_NONCE_LEN];
            rand::rng().fill_bytes(&mut nonce);
            let encrypted = cipher
                .encrypt(&Nonce::try_from(&nonce[..]).expect("12-byte AES-GCM nonce"), chunk)
                .map_err(|_| anyhow::anyhow!("encrypt Xiaomi Channel fragment"))?;
            let total_len = CHANNEL_PACKET_HEADER_LEN
                .checked_add(AES_GCM_NONCE_LEN)
                .and_then(|value| value.checked_add(encrypted.len()))
                .context("Xiaomi Channel encrypted packet length overflow")?;
            let total_len = u16::try_from(total_len)
                .context("Xiaomi Channel encrypted fragment is too large")?;
            let mut result = Vec::with_capacity(usize::from(total_len));
            result.extend_from_slice(&CHANNEL_PACKET_FLAGS.to_le_bytes());
            result.extend_from_slice(&total_len.to_be_bytes());
            result.extend_from_slice(&u16::try_from(index)?.to_be_bytes());
            result.extend_from_slice(&u16::try_from(fragment_count)?.to_be_bytes());
            result.extend_from_slice(&nonce);
            result.extend_from_slice(&encrypted);
            Ok(result)
        })
        .collect()
}

pub(crate) fn send_encrypted_packet_with_cipher(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    plaintext: &[u8],
) -> anyhow::Result<()> {
    for fragment in
        encode_encrypted_fragments_with_cipher(plaintext, cipher, CHANNEL_FRAGMENT_PLAINTEXT_LEN)?
    {
        session.send_message(&fragment)?;
    }
    Ok(())
}

pub fn receive_encrypted_business_packet(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    receive_encrypted_business_packet_with_fallback(session, key, None, timeout)
}

pub fn receive_encrypted_business_packet_with_fallback(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    fallback_key: Option<&[u8; 32]>,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    let cipher = new_channel_cipher(key);
    let fallback_cipher = fallback_key.map(new_channel_cipher);
    receive_encrypted_business_packet_with_cipher(
        session,
        &cipher,
        fallback_cipher.as_ref(),
        timeout,
    )
}

/// 使用预初始化的 [`Aes256Gcm`] 实例接收并重组加密业务包；单分片载荷直接返回，避免二次拷贝。
pub fn receive_encrypted_business_packet_with_cipher(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    fallback_cipher: Option<&Aes256Gcm>,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    tracing::trace!("receive_encrypted_business_packet: waiting for fragment...");
    let msg = session.receive_message(timeout)?;
    if tracing::enabled!(tracing::Level::TRACE) {
        let preview_len = msg.len().min(64);
        tracing::trace!(
            msg_len = msg.len(),
            msg_prefix_hex = %hex::encode(&msg[..preview_len]),
            "receive_encrypted_business_packet: got fragment message"
        );
    }
    let first = match decode_encrypted_fragment_with_cipher(&msg, cipher) {
        Ok(dec) => dec,
        Err(err) => {
            if let Some(fb) = fallback_cipher {
                decode_encrypted_fragment_with_cipher(&msg, fb)?
            } else {
                return Err(err);
            }
        }
    };
    if first.count == 1 {
        return Ok(first.plaintext);
    }
    let count = first.count;
    let mut fragments = vec![None; count];
    let mut total_len = first.plaintext.len();
    fragments[first.index] = Some(first.plaintext);
    while fragments.iter().any(Option::is_none) {
        let raw_frag = session.receive_message(timeout.max(Duration::from_millis(500)))?;
        let fragment = match decode_encrypted_fragment_with_cipher(&raw_frag, cipher) {
            Ok(dec) => dec,
            Err(err) => {
                if let Some(fb) = fallback_cipher {
                    decode_encrypted_fragment_with_cipher(&raw_frag, fb)?
                } else {
                    return Err(err);
                }
            }
        };
        if fragment.count != count {
            bail!("Xiaomi Channel fragment-count mismatch");
        }
        if fragments[fragment.index].is_none() {
            total_len = total_len
                .checked_add(fragment.plaintext.len())
                .context("Xiaomi Channel reassembled packet length overflow")?;
            if total_len > MAX_CHANNEL_BUSINESS_PACKET_LEN + 26 {
                bail!("Xiaomi Channel reassembled packet is too large");
            }
            fragments[fragment.index] = Some(fragment.plaintext);
        }
    }
    let mut result = Vec::with_capacity(total_len);
    for fragment in fragments {
        result.extend(fragment.expect("all fragments received"));
    }
    Ok(result)
}

pub(crate) struct DecodedFragment {
    pub(crate) index: usize,
    pub(crate) count: usize,
    pub(crate) plaintext: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DecodedChannelProtocol<'a> {
    pub protocol_type: u8,
    pub payload: &'a [u8],
}

pub fn decode_channel_protocol(bytes: &[u8]) -> anyhow::Result<DecodedChannelProtocol<'_>> {
    if bytes.len() < CHANNEL_PROTOCOL_HEADER_LEN {
        bail!("truncated Xiaomi Channel protocol header");
    }
    let header_len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    if header_len != CHANNEL_PROTOCOL_HEADER_LEN || bytes[3] != CHANNEL_PROTOCOL_HEADER_LEN as u8 {
        bail!("unsupported Xiaomi Channel protocol header");
    }
    let total_len = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    if total_len != bytes.len() || total_len < header_len {
        bail!("invalid Xiaomi Channel protocol length");
    }
    Ok(DecodedChannelProtocol {
        protocol_type: bytes[2],
        payload: &bytes[header_len..],
    })
}

pub fn encode_channel_protocol(
    protocol_type: u8,
    reserved: u16,
    payload: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let total_len = CHANNEL_PROTOCOL_HEADER_LEN
        .checked_add(payload.len())
        .context("Xiaomi Channel protocol length overflow")?;
    let total_len = u16::try_from(total_len).context("Xiaomi Channel protocol is too large")?;
    let mut result = vec![0_u8; CHANNEL_PROTOCOL_HEADER_LEN];
    result[..2].copy_from_slice(&(CHANNEL_PROTOCOL_HEADER_LEN as u16).to_le_bytes());
    result[2] = protocol_type;
    result[3] = CHANNEL_PROTOCOL_HEADER_LEN as u8;
    result[4..6].copy_from_slice(&total_len.to_be_bytes());
    if reserved != 0 {
        result[6] = 0x12;
        result[7..9].copy_from_slice(&reserved.to_be_bytes());
    }
    result.extend_from_slice(payload);
    Ok(result)
}

/// 32-byte constant prefix used by `lyra::continuity::channel::ChannelHandler::GenUserSecretKey()`
/// (`libmicontinuity.so` at `0x232ccc` / `0x64d098`) when deriving `user_secret_key_` from
/// `client_random` (`RequestOfCreateProxyChannel.user_security_key`) and
/// `server_random` (`ResponseOfCreateProxyChannel.user_security_key`).
pub const PROXY_CHANNEL_SECRET_SALT: [u8; 32] = [
    0x5e, 0xd5, 0xa3, 0xf8, 0x36, 0xf6, 0xb5, 0x4f, 0x7b, 0x1e, 0xfa, 0xd0, 0x27, 0x14, 0xd5, 0x17,
    0x7b, 0x8a, 0x1f, 0x0f, 0x19, 0xe3, 0x69, 0xcc, 0x0b, 0xe8, 0xd9, 0x8b, 0xa6, 0x29, 0x73, 0x17,
];

/// Derives the 32-byte AES-256-GCM key (`user_secret_key_`) for a proxy channel:
/// `SHA-256(PROXY_CHANNEL_SECRET_SALT || client_random || server_random)`.
pub fn derive_proxy_channel_secret_key(client_random: &[u8; 32], server_random: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(PROXY_CHANNEL_SECRET_SALT);
    hasher.update(client_random);
    hasher.update(server_random);
    hasher.finalize().into()
}

/// Encodes a business payload into one or more `CHANNEL_PROTOCOL_EXTERNAL_DATA`
/// packets with unencrypted `FragmentUtils` (`0x1882`) framing, matching
/// `micont::channel::ChannelImpl::SendBytes` in `libmicontinuity_sdk.so`.
pub fn encode_proxy_channel_business_packets(
    server_channel_id: u32,
    _key: &[u8; 32],
    business_payload: &[u8],
) -> anyhow::Result<Vec<Vec<u8>>> {
    encode_proxy_channel_unencrypted_fragments(server_channel_id, 0x1882, business_payload, 900)
}

/// Encodes a pre-built TLV `ChannelFrame` (`Packet::FromFile`, `wrap_file_stream_data`,
/// `wrap_file_stream_state`) into `CHANNEL_PROTOCOL_EXTERNAL_DATA` packets with
/// unencrypted TLV `FragmentUtils` (`0x7882`) framing, matching `ChannelImpl::SendFile`
/// (`SendWithFragment(is_encrypt=0, is_tlv=1)`) in `libmicontinuity_sdk.so`.
pub fn encode_proxy_channel_raw_frame_packets(
    server_channel_id: u32,
    _key: &[u8; 32],
    channel_frame: &[u8],
) -> anyhow::Result<Vec<Vec<u8>>> {
    encode_proxy_channel_unencrypted_fragments(server_channel_id, 0x7882, channel_frame, 900)
}

fn encode_proxy_channel_unencrypted_fragments(
    server_channel_id: u32,
    flags: u16,
    payload: &[u8],
    max_chunk_len: usize,
) -> anyhow::Result<Vec<Vec<u8>>> {
    if payload.is_empty() || max_chunk_len == 0 {
        bail!("invalid Xiaomi proxy channel packet length");
    }
    let fragment_count = payload.len().div_ceil(max_chunk_len);
    if fragment_count > usize::from(u16::MAX) {
        bail!("Xiaomi proxy channel packet has too many fragments");
    }
    let frag_count_u16 = u16::try_from(fragment_count)?;
    let mut packets = Vec::with_capacity(fragment_count);
    for (index, chunk) in payload.chunks(max_chunk_len).enumerate() {
        let total_len = u16::try_from(CHANNEL_PACKET_HEADER_LEN + chunk.len())
            .context("Xiaomi proxy channel fragment is too large")?;
        let frag_index_u16 = u16::try_from(index)?;
        let mut channel_data = Vec::with_capacity(4 + usize::from(total_len));
        channel_data.extend_from_slice(&server_channel_id.to_be_bytes());
        channel_data.extend_from_slice(&flags.to_le_bytes());
        channel_data.extend_from_slice(&total_len.to_be_bytes());
        channel_data.extend_from_slice(&frag_index_u16.to_be_bytes());
        channel_data.extend_from_slice(&frag_count_u16.to_be_bytes());
        channel_data.extend_from_slice(chunk);
        packets.push(encode_channel_protocol(
            CHANNEL_PROTOCOL_EXTERNAL_DATA,
            0,
            &channel_data,
        )?);
    }
    Ok(packets)
}

/// Decodes the payload following the 4-byte channel ID inside a
/// `CHANNEL_PROTOCOL_EXTERNAL_DATA` frame (`FragmentUtils::Assemble` +
/// `TlvItem::Deserialize` / `unwrap_packet_bytes`).
pub fn decode_proxy_channel_business_packet(
    external_data_payload: &[u8],
    key: &[u8; 32],
) -> Option<Vec<u8>> {
    if let Ok(decoded) = decode_encrypted_fragment(external_data_payload, key) {
        if let Ok(inner) = unwrap_packet_bytes(&decoded.plaintext) {
            return Some(inner.to_vec());
        }
        return Some(decoded.plaintext);
    }
    // Unencrypted FragmentUtils header (flags 0x1882 / 0x3882, 8-byte header).
    if external_data_payload.len() >= CHANNEL_PACKET_HEADER_LEN {
        let flags = u16::from_le_bytes([external_data_payload[0], external_data_payload[1]]);
        let header_len = usize::from((flags >> 8) & 0x0f);
        let total_len = usize::from(u16::from_be_bytes([
            external_data_payload[2],
            external_data_payload[3],
        ]));
        if header_len == CHANNEL_PACKET_HEADER_LEN && total_len == external_data_payload.len() {
            let body = &external_data_payload[CHANNEL_PACKET_HEADER_LEN..];
            if let Ok(inner) = unwrap_packet_bytes(body) {
                return Some(inner.to_vec());
            }
            return Some(body.to_vec());
        }
    }
    if let Ok(inner) = unwrap_packet_bytes(external_data_payload) {
        return Some(inner.to_vec());
    }
    None
}

/// Only field 10 is needed here. Prost safely skips the remaining UserInfo
/// metadata fields without retaining package signatures or system data.
#[derive(Clone, PartialEq, Message)]
pub struct ChannelUserInfo {
    #[prost(uint32, tag = "1")]
    pub platform_type: u32,
    #[prost(string, tag = "2")]
    pub app_id: String,
    #[prost(string, tag = "3")]
    pub app_signature: String,
    #[prost(bytes = "vec", tag = "4")]
    pub sys_data_rtm: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    pub system_data: Vec<u8>,
    #[prost(uint32, tag = "6")]
    pub ver: u32,
    #[prost(bytes = "vec", tag = "10")]
    pub peer_port_request: Vec<u8>,
    #[prost(bytes = "vec", tag = "11")]
    pub proxy_channel_request: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RequestOfCreateProxyChannel {
    #[prost(uint32, tag = "1")]
    pub client_channel_id: u32,
    #[prost(uint32, tag = "2")]
    pub proxy_conn_type: u32,
    #[prost(uint32, tag = "3")]
    pub status: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub user_security_key: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResponseOfCreateProxyChannel {
    #[prost(uint32, tag = "1")]
    pub client_channel_id: u32,
    #[prost(uint32, tag = "2")]
    pub server_channel_id: u32,
    #[prost(uint32, tag = "4")]
    pub status: u32,
    #[prost(bytes = "vec", tag = "5")]
    pub user_security_key: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RequestOfPeerPort {
    #[prost(uint32, tag = "1")]
    pub(crate) client_channel_id: u32,
    #[prost(uint32, tag = "2")]
    pub(crate) field2_unknown: u32,
    #[prost(uint32, tag = "3")]
    pub(crate) field3_unknown: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub(crate) trans_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    pub(crate) user_security_key: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResponseOfPeerPort {
    #[prost(uint32, tag = "1")]
    pub client_channel_id: u32,
    #[prost(uint32, tag = "2")]
    pub server_channel_id: u32,
    #[prost(uint32, tag = "3")]
    pub port: u32,
    #[prost(uint32, tag = "4")]
    pub field4_unknown: u32,
    #[prost(uint32, tag = "5")]
    pub sdk_socket: u32,
    #[prost(uint32, tag = "6")]
    pub status: u32,
    #[prost(bytes = "vec", tag = "7")]
    pub user_security_key: Vec<u8>,
}

