//! Basic 通道按手机上报的无线状态选路。开通控制帧与文件业务帧分别校验。

use crate::continuity::{
    channel_rpc::{
        ChannelRpcClient, DecodedChannelProtocol, ResponseOfCreateProxyChannel,
        CHANNEL_PROTOCOL_EXTERNAL_DATA, CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL,
        CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
    },
    wire::{
        netbus_frame::{
            decode_phys_reuse_payload_v2, logi_conn_inner_frame::Frame, LogiConnFrame,
            LogiConnInnerFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
        },
        sync_frame::DeviceInfoExchange,
        trans_packet::decode_trans_packet,
    },
};
use anyhow::{ensure, Result};
use prost::Message;

pub(super) const LOCAL: u8 = 2;

/// 小米互传 5.5.1 在手机 WLAN 关闭时仍能协商 GC:GO，但随后启动 GO 会失败。
/// 仅在发出首个 Basic 请求前撤掉不可用的升级，保留本轮认证与代理协商数据。
pub(super) fn use_ble_if_wifi_off(
    request: &mut LogiConnInnerFrame,
    exchange: &DeviceInfoExchange,
) -> bool {
    let peer = match exchange {
        DeviceInfoExchange::Request { device } => device,
        DeviceInfoExchange::Reply { result: 0, device: Some(device) } => device,
        _ => return false,
    };
    if peer.wifi_switch != 2 || !peer.ip.trim().is_empty() || request.upgrade.is_none() {
        return false;
    }
    let Some(Frame::Request(open)) = request.frame.as_mut() else { return false };
    open.request_conn_type = 2;
    request.upgrade = None;
    true
}

/// 只在当前 GATT 会话内生效。远端地址必须来自本轮已解密、状态成功的逻辑应答。
#[derive(Default)]
pub(super) struct BasicRoute {
    peer: Option<u8>,
}

impl BasicRoute {
    pub(super) fn confirm(&mut self, frame: &LogiConnFrame, expected: u32) -> Result<u8> {
        ensure!(
            frame.encrypt && frame.remote_id == u32::from(LOCAL) && frame.logi_conn_id == expected,
            "互传基础通道认证应答与请求不匹配"
        );
        let peer = u8::try_from(frame.local_id)?;
        ensure!(peer != 0 && self.peer.is_none_or(|id| id == peer), "互传基础通道路由已变化");
        self.peer = Some(peer);
        Ok(peer)
    }

    pub(super) fn accepts(
        &self,
        raw: &[u8],
        verified: Option<u8>,
        channel: &ChannelRpcClient,
        proto: &DecodedChannelProtocol<'_>,
        opened: bool,
    ) -> bool {
        if self.peer.is_none() || !channel.matches_proxy_destination(proto) {
            tracing::warn!("互传代理帧缺少认证路由或不属于当前客户端");
            return false;
        }
        match proto.protocol_type {
            CHANNEL_PROTOCOL_EXTERNAL_DATA => opened && verified == Some(LOCAL),
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT => !opened && verified == Some(LOCAL),
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL if !opened => {
                // 小米互传 5.5.1 在加密的逻辑应答之后，单独用 V2 复用头传递代理开通结果。
                // 只接受本轮代理的开通通知，不能把它视为手机已同意文件或允许切网。
                if verified == Some(LOCAL) {
                    return true;
                }
                let Ok(packet) = decode_trans_packet(raw) else { return false };
                packet.data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2
                    && matches!(decode_phys_reuse_payload_v2(packet.payload), Ok((LOCAL, false, _)))
                    && ResponseOfCreateProxyChannel::decode(proto.payload)
                        .is_ok_and(|r| r.server_channel_id != 0 && r.user_security_key.len() == 32)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::{
        channel_rpc::{decode_channel_protocol, encode_channel_protocol},
        wire::{netbus_frame::encode_phys_reuse_payload_v2, trans_packet::encode_trans_packet},
    };

    fn confirmation() -> LogiConnFrame {
        LogiConnFrame {
            local_id: 7,
            remote_id: u32::from(LOCAL),
            logi_conn_id: 42,
            encrypt: true,
            data: Vec::new(),
        }
    }

    fn envelope(local: u8, message: &[u8]) -> Vec<u8> {
        let payload = encode_phys_reuse_payload_v2(local, false, message).unwrap();
        encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload).unwrap()
    }

    #[test]
    fn disabled_wifi_moves_the_first_request_to_ble_without_changing_the_client() {
        use crate::continuity::{
            netbus::ble_session::business_request,
            wire::netbus_frame::request_inner_frame,
        };
        let mut initial = request_inner_frame(business_request(
            false, "fixture:miShareBasic".into(), vec![1, 2, 3], 48, 15_000, 32,
        ));
        initial.upgrade = Some(Default::default());
        let mut expected = initial.clone();
        expected.upgrade = None;
        let Some(Frame::Request(open)) = &mut expected.frame else { panic!() };
        open.request_conn_type = 2;
        for (switch, ip, status, use_ble) in [
            (2, "", 0, true),
            (2, "192.0.2.1", 0, false),
            (1, "", 0, false),
            (0, "", 0, false),
            (2, "", 1, false),
        ] {
            let device = crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame {
                wifi_switch: switch,
                ip: ip.into(),
                ..Default::default()
            };
            let exchange = DeviceInfoExchange::Reply { result: status, device: Some(device.clone()) };
            let mut request = initial.clone();
            assert_eq!(use_ble_if_wifi_off(&mut request, &exchange), use_ble);
            assert_eq!(&request, if use_ble { &expected } else { &initial });
            if use_ble {
                let incoming = DeviceInfoExchange::Request { device };
                assert!(!use_ble_if_wifi_off(&mut request, &incoming));
                assert!(use_ble_if_wifi_off(&mut initial.clone(), &incoming));
            }
        }
    }

    #[test]
    fn basic_response_is_bound_to_one_accepted_logical_connection() {
        let mut route = BasicRoute::default();
        for frame in [
            LogiConnFrame { encrypt: false, ..confirmation() },
            LogiConnFrame { remote_id: 1, ..confirmation() },
            LogiConnFrame { logi_conn_id: 41, ..confirmation() },
            LogiConnFrame { local_id: 0, ..confirmation() },
            LogiConnFrame { local_id: 256, ..confirmation() },
        ] {
            assert!(route.confirm(&frame, 42).is_err());
            assert!(route.peer.is_none());
        }
        assert_eq!(route.confirm(&confirmation(), 42).unwrap(), 7);
        assert!(route.confirm(&LogiConnFrame { local_id: 8, ..confirmation() }, 42).is_err());
        assert_eq!(route.peer, Some(7));
    }

    #[test]
    fn v2_open_is_correlated_and_does_not_authorize_plain_file_data() {
        let client = ChannelRpcClient::new();
        let mut route = BasicRoute::default();
        let response = ResponseOfCreateProxyChannel {
            client_channel_id: client.client_channel_id(),
            server_channel_id: 9,
            user_security_key: vec![1; 32],
            ..Default::default()
        };
        let body = encode_channel_protocol(
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, 0, &response.encode_to_vec(),
        ).unwrap();
        let open = decode_channel_protocol(&body).unwrap();
        let raw = envelope(LOCAL, &body);
        assert!(!route.accepts(&raw, None, &client, &open, false));
        route.confirm(&confirmation(), 42).unwrap();
        assert!(!route.accepts(&envelope(1, &body), None, &client, &open, false));
        for invalid in [
            ResponseOfCreateProxyChannel {
                client_channel_id: client.client_channel_id() ^ 1,
                ..response.clone()
            },
            ResponseOfCreateProxyChannel { server_channel_id: 0, ..response.clone() },
            ResponseOfCreateProxyChannel { user_security_key: vec![1; 31], ..response.clone() },
            ResponseOfCreateProxyChannel { user_security_key: vec![1; 33], ..response },
        ] {
            let invalid_body = encode_channel_protocol(
                CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, 0, &invalid.encode_to_vec(),
            ).unwrap();
            let invalid_open = decode_channel_protocol(&invalid_body).unwrap();
            assert!(!route.accepts(&envelope(LOCAL, &invalid_body), None, &client, &invalid_open, false));
        }
        assert!(route.accepts(&raw, None, &client, &open, false));
        assert!(!route.accepts(&raw, None, &client, &open, true));
        let external = encode_channel_protocol(
            CHANNEL_PROTOCOL_EXTERNAL_DATA, 0, &client.client_channel_id().to_be_bytes(),
        ).unwrap();
        let data = decode_channel_protocol(&external).unwrap();
        let raw = envelope(LOCAL, &external);
        assert!(!route.accepts(&raw, None, &client, &data, true));
        assert!(!route.accepts(&raw, Some(LOCAL), &client, &data, false));
        assert!(route.accepts(&raw, Some(LOCAL), &client, &data, true));
    }
}
