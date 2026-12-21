//! Wi-Fi Direct 加入组后的通用控制连接编解码及有限重连；不承载业务身份或通道路由注册。

use super::P2P_MEDIUM_TYPE;
use crate::{
    auth::d2d_cipher::DirectionalD2dKeys,
    driver_api::StopToken,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            build_miconnect_physical_sync_request, decode_miconnect_frame, logi_conn_inner_frame,
            ConnectMediumClientConfig, DeviceInfo, LogiConnClientIntroductionFrame,
            LogiConnUpgradeFrame, NetworkInfo, OptionalBool, PhysConnExtOptions, PhysConnFrameType,
            PhysConnSyncDeviceInfoRequestFrame, WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use std::{net::SocketAddr, time::Duration};

/// P2P 物理同步使用的本机展示属性，不表示已验证的对端身份。
pub struct P2pPhysicalInfo<'a> {
    pub device_id: &'a str,
    pub device_name: &'a str,
    pub device_type: u32,
    pub account_hash: &'a str,
    pub wifi_capabilities: u32,
    pub timestamp_ms: u64,
}

pub fn encode_physical_sync(info: &P2pPhysicalInfo<'_>) -> anyhow::Result<Vec<u8>> {
    encode_physical_open(info, P2P_MEDIUM_TYPE, P2P_MEDIUM_TYPE, Vec::new())
}

pub(crate) fn encode_physical_open(
    info: &P2pPhysicalInfo<'_>,
    medium: u32,
    group: u32,
    private: Vec<u8>,
) -> anyhow::Result<Vec<u8>> {
    let request = PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: info.timestamp_ms,
        device_info: Some(DeviceInfo {
            device_id: info.device_id.into(),
            device_name: info.device_name.into(),
            device_type: info.device_type,
            has_temp_device_id: !info.account_hash.is_empty(),
            temp_device_id: info.account_hash.into(),
            wifi_capabilities: Some(WifiCapabilites {
                value: info.wifi_capabilities,
            }),
            ..Default::default()
        }),
        local_medium_type: medium,
        request_medium_group: group,
        network_infos: vec![NetworkInfo {
            medium_type: medium,
            state: 0,
            connected: true,
            is_owner: Some(OptionalBool { value: false }),
        }],
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
        conn_private_data: private,
    };
    let frame = build_miconnect_physical_sync_request(1, request)?;
    encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &frame)
}

/// 在已完成关联的网段上引入本机控制线路。频率由调用方按实际网卡状态选择，
/// 可独立发送 Upgrade，也可附加在已协商的 ResponseAck 中。
pub fn client_introduction(
    device_id: &str,
    local_ip: &str,
    frequency: u32,
    wifi_capabilities: u32,
    wifi_mac: &str,
) -> LogiConnUpgradeFrame {
    LogiConnUpgradeFrame {
        frame_type: 3,
        server_available: None,
        server_query: None,
        client_introduction_ack: None,
        client_introduction: Some(LogiConnClientIntroductionFrame {
            device_id: device_id.into(),
            private_data: Vec::new(),
            need_ack: true,
            ip_addr: local_ip.into(),
            client_config: Some(ConnectMediumClientConfig {
                medium_type: P2P_MEDIUM_TYPE,
                frequency,
                band_or_cap: wifi_capabilities,
                mac_addr: wifi_mac.into(),
                wlan_info: String::new(),
            }),
        }),
    }
}

/// 刚完成 Wi-Fi Direct 关联时允许在有限次数内重试控制套接字；
/// 每次尝试前复核调用者的运行代次与业务准入。
pub fn connect_control_session(
    remote_addr: SocketAddr,
    attempts: u8,
    delay: Duration,
    mut check: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<XiaomiKcpSession> {
    let mut last_error = None;
    for attempt in 0..attempts {
        check()?;
        match XiaomiKcpSession::connect(remote_addr) {
            Ok(session) => return Ok(session),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("P2P KCP control connect failed")))
}

/// 人工确认等待期间推进控制连接，保留其他待处理消息。只有本条逻辑路线的
/// 可解码断开帧、物理断开请求或运行代次撤销才终止等待。
pub fn confirmation_route_alive(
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
            confirmation_message_keeps_route_alive(message, keys, local_id, logi_conn_id)
        })
        .unwrap_or(false)
        && !stop.is_stopped()
}

pub(crate) fn confirmation_message_keeps_route_alive(
    message: &[u8],
    keys: &DirectionalD2dKeys,
    local_id: u8,
    logi_conn_id: u32,
) -> bool {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::netbus_frame::phys_conn_frame;

    #[test]
    fn p2p_physical_sync_and_introduction_keep_media_and_explicit_device_fields() {
        let encoded = encode_physical_sync(&P2pPhysicalInfo {
            device_id: "ABCD1234",
            device_name: "测试设备",
            device_type: 7,
            account_hash: "",
            wifi_capabilities: 0x31,
            timestamp_ms: 100,
        })
        .unwrap();
        let packet = decode_trans_packet(&encoded).unwrap();
        let outer = decode_miconnect_frame(packet.payload).unwrap();
        let Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) =
            outer.frame_v0.unwrap().phys_conn_frame.unwrap().frame
        else {
            panic!("缺少 P2P 物理请求");
        };
        let device = request.device_info.unwrap();
        assert_eq!((device.device_type, request.timestamp_ms), (7, 100));
        assert_eq!(device.device_name, "测试设备");
        assert_eq!(request.local_medium_type, P2P_MEDIUM_TYPE);
        assert_eq!(request.request_medium_group, P2P_MEDIUM_TYPE);
        assert_eq!(request.network_infos.len(), 1);
        assert_eq!(request.network_infos[0].medium_type, P2P_MEDIUM_TYPE);
        let intro = client_introduction("ABCD1234", "192.0.2.1", 2412, 0x31, "");
        assert_eq!(intro.frame_type, 3);
        let info = intro.client_introduction.unwrap();
        assert!(info.need_ack);
        let config = info.client_config.unwrap();
        assert_eq!(
            (config.medium_type, config.frequency, config.band_or_cap),
            (P2P_MEDIUM_TYPE, 2412, 0x31)
        );
    }

    #[test]
    fn cancelled_generation_does_not_attempt_to_connect_control_session() {
        let stop = StopToken::default();
        stop.request_stop();
        assert!(connect_control_session(
            "192.0.2.1:1000".parse().unwrap(),
            3,
            Duration::ZERO,
            || stop.check(),
        )
        .is_err());
    }

    #[test]
    fn confirmation_wait_only_observes_disconnect_of_its_own_logical_route() {
        use crate::wire::{
            logical_channel::encode_logical_transport_packet,
            netbus_frame::{disconnect_inner_frame, LogiConnDisconnectFrame},
        };
        let keys = DirectionalD2dKeys::from_shared_session_key([7; 32]);
        let disconnect = disconnect_inner_frame(LogiConnDisconnectFrame {
            status: 0,
            reason: String::new(),
        });
        let make_disconnect = |local_id, connection_id| {
            encode_logical_transport_packet(2, local_id, connection_id, &disconnect, None).unwrap()
        };
        assert!(!confirmation_message_keeps_route_alive(
            &make_disconnect(1, 1234),
            &keys,
            1,
            1234
        ));
        assert!(confirmation_message_keeps_route_alive(
            &make_disconnect(1, 1235),
            &keys,
            1,
            1234
        ));
        assert!(confirmation_message_keeps_route_alive(
            &make_disconnect(3, 1234),
            &keys,
            1,
            1234
        ));
        assert!(confirmation_message_keeps_route_alive(
            b"fixture", &keys, 1, 1234
        ));
    }
}
