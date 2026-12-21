//! 人工确认等待期间继续推进控制连接，识别已收到的路由断开，不丢弃其他消息。

use crate::continuity::{
    auth::d2d_cipher::DirectionalD2dKeys,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            decode_miconnect_frame, logi_conn_inner_frame, PhysConnFrameType,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::decode_trans_packet,
    },
};
use interconnect_core::driver_api::StopToken;

/// 证书 uid 是按 DID 派生的 pairwise UID，宿主策略需要的是经过该证书验证的原始账号。
pub(crate) fn verified_same_account<'a>(
    subject: &crate::continuity::identity::x509::XiaomiCertificateSubject,
    account_uid: &'a str,
) -> Option<&'a str> {
    subject.matches_account(account_uid).then_some(account_uid)
}

pub(crate) fn route_alive(
    session: &mut XiaomiKcpSession,
    keys: &DirectionalD2dKeys,
    local_id: u8,
    logi_conn_id: u32,
    stop: &StopToken,
) -> bool {
    if stop.is_stopped() {
        return false;
    }
    session
        .pump_keepalive_while(|message| {
            let Ok(packet) = decode_trans_packet(message) else {
                return true;
            };
            if !matches!(
                packet.data_type,
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL | TRANS_DATA_TYPE_PHYSICAL_PROTOCOL
            ) {
                return true;
            }
            let Some(frame) = decode_miconnect_frame(packet.payload)
                .ok()
                .and_then(|frame| frame.frame_v0)
            else {
                return true;
            };
            if packet.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                return !frame.phys_conn_frame.is_some_and(|physical| {
                    physical.frame_type == PhysConnFrameType::DisconnectRequest as i32
                });
            }
            !frame.logi_conn_frames.iter().any(|logical| {
                logical.logi_conn_id == logi_conn_id
                    && logical.remote_id == u32::from(local_id)
                    && decode_protocol_logical_frame(logical, Some(keys))
                        .ok()
                        .is_some_and(|inner| {
                            matches!(
                                inner.frame,
                                Some(logi_conn_inner_frame::Frame::Disconnect(_))
                            )
                        })
            })
        })
        .unwrap_or(false)
        && !stop.is_stopped()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_pairwise_uid_is_not_forwarded_as_the_hosts_raw_account() {
        let account = "fixture-account";
        let subject = crate::continuity::identity::x509::XiaomiCertificateSubject::for_account(
            account,
            "fixture-did",
            2,
        )
        .unwrap();
        assert_ne!(subject.uid, account);
        assert_eq!(verified_same_account(&subject, account), Some(account));
        assert_eq!(
            verified_same_account(&subject, "other-fixture-account"),
            None
        );
    }
}
