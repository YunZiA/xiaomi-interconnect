//! P2P 升级后的物理 KCP 会话、逻辑引入与业务数据通道生命周期。

use super::connect_to_phone_p2p_group;
use super::P2pHandoffKey;
use crate::continuity::{
    channel_rpc::ChannelBusinessContext,
    netbus::{peer::PeerIdentity, service::{supported_logical_service, SupportedLogicalService}},
};
use anyhow::Context;
use std::{sync::Mutex, time::Duration};
use tracing::{debug, info, warn};


/// 在后台完成 GO 入组、KCP 会话和逻辑引入，并持有网络恢复守卫直至业务传输结束。
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_p2p_client_upgrade_worker(
    data_dir: std::path::PathBuf,
    available: crate::continuity::wire::netbus_frame::LogiConnServerAvailableFrame,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    p2p_allowed: bool,
    local_short_id: String,
    local_did: String,
    local_device_name: String,
    account_uid: String,
    keys: crate::continuity::auth::d2d_cipher::DirectionalD2dKeys,
    handoff_key: Option<P2pHandoffKey>,
    primary_service_name: Option<String>,
    authenticated_peer: Option<PeerIdentity>,
    authenticated_account: Option<String>,
    channel_server: Option<crate::continuity::channel_rpc::ChannelRpcServer>,
    bindings: &crate::continuity::session::bindings::SessionBindings,
) {
    // 只携带升级会话需要的已装配业务能力；不查询全局宿主。
    let socket_worker = bindings.socket_worker.clone();
    let client_channels = bindings.client_channels.clone();
    let inline_business = bindings.inline_business.clone();
    let transport = bindings.p2p.clone();
    let pending = handoff_key.as_ref().and_then(|key| transport.handoff.take_pending_route(key));
    let primary_service_name = primary_service_name.or_else(|| pending.as_ref().map(|route| route.service_name.clone()));
    let primary_service = primary_service_name.as_deref().and_then(supported_logical_service);
    let channel_server = channel_server.or_else(|| pending.and_then(|route| route.server));
    let channel_server_slot = std::sync::Arc::new(Mutex::new(channel_server));
    if transport.stop.is_stopped() || !p2p_allowed || !transport.policy.p2p_supported() || primary_service.is_none() {
        if let Some(server) = channel_server_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            if let Some(key) = handoff_key { transport.handoff.remember_failed_p2p_channel_server(key, server); }
        }
        warn!(
            logi_conn_id,
            p2p_allowed,
            "Wi-Fi Direct upgrade unavailable or disabled; falling back to the existing WLAN route"
        );
        return;
    }
    let worker_server_slot = std::sync::Arc::clone(&channel_server_slot);
    let transport_worker = transport.clone();
    let worker_handoff_key = handoff_key.clone();
    let thread_result = std::thread::Builder::new()
        .name(format!("xiaomi-p2p-upg-{logi_conn_id}"))
        .spawn(move || {
            let transport = transport_worker;
            let handoff_key = worker_handoff_key;
            let primary_service_name = primary_service_name.expect("已检查主路由服务");
            let primary_service = primary_service.expect("已检查主路由服务");
            let is_primary_mishare = matches!(primary_service, SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare);
            let authenticated_account = authenticated_account.filter(|verified| authenticated_peer.is_some() && verified == &account_uid);
            let business_context = |service_name: &str, endpoint: std::net::SocketAddr| authenticated_peer.as_ref().map(|peer| ChannelBusinessContext {
                peer: PeerIdentity { endpoint: Some(endpoint), ..peer.clone() },
                service_name: service_name.into(),
                authenticated_account: authenticated_account.clone().unwrap_or_default(),
                stop: transport.stop.clone(),
                medium: interconnect_core::sdk::MediumKind::WifiP2p,
            });
            let mut channel_server = worker_server_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let res = (|| -> anyhow::Result<()> {
                let server_cfg = available
                    .server_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing server_config"))?;
                let p2p_cfg = server_cfg
                    .wifi_p2p_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing wifi_p2p_config"))?;
                let kcp_srv = p2p_cfg
                    .kcp_server
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("WifiP2pConfig missing kcp_server"))?;
                let remote_ip: std::net::IpAddr = kcp_srv
                    .ip_addr
                    .trim()
                    .parse()
                    .context("parse P2P KCP server IP")?;
                let remote_port = u16::try_from(kcp_srv.port).context("invalid P2P KCP port")?;
                let remote_addr = std::net::SocketAddr::new(remote_ip, remote_port);

                let association = connect_to_phone_p2p_group(transport.policy.driver(), p2p_cfg, transport.stop.clone())?;
                let local_p2p_ip = association.local_addr.to_string();
                let _join_guard = association.guard;
                let wifi_mac = transport.policy.local_wifi_info().mac_addr;

                // 在 P2P 网段连接对端声明的 KCP 端点。
                let mut session = {
                    let mut last_err = None;
                    let mut connected = None;
                    for _ in 0..20 {
                        transport.stop.check()?;
                        match crate::continuity::wire::kcp::XiaomiKcpSession::connect(remote_addr) {
                            Ok(s) => {
                                connected = Some(s);
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                std::thread::sleep(Duration::from_millis(250));
                            }
                        }
                    }
                    connected.ok_or_else(|| {
                        last_err.unwrap_or_else(|| anyhow::anyhow!("P2P KCP connect failed"))
                    })?
                };

                // 发起 P2P 物理设备信息同步。
                let uid_hash_hex = if !account_uid.is_empty() {
                    hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(
                        &account_uid,
                    ))
                } else {
                    String::new()
                };
                let phys_req =
                    crate::continuity::wire::netbus_frame::PhysConnSyncDeviceInfoRequestFrame {
                        timestamp_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(1),
                        device_info: Some(crate::continuity::wire::netbus_frame::DeviceInfo {
                            field1_unknown: 0,
                            device_id: local_short_id.clone(),
                            has_temp_device_id: !uid_hash_hex.is_empty(),
                            temp_device_id: uid_hash_hex,
                            device_type: 4,
                            device_name: local_device_name.clone(),
                            field7_unknown: 0,
                            field8_unknown: String::new(),
                            group_id: 0,
                            wifi_capabilities: Some(
                                crate::continuity::wire::netbus_frame::WifiCapabilites {
                                    value: transport.policy.wifi_capabilities(Some(false)),
                                },
                            ),
                            field11_unknown: None,
                            field12_unknown: None,
                            field13_unknown: 0,
                            field14_unknown: 0,
                            field15_unknown: String::new(),
                            field16_unknown: String::new(),
                        }),
                        local_medium_type: 32,
                        conn_private_data: Vec::new(),
                        request_medium_group: 32,
                        network_infos: vec![crate::continuity::wire::netbus_frame::NetworkInfo {
                            medium_type: 32,
                            state: 0,
                            connected: true,
                            is_owner: Some(crate::continuity::wire::netbus_frame::OptionalBool {
                                value: false,
                            }),
                        }],
                        ext_options: Some(
                            crate::continuity::wire::netbus_frame::PhysConnExtOptions {
                                exclusive_conn: Some(
                                    crate::continuity::wire::netbus_frame::OptionalBool {
                                        value: false,
                                    },
                                ),
                            },
                        ),
                    };
                let phys_frame =
                    crate::continuity::wire::netbus_frame::build_miconnect_physical_sync_request(
                        1, phys_req,
                    )?;
                let phys_pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                    &phys_frame,
                )?;
                session.send_message(&phys_pkt)?;

                // 最多等待 4 秒物理同步响应。
                let phys_deadline = std::time::Instant::now() + Duration::from_secs(4);
                while std::time::Instant::now() < phys_deadline {
                    transport.stop.check()?;
                    if let Ok(msg) = session.receive_message(Duration::from_millis(250)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL
                            {
                                break;
                            }
                        }
                    }
                }

                // 发送 ClientIntroduction（frame_type = 3）。
                let intro_upgrade =
                    crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                        frame_type: 3, // ClientIntroduction
                        server_available: None,
                        server_query: None,
                        client_introduction: Some(
                            crate::continuity::wire::netbus_frame::LogiConnClientIntroductionFrame {
                                device_id: local_short_id.clone(),
                                private_data: Vec::new(),
                                need_ack: true,
                                ip_addr: local_p2p_ip.clone(),
                                client_config: Some(
                                    crate::continuity::wire::netbus_frame::ConnectMediumClientConfig {
                                        medium_type: 32,
                                        frequency: p2p_cfg.channel,
                                        band_or_cap: transport.policy.wifi_capabilities(Some(false)),
                                        mac_addr: wifi_mac.clone(),
                                        wlan_info: String::new(),
                                    },
                                ),
                            },
                        ),
                        client_introduction_ack: None,
                    };
                let intro_inner =
                    crate::continuity::wire::netbus_frame::upgrade_inner_frame(intro_upgrade);
                let outer =
                    crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(
                        local_id,
                        0,
                        logi_conn_id,
                        &intro_inner,
                        Some(&keys),
                    )?;
                let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                    &outer,
                )?;
                session.send_message(&pkt)?;
                info!(
                    logi_conn_id,
                    %remote_addr,
                    %local_p2p_ip,
                    "Sent P2P ClientIntroduction on upgraded KCP session"
                );

                // 等待 ClientIntroductionAck，取得 P2P 链路上的对端路由 ID。
                let mut peer_id_on_p2p = 0_u8;
                let ack_deadline = std::time::Instant::now() + Duration::from_millis(1500);
                while std::time::Instant::now() < ack_deadline {
                    transport.stop.check()?;
                    if let Ok(msg) = session.receive_message(Duration::from_millis(150)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL
                            {
                                if let Ok(mc) = crate::continuity::wire::netbus_frame::decode_miconnect_frame(tp.payload) {
                                    if let Some(v0) = mc.frame_v0 {
                                        for l in &v0.logi_conn_frames {
                                            if l.logi_conn_id == logi_conn_id && l.local_id != 0 {
                                                peer_id_on_p2p = l.local_id as u8;
                                            }
                                        }
                                    }
                                }
                                info!(logi_conn_id, peer_id_on_p2p, "Received ClientIntroductionAck on P2P KCP session");
                                break;
                            }
                        }
                    }
                }
                if peer_id_on_p2p == 0 {
                    peer_id_on_p2p = peer_id.max(1);
                }

                let mut active_channel_server = channel_server.take();
                let mut secondary_servers = std::collections::HashMap::new();
                if let Some(srv) = &mut active_channel_server {
                    let open_resp = srv.open_response()?;
                    let connected =
                        crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                            peer_id_on_p2p, &open_resp, &keys,
                        )?;
                    let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                        &connected,
                    )?;
                    session.send_message(&pkt)?;
                    srv.start_socket_worker_for(socket_worker.clone(), business_context(&primary_service_name, remote_addr))?;
                    info!(logi_conn_id, "Sent MiShare ResponseOfPeerPort over P2P KCP session");
                }
                let local_group_cred =
                    crate::continuity::identity::bootstrap::load_enrolled_identity(
                        &data_dir,
                    )
                    .ok()
                    // 入组可能较慢，不得把期间切换的新账号身份发送至旧会话。
                    .filter(|id| id.uid == account_uid && id.did == local_did)
                    .and_then(|id| {
                        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(&id).ok()
                    })
                    .map(|cred| {
                        use prost::Message as _;
                        crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                            trusted_types:
                                crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                            same_account_credential: cred,
                            ..Default::default()
                        }
                        .encode_to_vec()
                    });
                let mut next_sec_local_id = local_id.saturating_add(1).max(2);
                // 互传会话按逻辑/业务空闲存活，收到主路由 Disconnect 立即退出并恢复原 Wi-Fi；
                // 妙享投屏（`!is_primary_mishare` 或存在活跃投屏窗口）期间音视频与控制包走独立端口，
                // 物理保活帧同样续期 `idle_deadline`，防止投屏 15 秒后误拆 P2P 网卡。
                const P2P_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
                const P2P_MAX_SESSION: Duration = Duration::from_secs(30 * 60);
                let session_started = std::time::Instant::now();
                let mut idle_deadline = session_started + P2P_IDLE_TIMEOUT;
                'keep_alive: while std::time::Instant::now() < idle_deadline
                    && session_started.elapsed() < P2P_MAX_SESSION
                    && !transport.stop.is_stopped()
                {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(250)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            match tp.data_type {
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                                    if let Ok(mc) = crate::continuity::wire::netbus_frame::decode_miconnect_frame(tp.payload) {
                                        if let Some(v0) = &mc.frame_v0 {
                                            if let Some(phys) = &v0.phys_conn_frame {
                                                if let Some(crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::KeepAliveRequest(req)) = &phys.frame {
                                                    if !is_primary_mishare
                                                        || client_channels.keeps_link_alive()
                                                    {
                                                        idle_deadline = std::time::Instant::now()
                                                            + P2P_IDLE_TIMEOUT;
                                                    }
                                                    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                                                    if let Ok(resp_frame) = crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_response(req, now_ms) {
                                                        if let Ok(resp_pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                            crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                                                            &resp_frame,
                                                        ) {
                                                            let _ = session.send_message(&resp_pkt);
                                                            debug!(logi_conn_id, "Responded to phone P2P physical keepalive");
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                                    idle_deadline = std::time::Instant::now() + P2P_IDLE_TIMEOUT;
                                    if let Ok(mc) =
                                        crate::continuity::wire::netbus_frame::decode_miconnect_frame(
                                            tp.payload,
                                        )
                                    {
                                        if let Some(v0) = &mc.frame_v0 {
                                            for logi in &v0.logi_conn_frames {
                                                let cur_logi_id = logi.logi_conn_id;
                                                let peer_logi_id = logi.local_id as u8;
                                                if cur_logi_id == logi_conn_id && peer_logi_id != 0 {
                                                    peer_id_on_p2p = peer_logi_id;
                                                }
                                                if let Ok(in_f) = crate::continuity::wire::logical_channel::decode_protocol_logical_frame(logi, Some(&keys)) {
                                                    match &in_f.frame {
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::SyncInfo(si)) => {
                                                            let sec_local_id = next_sec_local_id;
                                                            next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                            if next_sec_local_id == local_id {
                                                                next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                            }
                                                            if let Some(cred) = local_group_cred.as_deref() {
                                                                if let Ok(recip) = crate::continuity::session::shared_routes::encode_quick_reciprocal_sync_info(
                                                                    sec_local_id,
                                                                    peer_logi_id,
                                                                    cur_logi_id,
                                                                    &account_uid,
                                                                    &si.service_name,
                                                                    si.device_key.max(1),
                                                                    cred,
                                                                    &keys,
                                                                    si.timeout,
                                                                    si.trust_level,
                                                                ) {
                                                                    if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                                        &recip,
                                                                    ) {
                                                                        let _ = session.send_message(&pkt);
                                                                    }
                                                                }
                                                            }
                                                            let mut req_priv = Vec::new();
                                                            let mut svc_name = si.service_name.clone();
                                                            if let Ok(pt) = keys.open_inbound(&si.field8_unknown) {
                                                                if let Ok(emb) = crate::continuity::wire::netbus_frame::decode_logi_conn_inner_frame(&pt) {
                                                                    if let Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Request(req)) = emb.frame {
                                                                        req_priv = req.private_data;
                                                                        svc_name = req.service_name;
                                                                    }
                                                                }
                                                            }
                                                            let Some(service) = supported_logical_service(&svc_name) else { continue; };
                                                            let is_mishare = matches!(service, SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare);
                                                            let resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                                crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                                    status: 0,
                                                                    private_data: Vec::new(),
                                                                    field3_enabled: true,
                                                                    tunnel_capacity: None,
                                                                    description: String::new(),
                                                                }
                                                            );
                                                            if let Ok(outer) = crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(sec_local_id, peer_logi_id, cur_logi_id, &resp, Some(&keys)) {
                                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                                    let _ = session.send_message(&pkt);
                                                                }
                                                            }
                                                            if !req_priv.is_empty() {
                                                                if let Ok(mut srv) = crate::continuity::channel_rpc::ChannelRpcServer::from_connection_private_data_for_service(&req_priv, is_mishare) {
                                                                    if let Ok(open_resp) = srv.open_response() {
                                                                        if let Ok(connected) = crate::continuity::wire::logical_channel::encode_connected_payload_v2(peer_logi_id, &open_resp, &keys) {
                                                                            if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected) {
                                                                                let _ = session.send_message(&pkt);
                                                                            }
                                                                        }
                                                                        let _ = srv.start_socket_worker_for(socket_worker.clone(), business_context(&svc_name, remote_addr));
                                                                        if cur_logi_id == logi_conn_id {
                                                                            active_channel_server = Some(srv);
                                                                        } else {
                                                                            secondary_servers.insert(cur_logi_id, srv);
                                                                        }
                                                                        info!(cur_logi_id, sec_local_id, svc = %svc_name, "Accepted secondary P2P SyncInfo route and started socket channel");
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Request(req)) => {
                                                            let route_lid = if cur_logi_id == logi_conn_id {
                                                                local_id
                                                            } else {
                                                                let id = next_sec_local_id;
                                                                next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                                id
                                                            };
                                                            let svc_name = if req.service_name.is_empty() && cur_logi_id == logi_conn_id {
                                                                &primary_service_name
                                                            } else {
                                                                &req.service_name
                                                            };
                                                            let Some(service) = supported_logical_service(svc_name) else { continue; };
                                                            let is_mishare = matches!(service, SupportedLogicalService::MiShare | SupportedLogicalService::CrossFileShare);
                                                            let resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                                crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                                    status: 0,
                                                                    private_data: Vec::new(),
                                                                    field3_enabled: true,
                                                                    tunnel_capacity: None,
                                                                    description: String::new(),
                                                                }
                                                            );
                                                            if let Ok(outer) = crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(route_lid, peer_logi_id, cur_logi_id, &resp, Some(&keys)) {
                                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                                    let _ = session.send_message(&pkt);
                                                                }
                                                            }
                                                            if !req.private_data.is_empty() {
                                                                if let Ok(mut srv) = crate::continuity::channel_rpc::ChannelRpcServer::from_connection_private_data_for_service(&req.private_data, is_mishare) {
                                                                    if let Ok(open_resp) = srv.open_response() {
                                                                        if let Ok(connected) = crate::continuity::wire::logical_channel::encode_connected_payload_v2(peer_logi_id, &open_resp, &keys) {
                                                                            if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected) {
                                                                                let _ = session.send_message(&pkt);
                                                                            }
                                                                        }
                                                                        let _ = srv.start_socket_worker_for(socket_worker.clone(), business_context(svc_name, remote_addr));
                                                                        if cur_logi_id == logi_conn_id {
                                                                            active_channel_server = Some(srv);
                                                                        } else {
                                                                            secondary_servers.insert(cur_logi_id, srv);
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            info!(cur_logi_id, "Accepted P2P Request frame from phone");
                                                        }
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Disconnect(_)) => {
                                                            if cur_logi_id == logi_conn_id || cur_logi_id == 0 {
                                                                info!(cur_logi_id, "Phone closed primary P2P logical route");
                                                                break 'keep_alive;
                                                            }
                                                            secondary_servers.remove(&cur_logi_id);
                                                            info!(
                                                                cur_logi_id,
                                                                primary = logi_conn_id,
                                                                "Phone closed secondary P2P logical route; keeping primary P2P session alive"
                                                            );
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                | crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                                    idle_deadline = std::time::Instant::now() + P2P_IDLE_TIMEOUT;
                                    let decoded = if tp.data_type
                                        == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                    {
                                        crate::continuity::wire::logical_channel::decode_connected_payload(
                                            tp.payload,
                                            &keys,
                                        )
                                    } else {
                                        crate::continuity::wire::logical_channel::decode_connected_raw_payload_v2(
                                            tp.payload,
                                            &keys,
                                        )
                                        .or_else(|_| {
                                            crate::continuity::wire::logical_channel::decode_connected_payload_v2(
                                                tp.payload,
                                                &keys,
                                            )
                                        })
                                    };
                                    if let Ok((dest, plaintext)) = decoded {
                                        if dest != local_id { continue; }
                                        let send_payload = |session: &mut crate::continuity::wire::kcp::XiaomiKcpSession, body: &[u8]| {
                                            let encoded = if tp.data_type
                                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                            {
                                                crate::continuity::wire::logical_channel::encode_connected_payload(
                                                    peer_id_on_p2p,
                                                    body,
                                                    &keys,
                                                )
                                            } else {
                                                crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                    peer_id_on_p2p,
                                                    body,
                                                    &keys,
                                                )
                                            };
                                            if let Ok(connected) = encoded {
                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                    tp.data_type,
                                                    &connected,
                                                ) {
                                                    let _ = session.send_message(&pkt);
                                                }
                                            }
                                        };
                                        if let Ok(Some(mut new_server)) =
                                            crate::continuity::channel_rpc::ChannelRpcServer::from_channel_protocol_request(
                                                &plaintext,
                                                is_primary_mishare,
                                            )
                                        {
                                            if let Ok(open_resp) = new_server.open_response() {
                                                send_payload(&mut session, &open_resp);
                                                let _ = new_server.start_socket_worker_for(socket_worker.clone(), business_context(&primary_service_name, remote_addr));
                                                info!(
                                                    logi_conn_id,
                                                    "Opened MiShare channel server from P2P ChannelProtocol request"
                                                );
                                            }
                                            active_channel_server = Some(new_server);
                                            continue;
                                        }
                                        let (payload_to_handle, is_proxy_external_data) =
                                            if let Some(inner_pt) = active_channel_server
                                                .as_ref()
                                                .and_then(|s| s.decode_external_data(&plaintext))
                                            {
                                                (inner_pt, true)
                                            } else {
                                                (plaintext, false)
                                            };
                                        // 当前正文仅属于 primary local_id；不使用次级路由的服务名分派。
                                        if let Some(resp) = inline_business.dispatch(
                                            crate::continuity::session::inline_business::InlineRouteContext {
                                                service_name: &primary_service_name,
                                                peer: authenticated_peer.as_ref(),
                                                authenticated_account: authenticated_account.as_deref(),
                                                channel_id: logi_conn_id,
                                                medium: interconnect_core::sdk::MediumKind::WifiP2p,
                                            },
                                            &payload_to_handle,
                                            || crate::continuity::session::confirmation_liveness::route_alive(
                                                &mut session, &keys, local_id, logi_conn_id, &transport.stop,
                                            ),
                                        )
                                        {
                                            if is_proxy_external_data {
                                                if let Some(srv) = &active_channel_server {
                                                    if let Ok(packets) = srv.encode_external_data_packets(&resp) {
                                                        for pkt_body in packets {
                                                            send_payload(&mut session, &pkt_body);
                                                        }
                                                        continue;
                                                    }
                                                }
                                            }
                                            send_payload(&mut session, &resp);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(err) = res {
                if let Some(server) = channel_server.take() {
                    if let Some(key) = handoff_key {
                        transport.handoff.remember_failed_p2p_channel_server(key, server);
                    }
                }
                warn!(logi_conn_id, ?err, "P2P client upgrade worker failed");
            }
        });
    if let Err(error) = thread_result {
        if let Some(server) = channel_server_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            if let Some(key) = handoff_key {
                transport.handoff.remember_failed_p2p_channel_server(key, server);
            }
        }
        warn!(logi_conn_id, %error, "Failed to start P2P client upgrade worker; falling back to WLAN");
    }
}
