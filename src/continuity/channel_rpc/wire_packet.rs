//! 各业务的兼容响应与流结束规则；公共通道线路原语统一由 SDK 提供。

use super::*;

pub(crate) fn send_channel_message(
    stream: &mut EncryptedChannelStream<'_>,
    message: &ChannelMessage,
) -> anyhow::Result<()> {
    stream.send_control_packet(&wrap_packet_bytes(&message.encode_to_vec())?)
}

pub(crate) fn receive_channel_message(
    stream: &mut EncryptedChannelStream<'_>,
    alive: impl FnMut() -> bool,
) -> anyhow::Result<ChannelMessage> {
    let packet = stream.receive_packet_while(BUSINESS_PACKET_TIMEOUT, alive)?;
    let payload = unwrap_packet_bytes(&packet)?;
    let message = ChannelMessage::decode(payload)
        .context("decode Xiaomi universalClipboard business response")?;
    // 对端编码保留 prost 重编码会省略的未知/默认字段。已认证数据包由业务按类型、序列、状态、边界和必需字段校验，不进行逐字节重编码比较。
    Ok(message)
}
