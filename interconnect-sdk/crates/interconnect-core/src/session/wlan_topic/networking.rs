//! 已认证 MessageCenter 根线路上的 Networking 设备能力与广播密钥交换。

use super::{
    AuthenticatedWlan, ChannelDirection, Context, Result, TrustedDeviceInfoFrame,
    encode_connected_module_payload_v2, encode_typed_module_payload, encode_trans_packet,
    PayloadModule, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
};
use crate::{
    domain::metadata::PeerMetadata,
    wire::sync_frame::{
        build_adv_key_reply, build_adv_key_sync, build_device_info_reply, build_device_info_sync,
        build_device_offline_notify, parse_adv_key_exchange, parse_change_notify,
        parse_device_info_exchange, AdvKeyExchange, DeviceInfoExchange, ParsedChangeNotification,
        ADV_KEY_LEN,
    },
};
use std::time::{Duration, Instant};

const ADV_KEY_REPLY_GRACE: Duration = Duration::from_secs(2);

pub(crate) enum NetworkingUpdate {
    Metadata(PeerMetadata),
    RemoteAdvKey([u8; ADV_KEY_LEN]),
}

#[derive(Default)]
pub(super) struct Networking {
    sent_info: Option<TrustedDeviceInfoFrame>,
    local_info_accepted: bool,
    requested_remote_key: bool,
    local_adv_key_replied: bool,
    remote_adv_key: Option<[u8; ADV_KEY_LEN]>,
    remote_adv_key_received_at: Option<Instant>,
    metadata: Option<PeerMetadata>,
    updates: Vec<NetworkingUpdate>,
    rejected: bool,
}

impl Networking {
    /// 主动侧沿用已验证的 AdvKey 回应宽限；根逻辑连接成功并不直接放行 Topic 发布。
    pub(super) fn ready(&self, direction: ChannelDirection) -> bool {
        !self.rejected && self.local_info_accepted && self.remote_adv_key.is_some()
            && (direction == ChannelDirection::Inbound
                || self.local_adv_key_replied
                || self.remote_adv_key_received_at.is_some_and(|received| received.elapsed() >= ADV_KEY_REPLY_GRACE))
    }

    pub(super) fn take_updates(&mut self) -> Vec<NetworkingUpdate> {
        std::mem::take(&mut self.updates)
    }

    pub(super) fn destination_alias(&self) -> Option<&str> {
        self.metadata.as_ref()?.advertised_device_id.as_deref()
    }

    pub(super) fn poll(&mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame) -> Result<()> {
        anyhow::ensure!(!self.rejected, "对端拒绝 MessageCenter Networking 协商");
        // 周期 mDNS 在线码和证书挑战刷新不代表业务能力改变。
        let mut meaningful = local_info.clone();
        meaningful.state_version = 0;
        meaningful.mdns_online_code = 0;
        meaningful.online_codes.values_mut().for_each(|code| *code = 0);
        meaningful.trusted_group = None;
        if self.sent_info.as_ref() != Some(&meaningful) {
            send(auth, &build_device_info_sync(local_info.clone())?)?;
            self.sent_info = Some(meaningful);
        }
        if self.local_info_accepted && !self.requested_remote_key
            && (auth.direction() == ChannelDirection::Outbound || self.remote_adv_key.is_none()) {
            send(auth, &build_adv_key_sync())?;
            self.requested_remote_key = true;
        }
        Ok(())
    }

    /// 仅在本地运行代次优雅停止且本会话已同步过本机设备信息时发送一次下线通知，
    /// 让对端立即从 `DevRepo` 清除本设备，避免丢 mDNS Goodbye 导致残留。
    pub(super) fn send_offline_notify(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_info: &TrustedDeviceInfoFrame,
    ) -> Result<()> {
        if self.sent_info.is_none() || self.rejected {
            return Ok(());
        }
        send(auth, &build_device_offline_notify(local_info)?)
    }

    pub(super) fn handle(
        &mut self, auth: &mut AuthenticatedWlan, local_info: &TrustedDeviceInfoFrame, body: &[u8],
    ) -> Result<()> {
        if let Ok(exchange) = parse_device_info_exchange(body) {
            match exchange {
                DeviceInfoExchange::Request { device } => {
                    self.record_device_info(auth, &device);
                    send(auth, &build_device_info_reply(0, Some(local_info.clone()))?)?;
                }
                DeviceInfoExchange::Reply { result, device } => {
                    if result != 0 {
                        self.rejected = true;
                        anyhow::bail!("对端拒绝受信设备信息交换");
                    }
                    // 只有本机先实际发送了设备信息请求，成功应答才可满足接收端闸门。
                    if self.sent_info.is_some() {
                        self.local_info_accepted = true;
                    }
                    if let Some(device) = device {
                        self.record_device_info(auth, &device);
                    }
                }
            }
            return Ok(());
        }
        if let Ok(exchange) = parse_adv_key_exchange(body) {
            match exchange {
                AdvKeyExchange::Request => {
                    let key: &[u8; ADV_KEY_LEN] = local_info.adv_key.as_slice().try_into()
                        .context("本机广播密钥缺失")?;
                    send(auth, &build_adv_key_reply(0, Some(key))?)?;
                    self.local_adv_key_replied = true;
                }
                AdvKeyExchange::Reply { advertised_key } => self.record_adv_key(advertised_key),
                AdvKeyExchange::ReplyError { .. } => {
                    self.rejected = true;
                    anyhow::bail!("对端拒绝广播密钥交换");
                }
            }
            return Ok(());
        }
        if let Ok(change) = parse_change_notify(body) {
            match change {
                ParsedChangeNotification::NameChange(name) => {
                    let metadata = self.metadata.get_or_insert_with(|| metadata_from_physical(auth));
                    if let Some(name) = crate::session::identity::sanitize_device_name(&name) {
                        metadata.device_name = name;
                        self.updates.push(NetworkingUpdate::Metadata(metadata.clone()));
                    }
                }
                ParsedChangeNotification::ScreenState { state } => {
                    let metadata = self.metadata.get_or_insert_with(|| metadata_from_physical(auth));
                    metadata.screen_state = Some(state);
                    self.updates.push(NetworkingUpdate::Metadata(metadata.clone()));
                }
                ParsedChangeNotification::DeviceInfo(device) => {
                    // 旧入站线路的 DeviceInfoChange 是对本机已发布信息的兼容确认。
                    if auth.direction() == ChannelDirection::Inbound && self.sent_info.is_some() {
                        self.local_info_accepted = true;
                    }
                    self.record_device_info(auth, &device);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn record_device_info(&mut self, auth: &AuthenticatedWlan, device: &TrustedDeviceInfoFrame) {
        let mut metadata = PeerMetadata::from_device_info(auth.peer().subject.device_type, device);
        if metadata.advertised_device_id.is_none() {
            metadata.advertised_device_id = auth.peer_display().device_id.clone();
        }
        if let Ok(key) = <[u8; ADV_KEY_LEN]>::try_from(device.adv_key.as_slice()) {
            self.record_adv_key(key);
        }
        if self.metadata.as_ref() != Some(&metadata) {
            self.metadata = Some(metadata.clone());
            self.updates.push(NetworkingUpdate::Metadata(metadata));
        }
    }

    fn record_adv_key(&mut self, key: [u8; ADV_KEY_LEN]) {
        if self.remote_adv_key != Some(key) {
            self.remote_adv_key = Some(key);
            self.updates.push(NetworkingUpdate::RemoteAdvKey(key));
        }
        self.remote_adv_key_received_at.get_or_insert_with(Instant::now);
    }
}

fn metadata_from_physical(auth: &AuthenticatedWlan) -> PeerMetadata {
    PeerMetadata {
        advertised_device_id: auth.peer_display().device_id.clone(),
        device_name: auth.peer_display().device_name.clone().unwrap_or_default(),
        device_type: auth.peer().subject.device_type,
        ..Default::default()
    }
}

fn send(auth: &mut AuthenticatedWlan, body: &[u8]) -> Result<()> {
    let module = encode_typed_module_payload(PayloadModule::Networking, body)?;
    let destination = auth.route_ids().1;
    let payload = encode_connected_module_payload_v2(destination, &module, auth.keys())?;
    auth.transport().send_message(&encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_requires_device_ack_and_remote_key_then_outbound_grace_or_reply() {
        let mut networking = Networking::default();
        assert!(!networking.ready(ChannelDirection::Inbound));
        networking.local_info_accepted = true;
        assert!(!networking.ready(ChannelDirection::Inbound));
        networking.record_adv_key([7; ADV_KEY_LEN]);
        assert!(networking.ready(ChannelDirection::Inbound));
        assert!(!networking.ready(ChannelDirection::Outbound));
        networking.local_adv_key_replied = true;
        assert!(networking.ready(ChannelDirection::Outbound));
        networking.local_adv_key_replied = false;
        networking.remote_adv_key_received_at = Some(Instant::now() - ADV_KEY_REPLY_GRACE);
        assert!(networking.ready(ChannelDirection::Outbound));
        networking.rejected = true;
        assert!(!networking.ready(ChannelDirection::Inbound));
        assert!(!networking.ready(ChannelDirection::Outbound));
    }
}
