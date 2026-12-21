//! 小米 NetBus 逻辑通道的线路编解码及加密封套。
//!
//! 本模块衔接三项已确认的原生操作：
//!
//! * 协议帧为规范编码的 `LogiConnInnerFrame` protobuf 消息；
//! * `Request`、`Response`、`ResponseAck` 与 `Upgrade` 在存在 D2D 密钥时以 AES-256-GCM 加密，
//!   而 `SyncInfo`/`AuthHandshake` 等引导/断开帧保持明文；
//! * 已连接应用载荷先加密，再包裹 type-4 `payload` 目标字节前缀或 type-5 `payload-v2`
//!   目标加加密标记前缀。
//!
//! 本模块刻意不负责建立物理连接或判定逻辑连接何时完成认证（此类状态迁移归属连接状态机）。
//! 已连接载荷接口要求传入 D2D 密钥，防止调用方误将剪贴板数据发往未认证通道。

use anyhow::{anyhow, bail};

use crate::auth::d2d_cipher::DirectionalD2dKeys;
use super::netbus_frame::{
    build_miconnect_logical_frame, decode_logi_conn_inner_frame,
    decode_phys_reuse_payload, decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame,
    encode_phys_reuse_payload, encode_phys_reuse_payload_v2, LogiConnFrame, LogiConnInnerFrame,
    LogiConnInnerType,
};



/// 已确认的小米 `PayloadUtils` 模块标识符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PayloadModule {
    Networking = 0,
    MessageCenter = 1,
}

impl TryFrom<u8> for PayloadModule {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Networking),
            1 => Ok(Self::MessageCenter),
            _ => anyhow::bail!("unsupported Xiaomi payload module {value}"),
        }
    }
}

/// 载荷正文前的 1 字节模块头长度。
pub const PAYLOAD_HEADER_LEN: usize = 1;

/// 安全上限：拒绝超过 1 MiB 的载荷正文。
pub const MAX_MODULE_PAYLOAD_LEN: usize = 1024 * 1024;

/// 编码 `[module: u8][body: bytes]` 载荷；若 `body` 超出 [`MAX_MODULE_PAYLOAD_LEN`] 则返回错误。
pub fn encode_module_payload(module: u8, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    if body.len() > MAX_MODULE_PAYLOAD_LEN {
        anyhow::bail!(
            "Xiaomi module payload body too large: {} bytes (max {})",
            body.len(),
            MAX_MODULE_PAYLOAD_LEN
        );
    }
    let mut out = Vec::with_capacity(PAYLOAD_HEADER_LEN + body.len());
    out.push(module);
    out.extend_from_slice(body);
    Ok(out)
}

/// 解码 `[module: u8][body: bytes]` 载荷，返回 `(module, body_slice)`（切片借自 `bytes`）。
/// 若 `bytes` 为空或仅含模块字节而无正文则返回错误。
pub fn decode_module_payload(bytes: &[u8]) -> anyhow::Result<(u8, &[u8])> {
    let (&module, body) = bytes
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty Xiaomi module payload"))?;
    if body.is_empty() {
        anyhow::bail!("Xiaomi module body is empty");
    }
    Ok((module, body))
}

/// 使用已确认的小米模块标识编码载荷。
pub fn encode_typed_module_payload(module: PayloadModule, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    encode_module_payload(module as u8, body)
}

/// 解码载荷并拒绝未经验证的模块标识。
pub fn decode_typed_module_payload(bytes: &[u8]) -> anyhow::Result<(PayloadModule, &[u8])> {
    let (module, body) = decode_module_payload(bytes)?;
    Ok((PayloadModule::try_from(module)?, body))
}

/// 规范编码的协议字节及其对应的 `LogiConnFrame.encrypt` 标记位。
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedLogicalProtocol {
    pub encrypted: bool,
    pub data: Vec<u8>,
}

/// 按小米原生加密规则编码单条逻辑协议内部帧。
///
/// 仅当 `keys` 可用时才对需要加密的帧类型（`Request`/`Response`/`ResponseAck`/`Upgrade`）加密，
/// 以保留在首次 DeviceAuth 产出 D2D 密钥前发送明文引导帧的原生行为。
pub fn encode_protocol_frame(
    frame: &LogiConnInnerFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<EncodedLogicalProtocol> {
    let plaintext = encode_logi_conn_inner_frame(frame)?;
    let frame_type = inner_type(frame)?;
    if frame_type.needs_d2d_encryption() {
        if let Some(keys) = keys {
            return Ok(EncodedLogicalProtocol {
                encrypted: true,
                data: keys.seal_outbound(&plaintext)?,
            });
        }
    }

    Ok(EncodedLogicalProtocol {
        encrypted: false,
        data: plaintext,
    })
}

/// 解码 `LogiConnFrame.data` 并强制校验其加密标记。
///
/// 安装 D2D 密钥后，若收到原生发送端必须加密的帧类型却呈明文，则视为降级攻击并拒绝；
/// 反之，原生始终明文发送的帧类型（如 `SyncInfo`/`AuthHandshake`）若标为已加密也会被拒绝。
pub fn decode_protocol_frame(
    encrypted: bool,
    data: &[u8],
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<LogiConnInnerFrame> {
    let plaintext = if encrypted {
        let keys =
            keys.ok_or_else(|| anyhow!("encrypted Xiaomi logical protocol frame has no D2D key"))?;
        keys.open_inbound(data)?
    } else {
        data.to_vec()
    };

    let frame = decode_logi_conn_inner_frame(&plaintext)?;
    let frame_type = inner_type(&frame)?;
    if encrypted
        && !frame_type.needs_d2d_encryption()
        && !matches!(
            frame_type,
            LogiConnInnerType::Disconnect
                | LogiConnInnerType::Upgrade
                | LogiConnInnerType::ClientIntroduction
                | LogiConnInnerType::ClientIntroductionAck
        )
    {
        bail!("Xiaomi logical frame type {frame_type:?} must not use D2D encryption");
    }
    if !encrypted && keys.is_some() && frame_type.needs_d2d_encryption() {
        bail!(
            "plaintext Xiaomi logical frame type {frame_type:?} rejected after D2D key installation"
        );
    }
    Ok(frame)
}

/// 将单条协议帧完整编码为 type-2 `MiConnectFrame` protobuf 封套。
pub fn encode_protocol_miconnect_frame(
    local_id: u8,
    remote_id: u8,
    logi_conn_id: u32,
    frame: &LogiConnInnerFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<Vec<u8>> {
    let encoded = encode_protocol_frame(frame, keys)?;
    build_miconnect_logical_frame(
        local_id,
        remote_id,
        logi_conn_id,
        encoded.encrypted,
        &encoded.data,
    )
}

/// 为完整 MiConnect 逻辑协议帧附加 TransPacket 类型头；保持调用者所选择的加密状态。
pub fn encode_logical_transport_packet(
    local_id: u8,
    peer_id: u8,
    connection_id: u32,
    frame: &LogiConnInnerFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<Vec<u8>> {
    let outer = encode_protocol_miconnect_frame(local_id, peer_id, connection_id, frame, keys)?;
    super::trans_packet::encode_trans_packet(super::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
}


/// 解码单条已路由的 protobuf 逻辑帧。
pub fn decode_protocol_logical_frame(
    logical: &LogiConnFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<LogiConnInnerFrame> {
    decode_protocol_frame(logical.encrypt, &logical.data, keys)
}

/// 加密已认证的应用载荷并附加 type-4 物理复用 1 字节目标前缀。
pub fn encode_connected_payload(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let encrypted = keys.seal_outbound(logical_payload)?;
    encode_phys_reuse_payload(destination_local_id, &encrypted)
}

/// 剥离 type-4 目标前缀、认证解密应用载荷并返回 `(destination_local_id, plaintext)`。
pub fn decode_connected_payload(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted) = decode_phys_reuse_payload(bytes)?;
    let plaintext = keys.open_inbound(encrypted)?;
    Ok((destination_local_id, plaintext))
}

/// 使用小米原生 type-5（`payload-v2`）封套加密任意已认证应用载荷。
///
/// 本底层辅助函数始终设置加密标记；感知模块的上层通常应调用
/// [`encode_connected_module_payload_v2`]，因为原生 Networking 控制面使用标记 `0`，
/// 而 MessageCenter 内容使用带 D2D 加密的标记 `1`。
pub fn encode_connected_payload_v2(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let encrypted = keys.seal_outbound(logical_payload)?;
    encode_phys_reuse_payload_v2(destination_local_id, true, &encrypted)
}

/// 按本客户端的原生出站安全策略编码带类型的小米模块载荷。
///
/// Networking 的设备/AdvKey 同步在已认证逻辑路由上以 `payload-v2` 标记 `0` 发送；
/// 出站 MessageCenter 内容（含 `universalClipboard`）则使用 D2D 加密及标记 `1`。
pub fn encode_connected_module_payload_v2(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let (module, _) = decode_typed_module_payload(logical_payload)?;
    match module {
        PayloadModule::Networking => {
            encode_phys_reuse_payload_v2(destination_local_id, false, logical_payload)
        }
        PayloadModule::MessageCenter => {
            encode_connected_payload_v2(destination_local_id, logical_payload, keys)
        }
    }
}

/// 解码 type-5（`payload-v2`）应用载荷。
///
/// 加密标记表示当前单帧载荷是否经 D2D 保护，而非模块级固定不变量：当前 HyperOS 在已通过
/// 同账号认证的逻辑路由上既可能以标记 `0` 发送 Networking 与 MessageCenter 流量，也可能以
/// 标记 `1` 发送 MessageCenter。加密帧在此认证解密，明文帧仍须通过模块前缀与调用方的规范解码校验。
pub fn decode_connected_payload_v2(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted, user_data) = decode_phys_reuse_payload_v2(bytes)?;
    let plaintext = if encrypted {
        keys.open_inbound(user_data)?
    } else {
        // 先校验模块前缀再放行明文越过本传输边界；逻辑连接本身已完成同账号 DeviceAuth，
        // 随后由各模块解析器执行更严格的 protobuf/规范编码校验。
        let _ = decode_typed_module_payload(user_data)?;
        user_data.to_vec()
    };
    Ok((destination_local_id, plaintext))
}

/// 解码属于已认证原始业务路由（如 `pcmanager:universalClipboard`）的 type-5 载荷。
///
/// 与 MessageCenter 和 Networking 不同，小米 Channel API 直接承载业务 protobuf，不含
/// `PayloadModule` 前缀。调用方须先将目标 ID 绑定至已认证专用逻辑路由，再使用该路由的
/// 规范业务协议解析器校验返回字节。
pub fn decode_connected_raw_payload_v2(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted, user_data) = decode_phys_reuse_payload_v2(bytes)?;
    let plaintext = if encrypted {
        keys.open_inbound(user_data)?
    } else {
        user_data.to_vec()
    };
    Ok((destination_local_id, plaintext))
}

fn inner_type(frame: &LogiConnInnerFrame) -> anyhow::Result<LogiConnInnerType> {
    LogiConnInnerType::try_from(frame.frame_type).map_err(|_| {
        anyhow!(
            "unsupported Xiaomi logical inner frame type {}",
            frame.frame_type
        )
    })
}

