//! 已建立的加密可靠消息通道。业务回调只接触解密后的完整消息。

use super::{
    is_kcp_timeout, receive_encrypted_business_packet_with_fallback, send_encrypted_packet_with_mtu,
    unwrap_packet_bytes, wrap_packet_bytes, CHANNEL_FRAGMENT_PLAINTEXT_LEN,
};
use crate::netbus::session_registry::PluginRouteGuard;
use crate::wire::kcp::XiaomiKcpSession;
use std::time::{Duration, Instant};

/// 关闭已协商的业务 RPC 前最后排空其所属邮箱并等待传输确认。
/// 被替换或撤销的租约不会读取其他通道的待发消息。
pub fn finish_rpc_channel(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    sender: &PluginRouteGuard,
) -> anyhow::Result<()> {
    finish_rpc_channel_with_mtu(session, transport_key, sender, CHANNEL_FRAGMENT_PLAINTEXT_LEN)
}

/// 按协商后的单分片明文上限排空 RPC 邮箱并等待发送完成。
pub(crate) fn finish_rpc_channel_with_mtu(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    sender: &PluginRouteGuard,
    max_fragment_plaintext_len: usize,
) -> anyhow::Result<()> {
    for delivery in sender.claim_pending() {
        if !sender.is_current() {
            break;
        }
        delivery.submit_with(|packet| {
            send_encrypted_packet_with_mtu(
                session,
                transport_key,
                &wrap_packet_bytes(packet)?,
                max_fragment_plaintext_len,
            )
        })?;
    }
    session.wait_send_drained(Duration::from_secs(1))
}

/// 复用原同步 KCP 工作线程的发送、接收与保活节奏；通道关闭时不读取其他代次的邮箱。
pub fn run_rpc_channel(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    fallback_key: Option<&[u8; 32]>,
    sender: &PluginRouteGuard,
    idle_timeout: Duration,
    enabled: impl Fn() -> bool,
    on_message: impl Fn(&[u8]) -> anyhow::Result<Vec<Vec<u8>>>,
) -> anyhow::Result<()> {
    run_rpc_channel_with_poll(
        session,
        transport_key,
        fallback_key,
        CHANNEL_FRAGMENT_PLAINTEXT_LEN,
        sender,
        idle_timeout,
        false,
        enabled,
        on_message,
        |_, _| {},
        || Ok(Vec::new()),
    )
}

/// 由唯一的数据工作线程调用业务阶段轮询；轮询的消息优先于外部邮箱。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_rpc_channel_with_poll(
    session: &mut XiaomiKcpSession,
    transport_key: &[u8; 32],
    fallback_key: Option<&[u8; 32]>,
    max_fragment_plaintext_len: usize,
    sender: &PluginRouteGuard,
    idle_timeout: Duration,
    allow_unwrapped_rpc: bool,
    enabled: impl Fn() -> bool,
    on_message: impl Fn(&[u8]) -> anyhow::Result<Vec<Vec<u8>>>,
    on_send_result: impl Fn(&[u8], bool),
    mut on_poll: impl FnMut() -> anyhow::Result<Vec<Vec<u8>>>,
) -> anyhow::Result<()> {
    let submit = |session: &mut XiaomiKcpSession, bytes: &[u8]| {
        let result = wrap_packet_bytes(bytes).and_then(|packet| {
            send_encrypted_packet_with_mtu(session, transport_key, &packet, max_fragment_plaintext_len)
        });
        on_send_result(bytes, result.is_ok());
        result
    };
    let mut last_activity = Instant::now();
    while sender.is_current() && enabled() && last_activity.elapsed() < idle_timeout {
        let outbound = on_poll()?;
        if !sender.is_current() || !enabled() {
            break;
        }
        let deliveries = sender.claim_pending();
        if !outbound.is_empty() || !deliveries.is_empty() {
            for bytes in outbound {
                if !sender.is_current() || !enabled() {
                    break;
                }
                submit(session, &bytes)?;
            }
            for delivery in deliveries {
                if !sender.is_current() || !enabled() {
                    break;
                }
                delivery.submit_with(|bytes| submit(session, bytes))?;
            }
            session.wait_send_drained(Duration::from_secs(2))?;
            last_activity = Instant::now();
        }
        match receive_encrypted_business_packet_with_fallback(
            session,
            transport_key,
            fallback_key,
            Duration::from_millis(10),
        ) {
            Ok(packet) => {
                if !sender.is_current() || !enabled() {
                    break;
                }
                last_activity = Instant::now();
                let payload = match unwrap_packet_bytes(&packet) {
                    Ok(payload) => payload,
                    Err(_) if allow_unwrapped_rpc => &packet,
                    Err(error) => return Err(error),
                };
                for reply in on_message(payload)? {
                    if !sender.is_current() || !enabled() {
                        break;
                    }
                    submit(session, &reply)?;
                }
            }
            Err(error) if is_kcp_timeout(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
