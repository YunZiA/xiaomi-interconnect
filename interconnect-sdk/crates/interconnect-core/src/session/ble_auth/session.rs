//! GATT MessageCenter 入站会话。只生成发送计划，不接触原生 ATT 或具体业务处理器。

use super::{authenticate_quick_sync, stored_candidates, validate_ble_request, AuthenticatedPeer, AuthorizedRoute,
    AuthorizedRoutes, KeyCandidate, MAX_ROUTES, ROUTE_TTL};
use crate::{
    auth::trusted_auth::TrustedPeerCredential,
    driver_api::StopToken,
    identity::{cert_enrol::DeviceIdentity, profile::account_hash_for_uid},
    netbus::peer::ShortDeviceId,
    session::{
        ble_business::encode_networking_packet,
        constants::MESSAGE_CENTER_SYNC_SERVICE,
        identity::{IdentityStores, PeerDisplayInfo},
        protocol::{unix_timestamp_ms, InitialLogicalSync},
        server_auth::{AuthenticatedLogicalContext, LogicalAuthSession},
        shared_routes::{encode_quick_reciprocal_sync_info, encode_subroute_accept_response},
    },
    transport::p2p::P2pPolicy,
    wire::{
        logical_channel::decode_protocol_logical_frame,
        netbus_frame::{
            build_miconnect_logical_frame, build_miconnect_physical_disconnect_response,
            build_miconnect_physical_keep_alive_response, build_miconnect_physical_sync_response,
            decode_miconnect_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame::Frame,
            phys_conn_frame, sync_info_inner_frame, DeviceInfo, LogiConnFrame, LogiConnRequestFrame,
            LogiConnSyncInfoFrame, MiConnectFrame, NetworkInfo, OptionalBool, PhysConnSyncDeviceInfoResponseFrame,
            WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        },
        sync_frame::{build_device_info_sync, TrustedDeviceInfoFrame},
        trans_packet::{decode_trans_packet, encode_trans_packet},
    },
};
use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use std::{collections::HashMap, time::Instant};

#[derive(Default)]
pub struct GattAuthOutput {
    /// 完整 TransPacket 与是否重置 FCC0 分片序号；必须送回原平台连接。
    pub notifications: Vec<(Vec<u8>, bool)>,
    /// 只在 MessageCenter 加密请求被接受（需要时已收到 ACK）后出现。
    pub authenticated: Option<AuthorizedRoute>,
    pub payload: Option<(AuthorizedRoute, Vec<u8>)>,
}

enum PendingStage {
    Authenticating(LogicalAuthSession),
    AwaitingRequest(AuthenticatedLogicalContext),
    AwaitingAck { local_id: u8, peer_id: u8, candidate: KeyCandidate },
}

struct Pending {
    stage: PendingStage,
    last_seen: Instant,
}

impl Pending {
    fn ids(&self) -> (u8, u8) {
        match &self.stage {
            PendingStage::Authenticating(state) => (state.local_id, state.peer_id),
            PendingStage::AwaitingRequest(ctx) => (ctx.local_id, ctx.peer_id),
            PendingStage::AwaitingAck { local_id, peer_id, .. } => (*local_id, *peer_id),
        }
    }
}

/// 一个运行代次独占的 BLE MessageCenter 认证表。
/// 当前只接受根 MessageCenter 线路；业务专用 Channel/P2P 升级必须由对应通道协商器单独实现。
pub struct GattAuthSession {
    generation: u64,
    routes: AuthorizedRoutes,
    pending: HashMap<(String, u32), Pending>,
}

impl GattAuthSession {
    pub fn new(generation: u64) -> Self {
        Self { generation, routes: AuthorizedRoutes::default(), pending: HashMap::new() }
    }

    pub fn is_current(&self, source: &str, route: &AuthorizedRoute) -> bool {
        self.routes.is_current(source, route, self.generation)
    }

    pub fn revoke_connection(&mut self, source: &str) {
        self.routes.revoke(source, None);
        self.pending.retain(|(owner, _), _| owner != source);
    }

    pub fn expire(&mut self) {
        self.routes.expire(self.generation);
        self.pending.retain(|_, state| state.last_seen.elapsed() < ROUTE_TTL);
    }

    /// 消费已按平台连接隔离重组的 GATT 报文；若未完成认证和根线路握手，不产生业务正文。
    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        source: &str,
        packet: &[u8],
        identity: &DeviceIdentity,
        local_info: &TrustedDeviceInfoFrame,
        stores: &mut IdentityStores,
        p2p: &P2pPolicy,
        stop: &StopToken,
    ) -> Result<GattAuthOutput> {
        stop.check()?;
        ensure!(!source.is_empty(), "GATT 平台连接标识为空");
        ensure!(local_info.origin_account_id.is_empty() || local_info.origin_account_id == identity.uid,
            "GATT 本机设备属性与当前身份不一致");
        self.expire();
        let mut out = GattAuthOutput::default();
        match decode_trans_packet(packet) {
            Ok(tp) if matches!(tp.data_type, TRANS_DATA_TYPE_LOGICAL_PAYLOAD | TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2) => {
                out.payload = self.routes.decode(source, self.generation, tp.data_type, tp.payload)
                    .filter(|(route, _)| {
                        route.service_name.as_deref() == Some(MESSAGE_CENTER_SYNC_SERVICE)
                            && stores.trusted_peers.get(&route.peer.credential.did) == Some(&route.peer.credential)
                    });
            }
            Ok(tp) if matches!(tp.data_type, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL | TRANS_DATA_TYPE_LOGICAL_PROTOCOL) => {
                self.handle_miconnect(source, decode_miconnect_frame(tp.payload)?, identity, local_info, stores, p2p, &mut out)?;
            }
            Ok(_) => {}
            Err(_) => {
                // 旧 GATT 线路也可能直接发送 MiConnectFrame；仍必须通过同一认证门禁。
                self.handle_miconnect(source, decode_miconnect_frame(packet)?, identity, local_info, stores, p2p, &mut out)?;
            }
        }
        stop.check()?;
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_miconnect(
        &mut self, source: &str, frame: MiConnectFrame, identity: &DeviceIdentity,
        local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, p2p: &P2pPolicy, out: &mut GattAuthOutput,
    ) -> Result<()> {
        let v0 = frame.frame_v0.context("GATT 缺少 MiConnect V0")?;
        let mut logical = v0.logi_conn_frames;
        if let Some(physical) = v0.phys_conn_frame {
            match physical.frame {
                Some(phys_conn_frame::Frame::SyncDeviceInfoRequest(request)) => {
                    self.revoke_connection(source);
                    let response = build_physical_response(identity, local_info, p2p)?;
                    out.notifications.push((encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)?, true));
                    if !request.conn_private_data.is_empty() {
                        if let Ok(wrapper) = decode_miconnect_frame(&request.conn_private_data) {
                            logical.extend(wrapper.frame_v0.context("GATT 私有同步缺少 V0")?.logi_conn_frames);
                        } else {
                            // 已有 BLE 旧线路把 SyncInfo 直接放在物理私有字段。
                            let sync = LogiConnSyncInfoFrame::decode(request.conn_private_data.as_slice())?;
                            logical.push(LogiConnFrame {
                                local_id: 1, remote_id: 0, logi_conn_id: 1, encrypt: false,
                                data: encode_logi_conn_inner_frame(&sync_info_inner_frame(sync))?,
                            });
                        }
                    }
                }
                Some(phys_conn_frame::Frame::DisconnectRequest(request)) => {
                    self.revoke_connection(source);
                    let response = build_miconnect_physical_disconnect_response(&request)?;
                    out.notifications.push((encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)?, false));
                    return Ok(());
                }
                Some(phys_conn_frame::Frame::KeepAliveRequest(request)) => {
                    let response = build_miconnect_physical_keep_alive_response(&request, unix_timestamp_ms()?)?;
                    out.notifications.push((encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)?, false));
                }
                _ => {}
            }
        }
        for frame in logical {
            self.handle_logical(source, frame, identity, local_info, stores, out)?;
        }
        Ok(())
    }

    fn allocate_id(&self, source: &str) -> Result<u8> {
        (3..=u8::MAX).find(|id| {
            self.routes.by_local(source, *id, self.generation).is_none()
                && !self.pending.iter().any(|((owner, _), pending)| owner == source && pending.ids().0 == *id)
        }).context("GATT 逻辑路由 ID 耗尽")
    }

    fn handle_logical(
        &mut self, source: &str, frame: LogiConnFrame, identity: &DeviceIdentity,
        local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, out: &mut GattAuthOutput,
    ) -> Result<()> {
        let peer_id = u8::try_from(frame.local_id)?;
        let remote_id = u8::try_from(frame.remote_id)?;
        let conn_id = frame.logi_conn_id;
        ensure!(peer_id != 0 && conn_id != 0, "GATT 逻辑路由标识无效");
        let key = (source.into(), conn_id);
        if let Some(bound) = self.routes.by_conn(source, conn_id, self.generation) {
            ensure!(peer_id == bound.peer_id && remote_id == bound.local_id, "GATT 已认证线路 ID 不匹配");
            let inner = decode_protocol_logical_frame(&frame, Some(&bound.keys))?;
            if matches!(inner.frame, Some(Frame::Disconnect(_))) {
                self.routes.revoke(source, Some(conn_id));
            }
            return Ok(());
        }

        if let Some(pending) = self.pending.get(&key) {
            ensure!(pending.ids() == (remote_id, peer_id), "GATT 未完成握手的线路 ID 不匹配");
        } else {
            ensure!(remote_id == 0 && !frame.encrypt && self.pending.len() < MAX_ROUTES,
                "GATT 新逻辑线路地址或数量无效");
            let inner = decode_protocol_logical_frame(&frame, None)?;
            let Some(Frame::SyncInfo(_)) = inner.frame else { bail!("GATT 新线路缺少 SyncInfo"); };
            ensure!(inner.upgrade.is_none(), "GATT MessageCenter 不接受隐式介质升级");
            let outer = build_miconnect_logical_frame(peer_id, 0, conn_id, false, &frame.data)?;
            let initial = InitialLogicalSync::decode(&outer, identity, |service| service == MESSAGE_CENTER_SYNC_SERVICE)?;
            return self.open_initial(source, initial, identity, local_info, stores, out);
        }

        let pending = self.pending.remove(&key).expect("已核对待认证线路");
        let next = match pending.stage {
            PendingStage::Authenticating(mut authentication) => {
                let result = authentication.handle_frame_with_sender(
                    frame, identity, stores, |service| service == MESSAGE_CENTER_SYNC_SERVICE,
                    |packet| {
                        out.notifications.push((packet.to_vec(), false));
                        Ok(())
                    },
                )?;
                if let Some(mut context) = result {
                    if let Some(request) = context.pending_request.take() {
                        let (local_id, peer_id) = (context.local_id, context.peer_id);
                        let candidate = authenticated_candidate(context)?;
                        return self.accept_request(source, conn_id, local_id, peer_id, candidate,
                            request, local_info, out);
                    }
                    PendingStage::AwaitingRequest(context)
                } else {
                    PendingStage::Authenticating(authentication)
                }
            }
            PendingStage::AwaitingRequest(context) => {
                let inner = decode_protocol_logical_frame(&frame, Some(&context.keys))?;
                if matches!(inner.frame, Some(Frame::Disconnect(_))) { return Ok(()); }
                ensure!(frame.encrypt && inner.upgrade.is_none(), "GATT Request 必须加密且符合既定介质");
                let Some(Frame::Request(request)) = inner.frame else { bail!("GATT 认证完成后缺少 Request"); };
                let (local_id, peer_id) = (context.local_id, context.peer_id);
                let candidate = authenticated_candidate(context)?;
                return self.accept_request(source, conn_id, local_id, peer_id, candidate,
                    request, local_info, out);
            }
            PendingStage::AwaitingAck { local_id, peer_id, candidate } => {
                let inner = decode_protocol_logical_frame(&frame, Some(&candidate.0))?;
                if matches!(inner.frame, Some(Frame::Disconnect(_))) { return Ok(()); }
                ensure!(frame.encrypt && inner.upgrade.is_none(), "GATT ResponseAck 必须加密");
                let Some(Frame::ResponseAck(ack)) = inner.frame else { bail!("GATT 请求等待 ResponseAck"); };
                ensure!(ack.status == 0, "GATT 对端拒绝逻辑线路确认");
                return self.publish_route(source, conn_id, local_id, peer_id, candidate, local_info, out);
            }
        };
        self.pending.insert(key, Pending { stage: next, last_seen: Instant::now() });
        Ok(())
    }

    fn open_initial(
        &mut self, source: &str, initial: InitialLogicalSync, identity: &DeviceIdentity,
        local_info: &TrustedDeviceInfoFrame, stores: &mut IdentityStores, out: &mut GattAuthOutput,
    ) -> Result<()> {
        stores.reload_from_disk(identity)?;
        let local_id = self.allocate_id(source)?;
        let peer_id = initial.peer_id();
        let conn_id = initial.logical.logi_conn_id;
        let sync = &initial.sync_info;
        let has_quick = sync.device_key != 0;
        if has_quick {
            let candidates = stored_candidates(&stores.d2d_keys, &stores.trusted_peers);
            if let Some(authenticated) = authenticate_quick_sync(sync, &identity.uid, &candidates,
                |service| service == MESSAGE_CENTER_SYNC_SERVICE)? {
                ensure!(authenticated.upgrade.is_none(), "GATT MessageCenter 不接受介质升级");
                let credential = local_info.trusted_group.as_ref().context("缺少本机 GATT 可信凭据")?.encode_to_vec();
                let reciprocal = encode_quick_reciprocal_sync_info(
                    local_id, peer_id, conn_id, &identity.uid, MESSAGE_CENTER_SYNC_SERVICE,
                    sync.device_key, &credential, &authenticated.candidate.0, sync.timeout, sync.trust_level,
                )?;
                out.notifications.push((encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &reciprocal)?, false));
                return self.accept_request(source, conn_id, local_id, peer_id, authenticated.candidate,
                    authenticated.request, local_info, out);
            }
        }
        let display = PeerDisplayInfo { device_id: None, device_name: None, name_rank: 0, device_type: None };
        let credentials = stores.trusted_peers.credentials().cloned().collect();
        let mut authentication = if !has_quick && !sync.field8_unknown.is_empty() {
            LogicalAuthSession::from_initial(initial, display, identity.clone(), credentials)?
        } else {
            // 快速密钥无法认证或首包等待 reciprocal 时，只开启真实 DeviceAuth。
            LogicalAuthSession::from_quick_rejected(initial, display, identity.clone(), credentials)?
        };
        authentication.local_id = local_id;
        for packet in authentication.initial_flights(&identity.uid)? {
            out.notifications.push((packet, false));
        }
        self.pending.insert((source.into(), conn_id), Pending {
            stage: PendingStage::Authenticating(authentication), last_seen: Instant::now(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_request(
        &mut self, source: &str, conn_id: u32, local_id: u8, peer_id: u8, candidate: KeyCandidate,
        request: LogiConnRequestFrame, local_info: &TrustedDeviceInfoFrame, out: &mut GattAuthOutput,
    ) -> Result<()> {
        validate_ble_request(&request, |service| service == MESSAGE_CENTER_SYNC_SERVICE)?;
        let response = encode_subroute_accept_response(local_id, peer_id, conn_id, &candidate.0, None)?;
        out.notifications.push((encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &response)?, false));
        if request.further_confirm {
            self.pending.insert((source.into(), conn_id), Pending {
                stage: PendingStage::AwaitingAck { local_id, peer_id, candidate },
                last_seen: Instant::now(),
            });
            return Ok(());
        }
        self.publish_route(source, conn_id, local_id, peer_id, candidate, local_info, out)
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_route(
        &mut self, source: &str, conn_id: u32, local_id: u8, peer_id: u8, candidate: KeyCandidate,
        local_info: &TrustedDeviceInfoFrame, out: &mut GattAuthOutput,
    ) -> Result<()> {
        let networking = encode_networking_packet(peer_id, &build_device_info_sync(local_info.clone())?, &candidate.0)?;
        self.routes.revoke(source, None);
        ensure!(self.routes.bind_service(source, conn_id, local_id, peer_id, self.generation,
            &candidate, Some(MESSAGE_CENTER_SYNC_SERVICE.into())), "GATT 无法绑定已认证线路");
        let route = self.routes.by_conn(source, conn_id, self.generation).context("GATT 缺少已认证线路")?;
        out.notifications.push((networking, false));
        out.authenticated = Some(route);
        Ok(())
    }
}

fn authenticated_candidate(context: AuthenticatedLogicalContext) -> Result<KeyCandidate> {
    ensure!(context.local_key_index != 0 && context.peer_key_index != 0, "GATT 认证结果缺少密钥索引");
    let peer = AuthenticatedPeer::from_credential(TrustedPeerCredential::from_verified(&context.peer))
        .context("GATT 可信证书缺少可路由身份")?;
    Ok((context.keys, context.local_key_index, peer))
}

fn build_physical_response(identity: &DeviceIdentity, local_info: &TrustedDeviceInfoFrame, p2p: &P2pPolicy) -> Result<Vec<u8>> {
    let short_id = ShortDeviceId::from_hex(&local_info.device_id_short)
        .or_else(|| ShortDeviceId::from_hex(&local_info.device_id))
        .or_else(|| ShortDeviceId::from_cert_did(&identity.did))
        .context("本机 BLE 身份缺少短 ID")?;
    let uid_hash = hex::encode_upper(account_hash_for_uid(&identity.uid));
    build_miconnect_physical_sync_response(1, PhysConnSyncDeviceInfoResponseFrame {
        timestamp_ms: unix_timestamp_ms()?,
        device_info: Some(DeviceInfo {
            device_id: short_id.to_string(),
            has_temp_device_id: true,
            temp_device_id: uid_hash,
            // 现有 BLE 物理同步使用 PC 兼容类型，而证书设备类型由真正的认证决定。
            device_type: identity.device_type,
            device_name: local_info.device_name.clone(),
            wifi_capabilities: Some(WifiCapabilites { value: p2p.wifi_capabilities(Some(false)) }),
            ..Default::default()
        }),
        local_medium_type: 2,
        conn_private_data: Vec::new(),
        result_code: 0,
        network_infos: [2, 32].into_iter().map(|medium_type| NetworkInfo {
            medium_type, state: 0, connected: true, is_owner: Some(OptionalBool { value: false }),
        }).collect(),
        field7_unknown: Vec::new(),
    })
}
