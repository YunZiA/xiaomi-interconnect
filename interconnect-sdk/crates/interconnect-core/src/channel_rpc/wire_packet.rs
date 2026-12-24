//! 通用 Channel SDK 线路封装、加密分片和可靠流。

use super::*;

pub fn wrap_file_stream_data(
    packet_id: u32,
    offset: usize,
    data: &[u8],
) -> anyhow::Result<Vec<u8>> {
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

/// 严格校验文件流的初始接收许可：Packet type-2、包 ID 为 0、状态为 2、全流选择值 0xffff。
/// 普通业务消息或错误应答不能被当作文件数据的接收许可。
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

const MAX_NEGOTIATION_FRAME_LEN: usize = 4096;
const TLV_TYPE_INT32: u16 = 0x0003;
const TLV_TYPE_NODES: u16 = 0x0100;
const TLV_TYPE_ONEOF_NODES: u16 = 0x0101;

/// Socket 数据通道协商得到的有效参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedChannelSocket {
    /// 协商后的单分片总长度上限（含 8 字节分片头、12 字节 Nonce 与 16 字节 GCM Tag），
    /// 与原生 `micontinuity_sdk` 的 `min(peer_mtu, 0xff00)` 规则一致。
    pub mtu: u16,
    /// 响应使用的 `ChannelFrame` 根 choice（`4` 为 `ServerInfoFrame`，`0` 为旧版 `ClientInfoFrame` 回显）。
    pub response_choice: u16,
}

impl NegotiatedChannelSocket {
    /// 计算加密分片允许的最大明文字节数（`mtu - 36`）。
    pub fn max_fragment_plaintext_len(self) -> usize {
        usize::from(self.mtu).saturating_sub(CHANNEL_ENCRYPTED_OVERHEAD)
    }
}

/// 入站 Socket 数据通道协商请求解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedChannelRequest {
    /// 对端声明的通道协议版本（`tag 1`，缺省为 `0`）。
    pub version: u32,
    /// 协商后的单分片总长度上限（`min(client_mtu, 0xff00)`，对端未提供或为 `0` 时沿用 `0xff00`）。
    pub mtu: u16,
}

impl NegotiatedChannelRequest {
    /// 计算加密分片允许的最大明文字节数（`mtu - 36`）。
    pub fn max_fragment_plaintext_len(self) -> usize {
        usize::from(self.mtu).saturating_sub(CHANNEL_ENCRYPTED_OVERHEAD)
    }
}

/// 输出最多前 64 字节的十六进制摘要，用于协商失败排障；协商帧不含设备标识或密钥。
fn hex_preview(bytes: &[u8]) -> String {
    let preview = hex::encode(&bytes[..bytes.len().min(64)]);
    if bytes.len() > 64 {
        format!("{preview}...")
    } else {
        preview
    }
}

/// 校验 `ChannelFrame` 根 `ONEOF_NODES` 与内层 `NODES` 封装，返回 `(choice, 子 TLV 载荷)`。
fn decode_channel_frame_root(bytes: &[u8]) -> anyhow::Result<(u16, &[u8])> {
    if bytes.len() < 18 || bytes.len() > MAX_NEGOTIATION_FRAME_LEN {
        bail!("unexpected length {}", bytes.len());
    }
    let root_type = u16::from_be_bytes([bytes[0], bytes[1]]);
    let root_key = u16::from_be_bytes([bytes[2], bytes[3]]);
    let root_len = usize::try_from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]))?;
    if root_type != TLV_TYPE_ONEOF_NODES || root_key != 0xffff || root_len != bytes.len() - 8 {
        bail!(
            "invalid root ONEOF_NODES header (type=0x{root_type:04x}, key=0x{root_key:04x}, root_len={root_len})"
        );
    }
    let choice = u16::from_be_bytes([bytes[8], bytes[9]]);
    let node_type = u16::from_be_bytes([bytes[10], bytes[11]]);
    let node_key = u16::from_be_bytes([bytes[12], bytes[13]]);
    let node_len =
        usize::try_from(u32::from_be_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]))?;
    if node_type != TLV_TYPE_NODES || node_key != choice || node_len != bytes.len() - 18 {
        bail!(
            "invalid inner NODES header (choice={choice}, type=0x{node_type:04x}, key=0x{node_key:04x}, node_len={node_len})"
        );
    }
    Ok((choice, &bytes[18..]))
}

/// 逐项遍历 `NODES` 容器内的子 TLV，严格校验长度与边界，允许任意顺序并跳过未知扩展字段。
fn parse_tlv_children(
    body: &[u8],
    mut on_field: impl FnMut(u16, u16, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut offset = 0usize;
    while offset < body.len() {
        let header = body
            .get(offset..offset + 8)
            .context("truncated Xiaomi Channel TLV child header")?;
        let value_type = u16::from_be_bytes([header[0], header[1]]);
        let key = u16::from_be_bytes([header[2], header[3]]);
        let len = usize::try_from(u32::from_be_bytes([
            header[4], header[5], header[6], header[7],
        ]))?;
        let start = offset + 8;
        let end = start
            .checked_add(len)
            .context("Xiaomi Channel TLV child length overflow")?;
        let value = body
            .get(start..end)
            .context("truncated Xiaomi Channel TLV child value")?;
        on_field(value_type, key, value)?;
        offset = end;
    }
    Ok(())
}

fn parse_tlv_int32_value(val: &[u8], field_name: &str) -> anyhow::Result<u32> {
    if val.len() != 4 {
        bail!("invalid INT32 length {} for {field_name}", val.len());
    }
    Ok(u32::from_be_bytes([val[0], val[1], val[2], val[3]]))
}

/// 按原生 `micontinuity_sdk` 规则计算有效 MTU：缺省或 `0` 沿用 `0xff00`，否则取 `min(raw, 0xff00)`。
fn resolve_negotiated_mtu(peer_mtu: Option<u32>) -> anyhow::Result<u16> {
    match peer_mtu {
        None | Some(0) => Ok(DEFAULT_CHANNEL_MTU),
        Some(raw) => {
            let clamped = raw.min(u32::from(DEFAULT_CHANNEL_MTU)) as u16;
            if usize::from(clamped) <= CHANNEL_ENCRYPTED_OVERHEAD {
                bail!("invalid Xiaomi Channel negotiated MTU {raw}");
            }
            Ok(clamped)
        }
    }
}

/// 解析入站 `ClientInfoFrame`（`choice = 0`）协商请求并校验 `server_channel_id`。
pub fn parse_negotiation_request_info(
    bytes: &[u8],
    server_channel_id: u32,
) -> anyhow::Result<NegotiatedChannelRequest> {
    let (choice, body) = decode_channel_frame_root(bytes).map_err(|err| {
        anyhow::anyhow!(
            "invalid Xiaomi Channel socket negotiation request: {err} (len={}, expected_id={server_channel_id}, hex={})",
            bytes.len(),
            hex_preview(bytes)
        )
    })?;
    if choice != 0 {
        bail!(
            "invalid Xiaomi Channel socket negotiation request: unexpected choice={choice} (len={}, expected_id={server_channel_id}, hex={})",
            bytes.len(),
            hex_preview(bytes)
        );
    }
    let mut channel_id: Option<u32> = None;
    let mut version: Option<u32> = None;
    let mut peer_mtu: Option<u32> = None;
    parse_tlv_children(body, |value_type, key, val| {
        match key {
            0 => {
                if value_type != TLV_TYPE_INT32 {
                    bail!("unexpected TLV type 0x{value_type:04x} for channel_id");
                }
                if channel_id.is_some() {
                    bail!("duplicate channel_id TLV");
                }
                channel_id = Some(parse_tlv_int32_value(val, "channel_id")?);
            }
            1 => {
                if value_type != TLV_TYPE_INT32 {
                    bail!("unexpected TLV type 0x{value_type:04x} for version");
                }
                if version.is_some() {
                    bail!("duplicate version TLV");
                }
                version = Some(parse_tlv_int32_value(val, "version")?);
            }
            2 => {
                if value_type != TLV_TYPE_INT32 {
                    bail!("unexpected TLV type 0x{value_type:04x} for mtu");
                }
                if peer_mtu.is_some() {
                    bail!("duplicate mtu TLV");
                }
                peer_mtu = Some(parse_tlv_int32_value(val, "mtu")?);
            }
            _ => {}
        }
        Ok(())
    })
    .map_err(|err| {
        anyhow::anyhow!(
            "invalid Xiaomi Channel socket negotiation request: {err} (len={}, expected_id={server_channel_id}, hex={})",
            bytes.len(),
            hex_preview(bytes)
        )
    })?;
    let Some(actual_id) = channel_id else {
        bail!(
            "invalid Xiaomi Channel socket negotiation request: missing channel_id (len={}, expected_id={server_channel_id}, hex={})",
            bytes.len(),
            hex_preview(bytes)
        );
    };
    if actual_id != server_channel_id {
        bail!(
            "Xiaomi Channel socket negotiation id mismatch: expected {server_channel_id}, got {actual_id}"
        );
    }
    let mtu = resolve_negotiated_mtu(peer_mtu)?;
    Ok(NegotiatedChannelRequest {
        version: version.unwrap_or(0),
        mtu,
    })
}

pub fn parse_negotiation_request(bytes: &[u8], server_channel_id: u32) -> anyhow::Result<()> {
    parse_negotiation_request_info(bytes, server_channel_id).map(|_| ())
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

/// 构造指定 MTU 的 `ServerInfoFrame`（`choice = 4`）协商响应。
pub fn build_negotiation_response_with_mtu(server_channel_id: u32, mtu: u16) -> Vec<u8> {
    let mut result = vec![
        0x01, 0x01, 0xff, 0xff, 0, 0, 0, 0x22, 0, 0x04, 0x01, 0, 0, 0x04, 0, 0, 0, 0x18, 0, 0x03,
        0, 0, 0, 0, 0, 0x04,
    ];
    result.extend_from_slice(&server_channel_id.to_be_bytes());
    append_tlv_u32(&mut result, 1, u32::from(mtu));
    result
}

pub fn build_negotiation_response(server_channel_id: u32) -> Vec<u8> {
    build_negotiation_response_with_mtu(server_channel_id, DEFAULT_CHANNEL_MTU)
}

/// 解析出站协商响应，对齐原生 `ClientChannelListener::OnDataReceived`：
/// 接受 `choice = 4`（`ServerInfoFrame`）与 `choice = 0`（旧版 `ClientInfoFrame` 回显），
/// 严格校验 `channel_id` 与 TLV 结构，跳过未知扩展 tag，并计算有效协商 MTU。
pub fn parse_negotiation_response_info(
    bytes: &[u8],
    server_channel_id: u32,
) -> anyhow::Result<NegotiatedChannelSocket> {
    let (choice, body) = decode_channel_frame_root(bytes).map_err(|err| {
        anyhow::anyhow!(
            "invalid Xiaomi Channel socket negotiation response: {err} (len={}, expected_id={server_channel_id}, hex={})",
            bytes.len(),
            hex_preview(bytes)
        )
    })?;
    match choice {
        4 => {
            let mut channel_id: Option<u32> = None;
            let mut peer_mtu: Option<u32> = None;
            parse_tlv_children(body, |value_type, key, val| {
                match key {
                    0 => {
                        if value_type != TLV_TYPE_INT32 {
                            bail!("unexpected TLV type 0x{value_type:04x} for channel_id");
                        }
                        if channel_id.is_some() {
                            bail!("duplicate channel_id TLV");
                        }
                        channel_id = Some(parse_tlv_int32_value(val, "channel_id")?);
                    }
                    1 => {
                        if value_type != TLV_TYPE_INT32 {
                            bail!("unexpected TLV type 0x{value_type:04x} for mtu");
                        }
                        if peer_mtu.is_some() {
                            bail!("duplicate mtu TLV");
                        }
                        peer_mtu = Some(parse_tlv_int32_value(val, "mtu")?);
                    }
                    _ => {}
                }
                Ok(())
            })
            .map_err(|err| {
                anyhow::anyhow!(
                    "invalid Xiaomi Channel socket negotiation response: {err} (choice=4, len={}, expected_id={server_channel_id}, hex={})",
                    bytes.len(),
                    hex_preview(bytes)
                )
            })?;
            let Some(actual_id) = channel_id else {
                bail!(
                    "invalid Xiaomi Channel socket negotiation response: missing channel_id (choice=4, len={}, expected_id={server_channel_id}, hex={})",
                    bytes.len(),
                    hex_preview(bytes)
                );
            };
            if actual_id != server_channel_id {
                bail!(
                    "Xiaomi Channel socket negotiation id mismatch: expected {server_channel_id}, got {actual_id}"
                );
            }
            let mtu = resolve_negotiated_mtu(peer_mtu)?;
            Ok(NegotiatedChannelSocket {
                mtu,
                response_choice: 4,
            })
        }
        0 => {
            let mut channel_id: Option<u32> = None;
            let mut version: Option<u32> = None;
            let mut peer_mtu: Option<u32> = None;
            parse_tlv_children(body, |value_type, key, val| {
                match key {
                    0 => {
                        if value_type != TLV_TYPE_INT32 {
                            bail!("unexpected TLV type 0x{value_type:04x} for channel_id");
                        }
                        if channel_id.is_some() {
                            bail!("duplicate channel_id TLV");
                        }
                        channel_id = Some(parse_tlv_int32_value(val, "channel_id")?);
                    }
                    1 => {
                        if value_type != TLV_TYPE_INT32 {
                            bail!("unexpected TLV type 0x{value_type:04x} for version");
                        }
                        if version.is_some() {
                            bail!("duplicate version TLV");
                        }
                        version = Some(parse_tlv_int32_value(val, "version")?);
                    }
                    2 => {
                        if value_type != TLV_TYPE_INT32 {
                            bail!("unexpected TLV type 0x{value_type:04x} for mtu");
                        }
                        if peer_mtu.is_some() {
                            bail!("duplicate mtu TLV");
                        }
                        peer_mtu = Some(parse_tlv_int32_value(val, "mtu")?);
                    }
                    _ => {}
                }
                Ok(())
            })
            .map_err(|err| {
                anyhow::anyhow!(
                    "invalid Xiaomi Channel socket negotiation response: {err} (choice=0, len={}, expected_id={server_channel_id}, hex={})",
                    bytes.len(),
                    hex_preview(bytes)
                )
            })?;
            let Some(actual_id) = channel_id else {
                bail!(
                    "invalid Xiaomi Channel socket negotiation response: missing channel_id (choice=0, len={}, expected_id={server_channel_id}, hex={})",
                    bytes.len(),
                    hex_preview(bytes)
                );
            };
            if actual_id != server_channel_id {
                bail!(
                    "Xiaomi Channel socket negotiation id mismatch: expected {server_channel_id}, got {actual_id}"
                );
            }
            let _ = version;
            let mtu = resolve_negotiated_mtu(peer_mtu)?;
            Ok(NegotiatedChannelSocket {
                mtu,
                response_choice: 0,
            })
        }
        other => {
            bail!(
                "invalid Xiaomi Channel socket negotiation response: unexpected choice={other} (len={}, expected_id={server_channel_id}, hex={})",
                bytes.len(),
                hex_preview(bytes)
            );
        }
    }
}

pub fn parse_negotiation_response(bytes: &[u8], server_channel_id: u32) -> anyhow::Result<()> {
    parse_negotiation_response_info(bytes, server_channel_id).map(|_| ())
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

/// 小米 Channel SDK 4.1 的 `Packet::FromFile` TLV。只携带流元数据，接收方许可之后才发送有流控的数据包。
pub fn wrap_packet_file_metadata(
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
    // 根选择项 PacketType::FILE（2）。
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&0x0100_u16.to_be_bytes());
    result.extend_from_slice(&FILE_PACKET_TYPE.to_be_bytes());
    result.extend_from_slice(&u32::try_from(file_node_len)?.to_be_bytes());
    // 包 ID 和 Channel SDK 安全标志。
    append_tlv_u32(&mut result, 0, 0);
    append_tlv_u32(&mut result, 1, FILE_PACKET_SECURITY_ENABLED);
    // 文件载荷选择项 0。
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

/// 编码带显式关联标签（字段 3）的 `Packet::FromFile` 元数据。
pub fn wrap_packet_file_metadata_with_tag(
    content_len: usize,
    content_type: &str,
    file_name: &str,
    tag: &str,
) -> anyhow::Result<Vec<u8>> {
    if content_len == 0 || (content_len as u64) > MAX_STREAM_FILE_LEN {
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

pub fn append_tlv_u32(bytes: &mut Vec<u8>, key: u16, value: u32) {
    bytes.extend_from_slice(&3_u16.to_be_bytes());
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&4_u32.to_be_bytes());
    bytes.extend_from_slice(&value.to_be_bytes());
}

pub fn append_tlv_u64(bytes: &mut Vec<u8>, key: u16, value: u64) {
    bytes.extend_from_slice(&4_u16.to_be_bytes());
    bytes.extend_from_slice(&key.to_be_bytes());
    bytes.extend_from_slice(&8_u32.to_be_bytes());
    bytes.extend_from_slice(&value.to_be_bytes());
}

pub fn append_tlv_bytes(bytes: &mut Vec<u8>, key: u16, value: &[u8]) -> anyhow::Result<()> {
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

pub struct ReceivedFileMetadata {
    pub packet_id: u32,
    pub content_len: usize,
    pub content_type: String,
}

/// 固定 TLV 元数据字段。长度哨兵、字符串编码与关联标签语义由具体业务决定。
pub struct FilePacketFields<'a> {
    pub packet_id: u32,
    pub raw_content_len: u64,
    pub content_type: &'a [u8],
    pub file_name: &'a [u8],
    pub tag: &'a [u8],
}

/// 严格校验公共文件元数据 TLV 树、加密标记及字段边界，不放宽任何业务流长度限制。
pub fn decode_file_packet_fields(bytes: &[u8], max_tag_len: usize) -> anyhow::Result<FilePacketFields<'_>> {
    if bytes.len() < 80 || bytes.len() > (100usize + 255 + 1024).saturating_add(max_tag_len) {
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

    let raw_content_len = parse_tlv_u64(bytes, &mut offset, 0)?;
    let content_type = parse_tlv_bytes(bytes, &mut offset, 1, 255)?;
    let file_name = parse_tlv_bytes(bytes, &mut offset, 2, 1024)?;
    let tag = parse_tlv_bytes(bytes, &mut offset, 3, max_tag_len)?;
    if offset != bytes.len() {
        bail!("invalid Xiaomi Channel trailing file metadata");
    }
    Ok(FilePacketFields { packet_id, raw_content_len, content_type, file_name, tag })
}

/// 普通 Channel 文件流仅接受已知且非空的长度、UTF-8 字符串与空关联标签。
pub fn parse_packet_file_metadata(bytes: &[u8]) -> anyhow::Result<ReceivedFileMetadata> {
    if bytes.len() < 100 { bail!("invalid Xiaomi Channel Packet::FromFile length"); }
    let fields = decode_file_packet_fields(bytes, 0)?;
    let content_len = usize::try_from(fields.raw_content_len)?;
    if content_len == 0 || content_len > MAX_CHANNEL_FILE_LEN {
        bail!("invalid Xiaomi Channel file content length");
    }
    let content_type = String::from_utf8(fields.content_type.to_vec())
        .context("Xiaomi Channel file content type is not UTF-8")?;
    let _file_name = std::str::from_utf8(fields.file_name)
        .context("Xiaomi Channel file name is not UTF-8")?;
    if !fields.tag.is_empty() {
        bail!("invalid Xiaomi Channel trailing file metadata");
    }
    Ok(ReceivedFileMetadata {
        packet_id: fields.packet_id,
        content_len,
        content_type,
    })
}

pub fn receive_file_stream(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
) -> anyhow::Result<Vec<u8>> {
    receive_file_stream_with_progress(session, key, packet_id, expected_len, |_, _| true)
}

/// 接收 Channel 文件流到有上界的内存缓冲并按块回报进度。
///
/// `on_progress` 返回 `false` 时立即中止接收并返回用户取消错误。
pub fn receive_file_stream_with_progress<F>(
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
pub fn receive_file_stream_to_writer<W, F>(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
    writer: &mut W,
    on_progress: F,
) -> anyhow::Result<usize>
where
    W: Write,
    F: FnMut(usize, usize) -> bool,
{
    receive_file_stream_to_writer_with_timeout(session, key, packet_id, expected_len, writer, BUSINESS_PACKET_TIMEOUT, on_progress)
}

pub(super) fn receive_file_stream_to_writer_with_timeout<W, F>(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    packet_id: u32,
    expected_len: usize,
    writer: &mut W,
    idle_timeout: Duration,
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
            return Err(ChannelStreamCancelled.into());
        }
        let frame = receive_encrypted_business_packet_with_cipher_while(
            session,
            &cipher,
            None,
            idle_timeout,
            || on_progress(written_len, expected_len),
        )?;
        if frame == terminal_state {
            if written_len != expected_len {
                bail!("Xiaomi Channel file stream completed before all bytes arrived");
            }
            writer
                .flush()
                .context("flush Xiaomi Channel received file stream")?;
            if !on_progress(written_len, expected_len) {
                return Err(ChannelStreamCancelled.into());
            }
            send_encrypted_packet_with_cipher(session, &cipher, &terminal_state)?;
            if !session.wait_send_below_while(0, CHANNEL_FILE_BLOCK_TIMEOUT.min(idle_timeout), || on_progress(written_len, expected_len))? {
                return Err(ChannelStreamCancelled.into());
            }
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
                if !on_progress(written_len, expected_len) {
                    return Err(ChannelStreamCancelled.into());
                }
                send_encrypted_packet_with_cipher(session, &cipher, &terminal_state)?;
                if !session.wait_send_below_while(0, CHANNEL_FILE_BLOCK_TIMEOUT.min(idle_timeout), || on_progress(written_len, expected_len))? {
                    return Err(ChannelStreamCancelled.into());
                }
                let _ = on_progress(written_len, expected_len);
                return Ok(written_len);
            }
            if written_len != 0 || (block.offset != 0 && block.offset != expected_len) {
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
        if new_len > expected_len || (new_len as u64) > MAX_STREAM_FILE_LEN {
            bail!("Xiaomi Channel file stream exceeds advertised size");
        }
        writer
            .write_all(block.data)
            .context("write Xiaomi Channel file stream chunk")?;
        written_len = new_len;
        let _ = on_progress(written_len, expected_len);
    }
}

pub struct ReceivedFileBlock<'a> {
    pub packet_id: u32,
    pub offset: usize,
    pub data: &'a [u8],
}

pub fn parse_file_stream_data(bytes: &[u8]) -> anyhow::Result<ReceivedFileBlock<'_>> {
    if bytes.len() < 66 || bytes.len() > 66 + CHANNEL_FILE_DATA_CHUNK_LEN {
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

pub fn parse_tlv_u32(bytes: &[u8], offset: &mut usize, key: u16) -> anyhow::Result<u32> {
    let value = parse_tlv(bytes, offset, 3, key, 4, 4)?;
    Ok(u32::from_be_bytes(value.try_into().unwrap()))
}

pub fn parse_tlv_u64(bytes: &[u8], offset: &mut usize, key: u16) -> anyhow::Result<u64> {
    let value = parse_tlv(bytes, offset, 4, key, 8, 8)?;
    Ok(u64::from_be_bytes(value.try_into().unwrap()))
}

pub fn parse_tlv_bytes<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    key: u16,
    max_len: usize,
) -> anyhow::Result<&'a [u8]> {
    parse_tlv(bytes, offset, 5, key, 0, max_len)
}

pub fn parse_tlv<'a>(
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

pub fn decode_encrypted_fragment(bytes: &[u8], key: &[u8; 32]) -> anyhow::Result<DecodedFragment> {
    let cipher = new_channel_cipher(key);
    decode_encrypted_fragment_with_cipher(bytes, &cipher)
}

pub fn decode_encrypted_fragment_with_cipher(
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
                .encrypt(
                    &Nonce::try_from(&nonce[..]).expect("12-byte AES-GCM nonce"),
                    chunk,
                )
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

pub fn send_encrypted_packet_with_cipher(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    plaintext: &[u8],
) -> anyhow::Result<()> {
    send_encrypted_packet_with_cipher_and_mtu(
        session,
        cipher,
        plaintext,
        CHANNEL_FRAGMENT_PLAINTEXT_LEN,
    )
}

/// 按协商后的单分片明文上限切分、加密并发送完整业务帧。
pub fn send_encrypted_packet_with_cipher_and_mtu(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    plaintext: &[u8],
    max_plaintext_len: usize,
) -> anyhow::Result<()> {
    for fragment in encode_encrypted_fragments_with_cipher(plaintext, cipher, max_plaintext_len)? {
        session.send_message(&fragment)?;
    }
    Ok(())
}

/// 使用密钥按指定单分片明文上限加密发送业务帧。
pub fn send_encrypted_packet_with_mtu(
    session: &mut XiaomiKcpSession,
    key: &[u8; 32],
    plaintext: &[u8],
    max_plaintext_len: usize,
) -> anyhow::Result<()> {
    let cipher = new_channel_cipher(key);
    send_encrypted_packet_with_cipher_and_mtu(session, &cipher, plaintext, max_plaintext_len)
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
    receive_encrypted_business_packet_with_reader(cipher, fallback_cipher, timeout, |wait| session.receive_message(wait))
}

/// 取消轮询与完整分片重组复用同一读取逻辑，避免短轮询超时后丢掉已接收的部分消息。
pub fn receive_encrypted_business_packet_with_cipher_while(
    session: &mut XiaomiKcpSession,
    cipher: &Aes256Gcm,
    fallback_cipher: Option<&Aes256Gcm>,
    timeout: Duration,
    mut alive: impl FnMut() -> bool,
) -> anyhow::Result<Vec<u8>> {
    receive_encrypted_business_packet_with_reader(cipher, fallback_cipher, timeout, |wait| {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if !alive() {
                return Err(ChannelStreamCancelled.into());
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for a Xiaomi KCP message");
            }
            match session.receive_message(remaining.min(Duration::from_millis(50))) {
                Ok(message) => {
                    if !alive() { return Err(ChannelStreamCancelled.into()); }
                    return Ok(message);
                }
                Err(error) if is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    })
}

fn receive_encrypted_business_packet_with_reader(
    cipher: &Aes256Gcm,
    fallback_cipher: Option<&Aes256Gcm>,
    timeout: Duration,
    mut receive: impl FnMut(Duration) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    tracing::trace!("receive_encrypted_business_packet: waiting for fragment...");
    let msg = receive(timeout)?;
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
        let raw_frag = receive(timeout.max(Duration::from_millis(500)))?;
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

pub struct DecodedFragment {
    pub index: usize,
    pub count: usize,
    pub plaintext: Vec<u8>,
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

/// `lyra::continuity::channel::ChannelHandler::GenUserSecretKey()` 使用的 32 字节前缀
/// （`libmicontinuity.so`：0x232ccc / 0x64d098），参与客户端与服务端随机值的通道密钥派生。
pub const PROXY_CHANNEL_SECRET_SALT: [u8; 32] = [
    0x5e, 0xd5, 0xa3, 0xf8, 0x36, 0xf6, 0xb5, 0x4f, 0x7b, 0x1e, 0xfa, 0xd0, 0x27, 0x14, 0xd5, 0x17,
    0x7b, 0x8a, 0x1f, 0x0f, 0x19, 0xe3, 0x69, 0xcc, 0x0b, 0xe8, 0xd9, 0x8b, 0xa6, 0x29, 0x73, 0x17,
];

/// 派生代理通道的 32 字节 AES-256-GCM 密钥：`SHA-256(PROXY_CHANNEL_SECRET_SALT || client_random || server_random)`。
pub fn derive_proxy_channel_secret_key(client_random: &[u8; 32], server_random: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(PROXY_CHANNEL_SECRET_SALT);
    hasher.update(client_random);
    hasher.update(server_random);
    hasher.finalize().into()
}

/// 将应用载荷封装为 `CHANNEL_PROTOCOL_EXTERNAL_DATA`；使用 `libmicontinuity_sdk.so`
/// 的 `micont::channel::ChannelImpl::SendBytes` 所用 0x1882 分片格式。
pub fn encode_proxy_channel_business_packets(
    server_channel_id: u32,
    _key: &[u8; 32],
    business_payload: &[u8],
) -> anyhow::Result<Vec<Vec<u8>>> {
    encode_proxy_channel_unencrypted_fragments(server_channel_id, 0x1882, business_payload, 900)
}

/// 将已有 TLV ChannelFrame 封装成外部数据包；遵循 `ChannelImpl::SendFile` 采用的 0x7882 分片格式。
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

/// 解码外部数据帧四字节通道 ID 后的载荷。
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
    // 未加密 FragmentUtils 帧头（标志 0x1882 / 0x3882，长度 8 字节）。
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

/// 通道协商使用 UserInfo 的端口请求与代理请求字段；其余字段保持线路兼容。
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
pub struct RequestOfPeerPort {
    #[prost(uint32, tag = "1")]
    pub client_channel_id: u32,
    #[prost(uint32, tag = "2")]
    pub field2_unknown: u32,
    #[prost(uint32, tag = "3")]
    pub field3_unknown: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub trans_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    pub user_security_key: Vec<u8>,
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
