//! 妙享投屏 BLE GATT -> Wi-Fi Direct (P2P) 建组协商客户端。
//!
//! 当目标小米手机未与电脑处于同一局域网 Wi-Fi（仅 BLE 可达）时，通过 BLE GATT：
//! 1. 建立 `com.xiaomi.continuity.messagecenter`（`local_id = 1`）并同步携带 P2P 介质能力（`medium_type = 32`）的 `TrustedDeviceInfoFrame`；
//! 2. 在 `local_id = 2` 上发起 `com.xiaomi.mirror:cast` 逻辑通道请求，携带 `request_conn_type = 32` 与 `ServerQuery` 升级帧；
//! 3. 接收手机创建的 Wi-Fi Direct Group Owner 参数（`WifiP2pConfig`：SSID、密码、频段及 `192.168.49.1` KCP 端口），交由平台 P2P 模块入组后建立高速投屏会话。

use crate::continuity::netbus::ble_session::{
    encrypted_sync_info, optional_encrypted_sync_info, BlePhysicalBootstrap, BleAuthentication, BlePayloadMode,
};
use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use interconnect_core::driver_api::BleAddress as Address;
use interconnect_core::sdk::ble::{BleSessionManager, GattClient, GattFrameReassembler};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::ChannelRpcClient;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, encode_protocol_miconnect_frame,
    PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    decode_miconnect_frame,
    encode_logi_conn_inner_frame, logi_conn_inner_frame, phys_conn_frame, request_inner_frame,
    sync_info_inner_frame, LogiConnRequestFrame, PhysConnFrameType, WifiP2pConfig,
    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, build_device_info_sync, parse_device_info_exchange,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use crate::continuity::wire::trans_packet::encode_trans_packet;
use crate::services::mirror::protocol::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE, MIRROR_CAST_TRUST_LEVEL,
};

/// BLE GATT 投屏协商期间对手机上报局域网 KCP 端点的处理策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BleMirrorLanPolicy {
    /// 允许同网段可达 LAN 端点短路返回，但跳过已确认失败的地址集合（如缓存端口失效而手机切换新端口时仍可走 LAN）。
    AllowExcept(Vec<SocketAddr>),
    /// 忽略所有 LAN 端点快捷返回，强制经 BLE GATT 请求手机建立 Wi-Fi Direct (P2P) 组。
    ForceP2p,
}

/// 判断经 BLE GATT 上报的局域网 KCP 端点是否应直接作为投屏路由使用。
pub(crate) fn should_use_ble_lan_shortcut(
    candidate: SocketAddr,
    same_subnet: bool,
    preference: crate::continuity::transport::p2p::P2pPreference,
    policy: &BleMirrorLanPolicy,
) -> bool {
    if preference == crate::continuity::transport::p2p::P2pPreference::Always {
        return false;
    }
    if !crate::continuity::transport::p2p::addr_is_lan(candidate) || !same_subnet {
        return false;
    }
    match policy {
        BleMirrorLanPolicy::ForceP2p => false,
        BleMirrorLanPolicy::AllowExcept(failed) => !failed.contains(&candidate),
    }
}

/// BLE GATT 投屏建链协商结果。
#[derive(Debug, Clone)]
pub enum MirrorBleNegotiatedEndpoint {
    /// 手机在 `MessageCenter` 交换中上报了同网段可达的局域网 KCP 地址。
    Lan {
        kcp_addr: SocketAddr,
        learned_d2d: Option<([u8; 32], u32)>,
    },
    /// 手机已创建 Wi-Fi Direct Group Owner (`DIRECT-xx`) 并下发 `WifiP2pConfig` 与 P2P KCP 端点。
    P2p {
        p2p_config: WifiP2pConfig,
        kcp_addr: SocketAddr,
        cast_local_id: u8,
        peer_logical_id: u8,
        logi_conn_id_cast: u32,
        channel_client: ChannelRpcClient,
        learned_d2d: Option<([u8; 32], u32)>,
    },
}

pub(crate) struct MirrorGattSession(GattClient);

impl std::ops::Deref for MirrorGattSession {
    type Target = GattClient;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl MirrorGattSession {
    /// 通过 BLE GATT 与手机协商投屏链路（优先获取同网段 LAN 地址，异网/无 Wi-Fi 时触发手机建立 Wi-Fi Direct P2P GO 组）。
    #[allow(clippy::too_many_arguments)]
    pub async fn negotiate_mirror_p2p_over_gatt(
        adapter: Arc<BleSessionManager>,
        addr: Address,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
        lan_policy: BleMirrorLanPolicy,
        can_connect: &(dyn Fn() -> bool + Send + Sync),
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<MirrorBleNegotiatedEndpoint> {
        let _prio_guard = adapter.enter_interactive()?;
        let _session_guard = adapter.acquire(addr).await?;
        let mut last_err = None;
        for attempt in 0..2 {
            if !can_connect() {
                bail!("BLE MirrorCast endpoint admission expired");
            }
            let client = match adapter.connect(addr, can_connect).await {
                Ok(c) => Self(c),
                Err(err) => {
                    last_err = Some(err);
                    if attempt == 0 {
                        sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            };
            if !can_connect() {
                bail!("BLE MirrorCast endpoint admission changed");
            }
            let res = client
                .negotiate_mirror_p2p_inner(
                    fallback_short_id,
                    local_device_name,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    local_device_info.as_ref(),
                    &lan_policy,
                    p2p,
                )
                .await;
            match res {
                Ok(ep) => return Ok(ep),
                Err(err) => {
                    let retry = attempt == 0 && interconnect_core::sdk::ble::retry_gatt_transport_error(&err, false);
                    last_err = Some(err);
                    if retry {
                        sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("BLE GATT mirror P2P negotiation failed")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn negotiate_mirror_p2p_inner(
        &self,
        fallback_short_id: [u8; 4],
        local_device_name: &str,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
        lan_policy: &BleMirrorLanPolicy,
        p2p: &crate::continuity::transport::p2p::P2pPolicy,
    ) -> Result<MirrorBleNegotiatedEndpoint> {
        let mut notify_stream = self
            .subscribe_notifications()
            .await
            .context("Failed to subscribe to BLE GATT notifications for Mirror P2P")?;

        // 确保上报给手机的 `TrustedDeviceInfoFrame` 声明支持 P2P (medium 32) 且在线码包含 32
        let local_dev_info_p2p = local_device_info.map(|info| {
            let mut cloned = info.clone();
            cloned.medium_types |= 32 | 2;
            let ver = cloned.state_version.max(51000);
            cloned.online_codes.insert(32, ver);
            cloned.online_codes.insert(2, ver);
            cloned
        });

        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_dev_info_p2p.as_ref().map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::new();
        let service_name = MIRROR_CAST_FULL_SERVICE_NAME.to_string();
        let mc_service_name = "00150323".to_string();
        let p2p_query = p2p.build_p2p_upgrade_query_frame();

        let build_cast_request_inner = |ch: &ChannelRpcClient| {
            let mut inner = request_inner_frame(LogiConnRequestFrame {
                further_confirm: true,
                service_name: service_name.clone(),
                private_data: ch.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
                trust_level: MIRROR_CAST_TRUST_LEVEL,
                timeout: 20_000,
                request_conn_type: 32,
                field7_enabled: true,
                options: Vec::new(),
            });
            inner.upgrade = Some(p2p_query.clone());
            inner
        };

        let cast_request_inner = build_cast_request_inner(&channel);
        let cast_request_bytes = encode_logi_conn_inner_frame(&cast_request_inner)?;

        let mc_request_inner =
            crate::continuity::netbus::ble_session::message_center_request(false);
        let mc_request_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;

        let open_mc_first = local_dev_info_p2p.is_some();
        use crate::continuity::netbus::routes::NetBusSessionEngine;
        let logi_conn_id_mc = NetBusSessionEngine::new_ble_connection_id();
        let logi_conn_id_cast = logi_conn_id_mc.wrapping_add(1).max(102);
        let first_conn_id = if open_mc_first {
            logi_conn_id_mc
        } else {
            logi_conn_id_cast
        };

        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);

        let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
            (mc_service_name.clone(), 0x10, &mc_request_bytes)
        } else {
            (service_name.clone(), MIRROR_CAST_TRUST_LEVEL, &cast_request_bytes)
        };
        let first_sync_info = match optional_encrypted_sync_info(20_000, first_trust,
            first_svc.clone(), first_req_bytes, d2d_keys, peer_key_index, local_cred)? {
            Some(sync) => Some(sync),
            None => match local_cred {
                // 投屏仍选择内联首包证书认证，避免对端忽略无私有认证数据的初始同步。
                Some((account_uid, _)) => auth_state.initial_auth_sync_info(20_000, first_trust, first_svc, account_uid)?,
                None => None,
            },
        };

        let conn_private_data = first_sync_info
            .as_ref()
            .map(prost::Message::encode_to_vec)
            .unwrap_or_default();

        let account_uid = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()));

        let bootstrap = BlePhysicalBootstrap::new(
            local_short_id,
            crate::paths::device_name_or_default(local_device_name),
            account_uid,
            conn_private_data,
            true,
            p2p.wifi_capabilities(Some(false)),
        );

        let phys_update_packet = bootstrap.device_update_packet().ok().flatten();
        let phys_packet = bootstrap.sync_packet()?;
        info!(
            %self.endpoint,
            "Sending BLE GATT physical sync request to negotiate Mirror Wi-Fi Direct (P2P)"
        );
        self.write_payload(&phys_packet).await?;

        let mut frame_reassembler = GattFrameReassembler::new();
        let mut learned_d2d: Option<([u8; 32], u32)> = None;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let cast_local_id: u8 = if open_mc_first { 2 } else { 1 };
        let mut cast_route_requested = !open_mc_first;
        let mut engine = NetBusSessionEngine::default();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(18);

        let send_cast_route_sync_info = |keys: &DirectionalD2dKeys,
                                         cred_tuple: &(String, Vec<u8>),
                                         key_idx: u32|
         -> Option<Vec<u8>> {
            let (account_uid, cred) = cred_tuple;
            let sync_info = sync_info_inner_frame(
                encrypted_sync_info(
                    20_000,
                    MIRROR_CAST_TRUST_LEVEL,
                    service_name.clone(),
                    key_idx,
                    keys,
                    account_uid,
                    cred,
                    &cast_request_bytes,
                )
                .ok()?,
            );
            let outer = encode_protocol_miconnect_frame(
                cast_local_id,
                0,
                logi_conn_id_cast,
                &sync_info,
                None,
            )
            .ok()?;
            encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer).ok()
        };

        while Instant::now() < deadline {
            let wait_dur = if engine.awaiting_physical_sync() {
                NetBusSessionEngine::BLE_PHYSICAL_SYNC_TIMEOUT
            } else {
                Duration::from_millis(1500)
            };
            let Some(data) = (match timeout(wait_dur, notify_stream.recv()).await {
                Ok(Some(d)) => Some(d),
                Ok(None) => break,
                Err(_) => {
                    // InitialConnectedState 重入处理：450ms 未收到物理层响应则直接发送逻辑层 SyncInfo
                    if engine.on_physical_sync_timeout() {
                        if let Some(update_pkt) = &phys_update_packet {
                            let _ = self.write_payload(update_pkt).await;
                            sleep(Duration::from_millis(60)).await;
                        }
                        if let Some(sync) = &first_sync_info {
                            let inner = sync_info_inner_frame(sync.clone());
                            if let Ok(outer) =
                                encode_protocol_miconnect_frame(1, 0, first_conn_id, &inner, None)
                            {
                                if let Ok(pkt) =
                                    encode_trans_packet(TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)
                                {
                                    info!(
                                        %self.endpoint,
                                        "BLE PhysConn already in InitialConnectedState; updated DeviceInfo and sending logical SyncInfo"
                                    );
                                    let _ = self.write_payload(&pkt).await;
                                }
                            }
                        }
                    }
                    continue;
                }
            }) else {
                break;
            };

            let Some(raw_payload) = frame_reassembler.feed(&data) else {
                continue;
            };
            let payload_mode = BlePayloadMode::RawCompatible;
            let payload = payload_mode.unwrap(&raw_payload);

            let decoded_payload =
                payload_mode.connected_payload(payload, auth_state.active_keys.as_ref());
            let channel_bytes = decoded_payload.as_ref();

            if let Ok((PayloadModule::Networking, net_body)) =
                decode_typed_module_payload(channel_bytes)
            {
                if let Ok(exchange) = parse_device_info_exchange(net_body) {
                    let peer_dev_opt = match exchange {
                        DeviceInfoExchange::Request { device } => {
                            if let (Some(dev_info), Some(keys)) =
                                (local_dev_info_p2p.as_ref(), auth_state.active_keys.as_ref())
                            {
                                if let Ok(reply_body) =
                                    build_device_info_reply(0, Some(dev_info.clone()))
                                {
                                    if let Ok(tp) = crate::continuity::netbus::ble_session::encode_networking_packet(mc_peer_logical_id, &reply_body, keys) {
    let _ = self.write_payload(&tp).await;
}
                                }
                            }
                            Some(device)
                        }
                        DeviceInfoExchange::Reply {
                            result: 0,
                            device: Some(device),
                        } => Some(device),
                        _ => None,
                    };

                    if let Some(peer_dev) = peer_dev_opt {
                        if let Ok(ip) = peer_dev.ip.trim().parse::<IpAddr>() {
                            if peer_dev.kcp_port > 0 && peer_dev.kcp_port <= u32::from(u16::MAX) {
                                let kcp_addr = SocketAddr::new(ip, peer_dev.kcp_port as u16);
                                let same_subnet =
                                    crate::continuity::discovery::lan_ip::is_same_lan_subnet(&ip.to_string());
                                if should_use_ble_lan_shortcut(
                                    kcp_addr,
                                    same_subnet,
                                    p2p.p2p_preference(),
                                    lan_policy,
                                ) {
                                    info!(
                                        %self.endpoint,
                                        %kcp_addr,
                                        "Phone reported reachable LAN KCP endpoint over BLE GATT!"
                                    );
                                    return Ok(MirrorBleNegotiatedEndpoint::Lan {
                                        kcp_addr,
                                        learned_d2d,
                                    });
                                }
                                info!(
                                    %self.endpoint,
                                    %kcp_addr,
                                    same_subnet,
                                    ?lan_policy,
                                    "Skipping BLE-reported LAN KCP endpoint; proceeding to Wi-Fi Direct P2P negotiation"
                                );
                            }
                        }
                    }

                    if !cast_route_requested {
                        if !p2p.p2p_upgrade_allowed_for_service(
                            false, false,
                        ) {
                            bail!("局域网连接不可达，且本机不支持或已禁用 Wi-Fi Direct (P2P) 投屏回退");
                        }
                        cast_route_requested = true;
                        if let Some(update_pkt) = &phys_update_packet {
                            let _ = self.write_payload(update_pkt).await;
                            sleep(Duration::from_millis(40)).await;
                        }
                        if let (Some(keys), Some(cred)) =
                            (auth_state.active_keys.as_ref(), local_cred)
                        {
                            if let Some(pkt) =
                                send_cast_route_sync_info(keys, cred, auth_state.peer_key_index)
                            {
                                info!(
                                    %self.endpoint,
                                    "Requesting com.xiaomi.mirror:cast with Wi-Fi Direct (P2P) ServerQuery over BLE GATT"
                                );
                                let _ = self.write_payload(&pkt).await;
                            }
                        }
                    }
                }
            }

            if let Ok(mc) = decode_miconnect_frame(payload) {
                if let Some(v0) = &mc.frame_v0 {
                    let mut all_logi_frames = v0.logi_conn_frames.clone();
                    if let Some(phys) = &v0.phys_conn_frame {
                        if phys.frame_type == PhysConnFrameType::DisconnectRequest as i32 {
                            return Err(interconnect_core::sdk::ble::GattPeerDisconnected.into());
                        }
                        engine.on_physical_sync_response();
                        if let Some(
                            crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(
                                resp,
                            ),
                        ) = &phys.frame
                        {
                            if !resp.conn_private_data.is_empty() {
                                if let Ok(inner_mc) = decode_miconnect_frame(&resp.conn_private_data)
                                {
                                    if let Some(inner_v0) = inner_mc.frame_v0 {
                                        all_logi_frames.extend(inner_v0.logi_conn_frames);
                                    }
                                }
                            }
                        }
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32
                            && all_logi_frames.is_empty()
                        {
                            info!(
                                %self.endpoint,
                                open_mc_first,
                                "Physical connection confirmed by phone for Mirror P2P; sending logical SyncInfo"
                            );
                            if let Some(sync) = &first_sync_info {
                                let inner = sync_info_inner_frame(sync.clone());
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    1,
                                    0,
                                    first_conn_id,
                                    &inner,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = self.write_payload(&pkt).await;
                                    }
                                }
                            }
                        }
                    }

                    for logi in &all_logi_frames {
                        let is_mc_frame =
                            crate::continuity::netbus::routes::is_ble_message_center_frame(
                                logi,
                                open_mc_first,
                                logi_conn_id_mc,
                                cast_route_requested,
                            );
                        if logi.local_id != 0 {
                            if is_mc_frame {
                                mc_peer_logical_id = logi.local_id as u8;
                            } else {
                                peer_logical_id = logi.local_id as u8;
                            }
                        }
                        let Ok(inner) =
                            decode_protocol_logical_frame(logi, auth_state.active_keys.as_ref())
                        else {
                            continue;
                        };

                        if let Some(upg) = &inner.upgrade {
                            if let Some(avail) = &upg.server_available {
                                if let Some(srv_cfg) = &avail.server_config {
                                    if let Some(p2p_cfg) = &srv_cfg.wifi_p2p_config {
                                        let remote_ip: IpAddr = p2p_cfg
                                            .kcp_server
                                            .as_ref()
                                            .and_then(|k| k.ip_addr.trim().parse().ok())
                                            .unwrap_or(IpAddr::V4(Ipv4Addr::new(192, 168, 49, 1)));
                                        let remote_port = p2p_cfg
                                            .kcp_server
                                            .as_ref()
                                            .map(|k| k.port as u16)
                                            .filter(|&p| p > 0)
                                            .unwrap_or(
                                                crate::continuity::discovery::mdns::FIXED_INBOUND_KCP_PORT,
                                            );
                                        let kcp_addr = SocketAddr::new(remote_ip, remote_port);
                                        info!(
                                            %self.endpoint,
                                            ssid = %p2p_cfg.ssid,
                                            %kcp_addr,
                                            "Phone created Wi-Fi Direct P2P Group Owner for MirrorCast!"
                                        );
                                        return Ok(MirrorBleNegotiatedEndpoint::P2p {
                                            p2p_config: p2p_cfg.clone(),
                                            kcp_addr,
                                            cast_local_id,
                                            peer_logical_id,
                                            logi_conn_id_cast,
                                            channel_client: channel,
                                            learned_d2d,
                                        });
                                    }
                                }
                            }
                            if upg.frame_type == 5 {
                                warn!(
                                    %self.endpoint,
                                    "Phone sent LogiConnUpgradeFrame(Reset) during Mirror P2P negotiation"
                                );
                            }
                            if upg.server_query.is_some() {
                                let reply_upg =
                                    p2p.build_p2p_upgrade_reply_for_query(
                                        upg.server_query.as_ref(),
                                        "",
                                    );
                                let mut ack_inner =
                                    crate::continuity::netbus::routes::accepted_response_ack();
                                ack_inner.upgrade = Some(reply_upg);
                                if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                    cast_local_id,
                                    peer_logical_id,
                                    logi_conn_id_cast,
                                    &ack_inner,
                                    auth_state.active_keys.as_ref(),
                                ) {
                                    if let Ok(packet) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &frame_bytes,
                                    ) {
                                        info!(
                                            %self.endpoint,
                                            cast_local_id,
                                            peer_logical_id,
                                            logi_conn_id_cast,
                                            "Sent P2P ServerQuery reply (can_be_client=true) in LogiConnResponseAck"
                                        );
                                        let _ = self.write_payload(&packet).await;
                                    }
                                }
                            }
                        }

                        match &inner.frame {
                            Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                if is_mc_frame {
                                    info!(
                                        %self.endpoint,
                                        status = resp.status,
                                        mc_peer_logical_id,
                                        "Received LogiConnResponse for 00150323 in Mirror P2P negotiation"
                                    );
                                    let ack_inner =
                                        crate::continuity::netbus::routes::accepted_response_ack();
                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                        1,
                                        mc_peer_logical_id,
                                        logi_conn_id_mc,
                                        &ack_inner,
                                        auth_state.active_keys.as_ref(),
                                    ) {
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &frame_bytes,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                    if resp.status == 0 {
                                        if let (Some(dev_info), Some(keys)) = (
                                            local_dev_info_p2p.as_ref(),
                                            auth_state.active_keys.as_ref(),
                                        ) {
                                            if let Ok(req_body) =
                                                build_device_info_sync(dev_info.clone())
                                            {
                                                if let Ok(tp) = crate::continuity::netbus::ble_session::encode_networking_packet(mc_peer_logical_id, &req_body, keys) {
    let _ = self.write_payload(&tp).await;
}
                                            }
                                        }
                                    }
                                } else {
                                    info!(
                                        %self.endpoint,
                                        status = resp.status,
                                        peer_logical_id,
                                        has_upgrade = inner.upgrade.is_some(),
                                        "Received LogiConnResponse for com.xiaomi.mirror:cast over BLE GATT"
                                    );
                                    if resp.status != 0 {
                                        bail!(
                                            "Phone rejected MirrorCast BLE->P2P channel (status={})",
                                            resp.status
                                        );
                                    }
                                    if inner
                                        .upgrade
                                        .as_ref()
                                        .is_none_or(|u| u.server_query.is_none())
                                    {
                                        let ack_inner =
                                            crate::continuity::netbus::routes::accepted_response_ack();
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            cast_local_id,
                                            peer_logical_id,
                                            logi_conn_id_cast,
                                            &ack_inner,
                                            auth_state.active_keys.as_ref(),
                                        ) {
                                            if let Ok(packet) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = self.write_payload(&packet).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                if let Some(auth_reply) = auth_state.receive(&auth) {
                                    let (route_local_id, route_peer_id, route_conn_id) =
                                        crate::continuity::netbus::ble_session::reply_route(
                                            &logi,
                                            is_mc_frame,
                                            cast_local_id,
                                        );
                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                        route_local_id,
                                        route_peer_id,
                                        route_conn_id,
                                        &auth_reply,
                                        None,
                                    ) {
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &frame_bytes,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                }
                                if let Some(sk) = auth_state.completed_key() {
                                    learned_d2d = Some((sk, auth_state.peer_key_index));
                                    let keys = DirectionalD2dKeys::from_shared_session_key(sk);
                                    let (route_local_id, route_peer_id, route_conn_id) =
                                        crate::continuity::netbus::ble_session::reply_route(
                                            &logi,
                                            is_mc_frame,
                                            cast_local_id,
                                        );
                                    let req_in = if open_mc_first && route_local_id == 1 {
                                        crate::continuity::netbus::ble_session::message_center_request(true)
                                    } else {
                                        build_cast_request_inner(&channel)
                                    };
                                    if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                        route_local_id,
                                        route_peer_id,
                                        route_conn_id,
                                        &req_in,
                                        Some(&keys),
                                    ) {
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &frame_bytes,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                    auth_state.active_keys = Some(keys);
                                }
                            }
                            Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                if sync_info.device_key == 0 {
                                    if let Some(auth_frame) = auth_state.start_from_sync(true) {
                                        let (route_local_id, route_peer_id, route_conn_id) =
                                            crate::continuity::netbus::ble_session::reply_route(
                                                &logi,
                                                is_mc_frame,
                                                cast_local_id,
                                            );
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            route_local_id,
                                            route_peer_id,
                                            route_conn_id,
                                            &auth_frame,
                                            None,
                                        ) {
                                            if let Ok(packet) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = self.write_payload(&packet).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                warn!(
                                    %self.endpoint,
                                    local_id = logi.local_id,
                                    remote_id = logi.remote_id,
                                    status = disc.status,
                                    reason = %disc.reason,
                                    "Mirror BLE->P2P logical route disconnected"
                                );
                                if is_mc_frame && !cast_route_requested {
                                    if !p2p.p2p_upgrade_allowed_for_service(
                                        false, false,
                                    ) {
                                        bail!("局域网连接不可达，且本机不支持或已禁用 Wi-Fi Direct (P2P) 投屏回退");
                                    }
                                    cast_route_requested = true;
                                    if let Some(update_pkt) = &phys_update_packet {
                                        let _ = self.write_payload(update_pkt).await;
                                        sleep(Duration::from_millis(40)).await;
                                    }
                                    if let (Some(keys), Some(cred)) =
                                        (auth_state.active_keys.as_ref(), local_cred)
                                    {
                                        if let Some(pkt) = send_cast_route_sync_info(
                                            keys,
                                            cred,
                                            auth_state.peer_key_index,
                                        ) {
                                            info!(
                                                %self.endpoint,
                                                "Requesting com.xiaomi.mirror:cast with Wi-Fi Direct (P2P) ServerQuery after MC disconnect"
                                            );
                                            let _ = self.write_payload(&pkt).await;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        warn!(
            %self.endpoint,
            "Timed out waiting for phone Wi-Fi Direct P2P Group Owner config over BLE GATT"
        );
        bail!("Timed out waiting for phone Wi-Fi Direct P2P Group Owner config over BLE GATT")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::transport::p2p::P2pPreference;

    #[test]
    fn should_use_ble_lan_shortcut_filters_failed_subnet_p2p_and_policies() {
        let lan_ep: SocketAddr = "10.20.30.40:60109".parse().unwrap();
        let rotated_port_ep: SocketAddr = "10.20.30.40:60110".parse().unwrap();
        let p2p_ep: SocketAddr = "192.168.49.1:60109".parse().unwrap();

        assert!(should_use_ble_lan_shortcut(
            lan_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(Vec::new()),
        ));
        // 刚刚失败过的同一局域网端口应被跳过，以进入 P2P 建组流程
        assert!(!should_use_ble_lan_shortcut(
            lan_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(vec![lan_ep]),
        ));
        // 同 IP 但端口变化（例如手机重启服务）仍允许先走新 LAN 端口
        assert!(should_use_ble_lan_shortcut(
            rotated_port_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(vec![lan_ep]),
        ));
        // 跨网段私网地址不允许按 LAN 短路
        assert!(!should_use_ble_lan_shortcut(
            lan_ep,
            false,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(Vec::new()),
        ));
        // P2P 固定子网 192.168.49.1 不是局域网地址
        assert!(!should_use_ble_lan_shortcut(
            p2p_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(Vec::new()),
        ));
        // 显式 ForceP2p 或 Always 时跳过 LAN 短路
        assert!(!should_use_ble_lan_shortcut(
            lan_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::ForceP2p,
        ));
        assert!(!should_use_ble_lan_shortcut(
            lan_ep,
            true,
            P2pPreference::Always,
            &BleMirrorLanPolicy::AllowExcept(Vec::new()),
        ));
    }
}
