//! 已完成证书认证的 WLAN 主逻辑线路上，协商和收发 MessageCenter 主题。
//!
//! 由物理会话唯一轮询者驱动；不自行读取 KCP，不把 RPC 子路由的数据解释为主题。

use super::{
    constants::MESSAGE_CENTER_SYNC_SERVICE,
    route_validation::validate_request,
    shared_routes::{master_message_center_request, send_subroute_accept_response_with_upgrade},
    wlan_auth::AuthenticatedWlan,
};
use crate::{
    driver_api::StopToken,
    message_center::{decode_compatible_topic_sync_records, TopicEnvelope, TopicRegistry, TopicRouteContext},
    sdk::{AuthenticatedTrust, ChannelDirection, MediumKind},
    wire::{
        logical_channel::{decode_protocol_logical_frame, decode_typed_module_payload, encode_connected_module_payload_v2, encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule},
        netbus_frame::{decode_phys_reuse_payload, decode_phys_reuse_payload_v2, logi_conn_inner_frame::Frame, request_inner_frame, LogiConnFrame, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL},
        sync_frame::TrustedDeviceInfoFrame,
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{bail, ensure, Context, Result};

mod networking;
pub(crate) use networking::NetworkingUpdate;
use networking::Networking;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    New,
    RequestSent,
    Connected,
    Closed,
}

pub(super) struct WlanTopicSession {
    root_ids: (u8, u8, u32),
    direction: ChannelDirection,
    phase: Phase,
    networking: Networking,
}

impl WlanTopicSession {
    pub(super) fn new(auth: &AuthenticatedWlan) -> Self {
        Self { root_ids: auth.route_ids(), direction: auth.direction(), phase: if auth.root_connected() { Phase::Connected } else { Phase::New }, networking: Networking::default() }
    }

    pub(super) fn ready(&self) -> bool {
        self.connected() && self.networking.ready(self.direction)
    }

    fn connected(&self) -> bool { self.phase == Phase::Connected }

    pub(super) fn take_networking_updates(&mut self) -> Vec<NetworkingUpdate> {
        self.networking.take_updates()
    }

    pub(super) fn prepare(&mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame) -> Result<()> {
        ensure!(self.phase != Phase::Closed, "MessageCenter 主线路已关闭");
        if self.connected() {
            return self.networking.poll(auth, local_info);
        }
        if self.phase != Phase::New || self.direction != ChannelDirection::Outbound {
            return Ok(());
        }
        let (local_id, peer_id, connection_id) = self.root_ids;
        let request = request_inner_frame(master_message_center_request());
        let frame = encode_protocol_miconnect_frame(local_id, peer_id, connection_id, &request, Some(auth.keys()))?;
        auth.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &frame)?)?;
        self.phase = Phase::RequestSent;
        Ok(())
    }

    pub(super) fn handle_logical(&mut self, auth: &mut AuthenticatedWlan, logical: &LogiConnFrame) -> Result<()> {
        let (local_id, peer_id, connection_id) = self.root_ids;
        ensure!(logical.logi_conn_id == connection_id && logical.local_id == u32::from(peer_id)
            && logical.remote_id == u32::from(local_id), "MessageCenter 主线路 ID 不匹配");
        let inner = decode_protocol_logical_frame(logical, Some(auth.keys()))?;
        ensure!(inner.upgrade.is_none(), "MessageCenter 主线路不接受隐式介质切换");
        match (self.phase, self.direction, inner.frame.context("MessageCenter 主线路缺少正文")?) {
            (Phase::New, ChannelDirection::Inbound, Frame::Request(request)) => {
                ensure!(logical.encrypt, "MessageCenter 主线路请求无效");
                // 原生入站兼容 master 空私有数据和规范 slave ConfirmInfo；实际物理介质仍是已认证 WLAN。
                validate_request(&request, false, |name| name == MESSAGE_CENTER_SYNC_SERVICE)
                    .map_err(|_| anyhow::anyhow!("MessageCenter 主线路请求参数不匹配"))?;
                let keys = auth.keys().clone();
                send_subroute_accept_response_with_upgrade(auth.transport(), local_id, peer_id, connection_id, &keys, None)?;
                self.phase = Phase::Connected;
            }
            (Phase::RequestSent, ChannelDirection::Outbound, Frame::Response(response)) => {
                ensure!(logical.encrypt, "MessageCenter 主线路应答未加密");
                if response.status != 0 {
                    self.phase = Phase::Closed;
                    bail!("对端拒绝 MessageCenter 主线路");
                }
                self.phase = Phase::Connected;
            }
            (_, _, Frame::Disconnect(_)) => self.phase = Phase::Closed,
            _ => bail!("MessageCenter 主线路协商阶段不匹配"),
        }
        Ok(())
    }

    /// 返回是否属于主线路；非主线路仍由物理轮询者交给 RPC 协商器。
    pub(super) fn handle_payload(&mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame,
        topics: &TopicRegistry, data_type: u8, payload: &[u8], stop: &StopToken) -> Result<bool> {
        let (destination, encrypted, body) = if data_type == TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 {
            decode_phys_reuse_payload_v2(payload)?
        } else {
            let (destination, body) = decode_phys_reuse_payload(payload)?;
            (destination, true, body)
        };
        if destination != self.root_ids.0 { return Ok(false); }
        ensure!(self.connected(), "MessageCenter 主线路尚未开通");
        let clear = if encrypted { auth.keys().open_inbound(body)? } else { body.to_vec() };
        let (module, body) = decode_typed_module_payload(&clear)?;
        if module == PayloadModule::Networking {
            // 原生 v2 Networking 控制面按确认线路允许明文；该例外绝不延伸到业务 Topic。
            self.networking.handle(auth, local_info, body)?;
            return Ok(true);
        }
        ensure!(encrypted, "MessageCenter 业务正文必须经过 D2D 认证");
        let route = TopicRouteContext {
            peer: auth.peer_identity().context("MessageCenter 缺少已认证身份")?,
            medium: MediumKind::Wlan,
            direction: self.direction,
            trust: AuthenticatedTrust::SameAccount,
            channel_id: self.root_ids.2,
        };
        for record in decode_compatible_topic_sync_records(body)? {
            stop.check()?;
            for reply in topics.dispatch_authenticated(&route, record.into(), || stop.check().is_ok())? {
                if topics.is_enabled(&reply.key) {
                    self.send(auth, local_info, &reply, stop)?;
                }
            }
        }
        Ok(true)
    }

    pub(super) fn send(&self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame,
        envelope: &TopicEnvelope, stop: &StopToken) -> Result<()> {
        stop.check()?;
        ensure!(self.connected(), "MessageCenter 主线路尚未开通");
        let peer = auth.peer_identity().context("MessageCenter 缺少已认证身份")?;
        // 原生目标头使用对端自己公布的线路别名；发送对象始终是当前已认证 KCP 会话，
        // 该标签不能用来选择另一台已认证设备或替代其证书身份。
        let destination = self.networking.destination_alias()
            .or(auth.peer_display().device_id.as_deref()).map(str::to_owned)
            .unwrap_or_else(|| peer.short_id.to_string());
        let sync = envelope.encode_sync(&local_info.device_id, &[destination])?;
        let module = encode_typed_module_payload(PayloadModule::MessageCenter, &sync)?;
        let frame = encode_connected_module_payload_v2(self.root_ids.1, &module, auth.keys())?;
        auth.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &frame)?)
    }
}
