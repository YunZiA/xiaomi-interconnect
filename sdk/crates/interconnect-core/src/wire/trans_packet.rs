//! 小米 NetBus `TransPackMesh` 帧编解码。
//!
//! `MiplayTransportSession` 在小米 KCP 分支之上承载字节流，但并非直接放入 MiConnect protobuf：
//! `TransPackMesh::EncodeData` 会在交由 Miplay 调度器前拼接 4 字节紧凑传输头。
//!
//! 当前原生编码器将首个 16 位字构造为 `0x0401`，并在 bits 3..7 嵌入 5 位 `TransDataType`；
//! 在小端序 Android 平台上的字节布局如下：
//!
//! ```text
//! byte 0: bits 0..2 = 协议标记/版本 1
//!         bits 3..7 = TransDataType (0..31)
//! byte 1: 低 4 位 = 头部长度（无扩展形式固定为 4）
//! bytes 2..3: 帧总长，大端无符号 16 位整数
//! bytes 4..: 载荷
//! ```
//!
//! 原生 `DecodeData` 支持缓冲半包或多帧粘连；本项目以消息模式使用 KCP，因此本模块
//! 严格要求每次输入恰好为一个完整 TransPack 帧并拒绝尾随字节。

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
    /// 固定 4 字节头与载荷之间的可选扩展字节。
    /// 当前小米编码器不发出扩展头，但 byte 1 低 4 位允许头长大于 4。
    pub header_extension: &'a [u8],
    pub payload: &'a [u8],
}

/// 编码与小米当前 `TransPackMesh::EncodeData` 一致的无扩展帧。
pub fn encode_trans_packet(data_type: u8, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data_type > TRANS_PACKET_MAX_DATA_TYPE {
        bail!("Xiaomi TransPack data type {data_type} exceeds the five-bit wire field");
    }
    if payload.is_empty() {
        // 原生 OnDecodeData 要求总长至少 5 字节；拒绝空载荷避免发出对端必然丢弃的包。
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

/// 解码单个完整的小米 `TransPackMesh` 帧。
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

    // 原生 OnDecodeData 仅掩码取低 4 位；EncodeData 中高 4 位目前恒为 0 且语义未知，
    // 为防误放行未还原标志位，此处按失效关闭策略拒绝非零高 4 位。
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

