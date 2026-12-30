//! MacBook 先通过已认证的 Basic 通道交换文件声明，收到接收确认后才协商直连。
//! 电脑兼容路径仍可在首包中协商，随后由数据通道发送接收请求。

use crate::host::device_profile::DeviceMode;
use anyhow::{bail, ensure, Context, Result};
mod roles;
use interconnect_core::sdk::{
    protocol::{
        auth::d2d_cipher::DirectionalD2dKeys,
        ble_session::{business_request, encode_logical_packet, encrypted_sync_info},
        channel_rpc::ChannelRpcClient,
        netbus_frame::{
            encode_logi_conn_inner_frame, logi_conn_inner_frame::Frame, request_inner_frame,
            sync_info_inner_frame, LogiConnFrame, LogiConnInnerFrame, LogiConnRequestFrame,
        },
        p2p::{P2pOpening, P2P_MEDIUM_TYPE},
    },
    P2pPolicy,
};

// 同一条 GATT 物理连接上，1 用于设备信息，2 用于 Basic 许可，3 用于文件数据通道。
const TRANSFER_LOCAL: u8 = 3;

pub(super) struct Approval {
    pub(super) peer_task_id: Option<String>,
    pub(super) channel: ChannelRpcClient,
    pub(super) request: LogiConnRequestFrame,
    id: u32,
    remote: u8,
    role_pair_types: Vec<i32>,
}

impl Approval {
    pub(super) fn opening(&self) -> P2pOpening<'static> {
        P2pOpening::Resume { local: TRANSFER_LOCAL, remote: self.remote, id: self.id }
    }

    pub(super) fn offered_roles(&self) -> &[i32] {
        &self.role_pair_types
    }

    /// 参考 Mac 4.0.5 的 createBleChannel 与 createP2PChannel。Basic 已经连通，
    /// 直连应向传输服务发起独立开通，不能给 Basic 补发裸 ServerQuery。
    pub(super) fn packet(
        &mut self,
        policy: &P2pPolicy,
        keys: &DirectionalD2dKeys,
        index: u32,
        credential: &(String, Vec<u8>),
    ) -> Result<Vec<u8>> {
        let mut inner = request_inner_frame(self.request.clone());
        let query = roles::query(policy, &self.request.service_name, None)?;
        self.role_pair_types = P2pPolicy::client_role_pair_types_in_reply(&query);
        inner.upgrade = Some(query);
        let sync = encrypted_sync_info(
            self.request.timeout, self.request.trust_level, self.request.service_name.clone(),
            index, keys, &credential.0, &credential.1, &encode_logi_conn_inner_frame(&inner)?,
        )?;
        encode_logical_packet(TRANSFER_LOCAL, 0, self.id, &sync_info_inner_frame(sync), None)
    }

    fn bind_peer(&mut self, frame: &LogiConnFrame) -> Result<()> {
        ensure!(frame.logi_conn_id == self.id, "互传直连连接编号不匹配");
        ensure!(frame.remote_id == u32::from(TRANSFER_LOCAL), "互传直连目标通道不匹配");
        ensure!(frame.encrypt, "互传直连应答未经认证");
        let peer = u8::try_from(frame.local_id)?;
        ensure!(peer != 0 && (self.remote == 0 || self.remote == peer), "互传数据通道地址不匹配");
        self.remote = peer;
        Ok(())
    }
}

pub(super) enum Upgrade {
    Legacy,
    WaitingForChannel,
    WaitingForPhone,
    WaitingForOffer(Box<Approval>),
    Consumed,
}

impl Upgrade {
    pub(super) fn waiting_for(&self) -> &'static str {
        match self {
            Self::Legacy => "蓝牙传输",
            Self::WaitingForChannel => "蓝牙通道开通",
            Self::WaitingForPhone => "接收确认",
            Self::WaitingForOffer(_) => "直连网络协商",
            Self::Consumed => "直连交接",
        }
    }

    pub(super) fn new(mode: DeviceMode) -> Self {
        match mode {
            DeviceMode::MacBook => Self::WaitingForChannel,
            _ => Self::Legacy,
        }
    }

    pub(super) fn sent_request(&mut self) -> Result<()> {
        if !matches!(self, Self::Legacy) {
            ensure!(matches!(self, Self::WaitingForChannel), "重复打开异网互传通道");
            *self = Self::WaitingForPhone;
        }
        Ok(())
    }

    /// 只为本次通过 Basic 接收确认的文件创建一个数据通道。兼容模式返回 None。
    pub(super) fn accepted(&mut self, request_id: i32, basic_id: u32, task: Option<String>) -> Result<Option<&mut Approval>> {
        if matches!(self, Self::Legacy) {
            return Ok(None);
        }
        ensure!(matches!(self, Self::WaitingForPhone) && matches!(request_id, 0 | 1) && basic_id != 0,
            "异网互传确认与当前请求不匹配");
        let mode = DeviceMode::MacBook;
        let wire = mode.mishare();
        let channel = ChannelRpcClient::new();
        let request = business_request(
            true, wire.target.into(),
            channel.connection_private_data_for_device(
                wire.app_id, wire.platform_type, 2, mode.certificate_type().try_into()?,
            ),
            0x30, 15_000, P2P_MEDIUM_TYPE,
        );
        *self = Self::WaitingForOffer(Box::new(Approval {
            peer_task_id: task, channel, request,
            id: basic_id.checked_add(1).context("互传数据通道编号越界")?,
            remote: 0,
            role_pair_types: Vec::new(),
        }));
        let Self::WaitingForOffer(pending) = self else { unreachable!() };
        Ok(Some(pending))
    }

    /// 仅处理数据通道的中间应答。含 GO 参数的帧由 take_offer 一次性交给 SDK。
    pub(super) fn handle_negotiation(
        &mut self, frame: &LogiConnFrame, inner: &LogiConnInnerFrame, policy: &P2pPolicy, keys: &DirectionalD2dKeys,
    ) -> Result<Option<Vec<u8>>> {
        let Self::WaitingForOffer(pending) = self else { return Ok(None) };
        if frame.logi_conn_id != pending.id {
            return Ok(None);
        }
        match &inner.frame {
            Some(Frame::Response(r)) if r.status != 0 => bail!("互传数据通道被拒绝 (status={})", r.status),
            Some(Frame::Disconnect(d)) => bail!("互传数据通道已断开 (status={})", d.status),
            _ => {}
        }
        pending.bind_peer(frame)?;
        let mut ack = crate::continuity::netbus::routes::accepted_response_ack();
        if let Some(upgrade) = &inner.upgrade {
            ensure!(upgrade.frame_type != 5, "手机重置了互传直连协商");
            if upgrade.server_available.is_some() {
                return Ok(None);
            }
            if let Some(query) = &upgrade.server_query {
                if policy.allow_host_autonomous_go(&pending.request.service_name, false)
                    && query.can_be_client_enabled()
                    && P2pPolicy::local_go_role_pair_available(Some(query))
                {
                    return Ok(None);
                }
                let reply = roles::query(policy, &pending.request.service_name, Some(query))?;
                pending.role_pair_types = P2pPolicy::client_role_pair_types_in_reply(&reply);
                ack.upgrade = Some(reply);
            }
        }
        ensure!(matches!(inner.frame, Some(Frame::Response(_))) || ack.upgrade.is_some(),
            "互传直连协商收到未预期的响应");
        Ok(Some(encode_logical_packet(TRANSFER_LOCAL, pending.remote, pending.id, &ack, Some(keys))?))
    }

    pub(super) fn take_offer(&mut self, frame: &LogiConnFrame, basic_id: u32) -> Result<Option<Approval>> {
        if matches!(self, Self::Legacy) {
            ensure!(frame.logi_conn_id == basic_id, "互传直连应答连接编号不匹配");
            return Ok(None);
        }
        let Self::WaitingForOffer(mut approval) = std::mem::replace(self, Self::Consumed) else {
            bail!("尚未确认接收文件或异网直连请求已经处理");
        };
        approval.bind_peer(frame)?;
        Ok(Some(*approval))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> LogiConnFrame {
        LogiConnFrame {
            logi_conn_id: 8,
            remote_id: 3,
            local_id: 7,
            encrypt: true,
            ..Default::default()
        }
    }

    #[test]
    fn macbook_acceptance_precedes_one_matching_offer() {
        let mut state = Upgrade::new(DeviceMode::MacBook);
        assert!(state.accepted(1, 7, None).is_err());
        assert!(state.take_offer(&offer(), 7).is_err());
        let mut state = Upgrade::new(DeviceMode::MacBook);
        state.sent_request().unwrap();
        assert!(state.accepted(2, 7, None).is_err());
        let pending = state.accepted(1, 7, Some("fixture".into())).unwrap().unwrap();
        let wire = DeviceMode::MacBook.mishare();
        assert_eq!(pending.request.service_name, wire.target);
        assert_eq!(pending.request.request_conn_type, P2P_MEDIUM_TYPE);
        assert!(pending.request.further_confirm);
        assert_eq!(pending.request.private_data,
            pending.channel.connection_private_data_for_device(wire.app_id, 5, 2, 14));
        assert!(state.accepted(1, 7, None).is_err());
        let approval = state.take_offer(&offer(), 7).unwrap().unwrap();
        assert_eq!(approval.peer_task_id.as_deref(), Some("fixture"));
        assert!(matches!(approval.opening(), P2pOpening::Resume { local: 3, remote: 7, id: 8 }));
        assert!(state.take_offer(&offer(), 7).is_err());
    }

    #[test]
    fn transfer_needs_authenticated_offer_on_the_new_route() {
        for other in [
            LogiConnFrame { logi_conn_id: 7, ..offer() },
            LogiConnFrame { remote_id: 2, ..offer() },
            LogiConnFrame { local_id: 0, ..offer() },
            LogiConnFrame { local_id: 256, ..offer() },
            LogiConnFrame { encrypt: false, ..offer() },
        ] {
            let mut state = Upgrade::new(DeviceMode::MacBook);
            state.sent_request().unwrap();
            assert!(state.accepted(0, 7, None).unwrap().is_some());
            assert!(state.take_offer(&other, 7).is_err());
        }
    }

    #[test]
    fn response_locks_the_remote_address_until_handoff() {
        let mut state = Upgrade::new(DeviceMode::MacBook);
        state.sent_request().unwrap();
        assert!(state.accepted(1, u32::MAX, None).is_err());
        state.accepted(1, 7, None).unwrap();
        let Upgrade::WaitingForOffer(pending) = &mut state else { panic!() };
        pending.bind_peer(&offer()).unwrap();
        let other = LogiConnFrame { local_id: 8, ..offer() };
        assert!(state.take_offer(&other, 7).is_err());
        assert!(state.take_offer(&offer(), 7).is_err());
    }

    #[test]
    fn pc_offer_keeps_the_original_logical_connection() {
        let mut state = Upgrade::new(DeviceMode::XiaomiPc);
        assert!(state.accepted(1, 7, None).unwrap().is_none());
        assert!(state.take_offer(&offer(), 7).is_err());
        assert!(state.take_offer(&offer(), 8).unwrap().is_none());
    }
}
