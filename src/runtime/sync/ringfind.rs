//! Outbound RingFind (`com.milink.service:shared_channel`) device alert routing (WLAN KCP + BLE GATT).

//! sync operations on an explicitly owned runtime.

use crate::runtime::Runtime;
use super::{
    fallback_persisted_kcp_addr, load_peer_d2d_key, peer_did_for_short_id, select_freshest_d2d,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::sync::Arc;


impl Runtime {
    pub(crate) fn send_xiaomi_ringfind(self: &Arc<Self>, target_device_id: &str, start: bool) {
        let dev_id_upper = target_device_id.trim().to_ascii_uppercase();
        let kcp_route_available = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .contains(&dev_id_upper);
        let mut sent_to_kcp = false;
        if kcp_route_available {
            let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
            if self.inbound_service_is_running(&mut slot) {
                sent_to_kcp = crate::runtime::service_bus::send_service_command(
                    crate::runtime::service_bus::XiaomiClipboardCommand::RingFind {
                        target_device_id: target_device_id.to_owned(),
                        start,
                    },
                );
            }
        }

        // `send_service_command` confirms enqueue only; recheck route state before skipping BLE.
        let kcp_route_still_available = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .contains(&dev_id_upper);
        if sent_to_kcp && kcp_route_still_available {
            tracing::info!(%dev_id_upper, "Queued RingFind command over live WLAN KCP session");
            return;
        }
        if kcp_route_available {
            tracing::warn!(
                %dev_id_upper,
                sent_to_kcp,
                kcp_route_still_available,
                "RingFind KCP enqueue failed or route closed before confirmation; trying BLE"
            );
        }
        // KCP 路由或命令总线不可用时，start 与 stop 都尝试走 BLE。
        let ble_addr = self
            .transport
            .ble_device_addresses
            .lock()
            .unwrap()
            .get(&dev_id_upper)
            .copied();
        let adapter = self.ble_adapter();
        let has_adapter = adapter.is_some();
        if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
            let runtime = Arc::clone(self);
            std::thread::Builder::new()
                .name("xiaomi-ble-ringfind".into())
                .spawn(move || {
                    tracing::info!(%addr, %dev_id_upper, start, "Starting BLE GATT RingFind command");
                    let data_dir = runtime.config.data_dir.clone();
                    let live_d2d = runtime
                        .transport
                        .ble_learned_d2d
                        .lock()
                        .unwrap()
                        .get(&dev_id_upper)
                        .copied();
                    let peer_did = peer_did_for_short_id(&data_dir, &dev_id_upper);
                    let disk_d2d = peer_did
                        .as_deref()
                        .and_then(|did| load_peer_d2d_key(&data_dir, did));
                    let d2d = select_freshest_d2d(live_d2d, disk_d2d);
                    let d2d_keys = d2d.map(|(key, _)| {
                        crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key)
                    });
                    let peer_key_index = d2d.map(|(_, idx)| idx);
                    let identity =
                        crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir)
                            .ok();
                    let raw_cred = identity.as_ref().and_then(|id| {
                        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
                    });
                    let local_cred = identity.as_ref().zip(raw_cred.as_ref()).map(|(id, cred)| {
                        use prost::Message as _;
                        let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                            trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                            same_account_credential: cred.clone(),
                            ..Default::default()
                        }
                        .encode_to_vec();
                        (id.uid.clone(), group_cred)
                    });
                    let local_device_info = identity.as_ref().zip(raw_cred).map(|(id, cred)| {
                        runtime.build_local_trusted_device_info(id, cred)
                    });
                    let ts = chrono::Utc::now().timestamp_millis().to_string();
                    let uid_str = identity
                        .as_ref()
                        .map(|id| id.uid.clone())
                        .unwrap_or_else(|| crate::paths::platform_name().to_string());
                    let ring_pkt = if start {
                        crate::services::ringfind::packet::RingFindPacket::StartRing {
                            user_name: uid_str,
                            device_name: runtime.device_name(),
                            timestamp: ts,
                        }
                    } else {
                        crate::services::ringfind::packet::RingFindPacket::StopRing {
                            timestamp: ts,
                        }
                    };
                    let wrapped_pkt =
                        crate::services::shared_channel::protocol::wrap_caller_payload(
                            crate::services::shared_channel::protocol::CALLER_RINGFIND,
                            &ring_pkt.encode(),
                        );
                    let dev_name = runtime.device_name();
                    let rf_impl = runtime.plugin_host.ringfind.impl_handle();
                    let res = crate::runtime::async_rt::block_on(async move {
                        crate::bluetooth::gatt_client::GattClient::send_ringfind_command(
                            adapter,
                            addr,
                            &dev_name,
                            wrapped_pkt,
                            d2d_keys,
                            peer_key_index,
                            local_cred,
                            identity,
                            local_device_info,
                            rf_impl,
                        )
                        .await
                    });
                    {
                        match &res {
                            Ok(_) => tracing::info!(%addr, %dev_id_upper, start, "BLE GATT RingFind command completed"),
                            Err(err) => tracing::warn!(%addr, %dev_id_upper, ?err, "BLE GATT RingFind command failed"),
                        }
                        if let Ok(Some(new_d2d)) = res {
                            runtime
                                .transport
                                .ble_learned_d2d
                                .lock()
                                .unwrap()
                                .insert(dev_id_upper, new_d2d);
                        }
                    }
                })
                .ok();
        } else {
            tracing::warn!(
                %dev_id_upper,
                has_address = ble_addr.is_some(),
                has_adapter,
                "RingFind 没有可用的 BLE 路由（设备尚未被广播观测到或 BLE 运行时未启动）"
            );
        }
    }

    pub(crate) fn send_xiaomi_mirror_cast(
        self: &Arc<Self>,
        target_device_id: &str,
        start: bool,
    ) -> bool {
        let mut sent_to_kcp = false;
        {
            let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
            if self.inbound_service_is_running(&mut slot) {
                sent_to_kcp = crate::runtime::service_bus::send_service_command(
                    crate::runtime::service_bus::XiaomiClipboardCommand::MirrorCast {
                        target_device_id: target_device_id.to_owned(),
                        start,
                    },
                );
            }
        }
        if !start {
            return sent_to_kcp;
        }
        if sent_to_kcp {
            tracing::info!(
                %target_device_id,
                "Queued MirrorCast command over active KCP session; fallback KCP initiator armed"
            );
        }
        let runtime = Arc::clone(self);
        let target = target_device_id.trim().to_string();
        std::thread::Builder::new()
            .name("xiaomi-mirror-kcp-initiator".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(800));
                if runtime.plugin_host.cast.is_device_active(&target)
                    || runtime.plugin_host.mirror_cast.has_session_for(&target)
                    || runtime
                        .plugin_host
                        .mirror_cast
                        .is_subroute_opening(&target, std::time::Duration::from_secs(15))
                {
                    tracing::info!(
                        %target,
                        "Active KCP session already handling MirrorCast subroute; skipping fallback KCP initiator"
                    );
                    return;
                }
                if let Err(err) = runtime.start_mirror_via_continuity_kcp(&target) {
                    tracing::warn!(%target, ?err, "Direct Continuity KCP mirror cast initiation failed");
                }
            })
            .ok();
        true
    }

    fn start_mirror_via_continuity_kcp(self: &Arc<Self>, target: &str) -> anyhow::Result<()> {
        use anyhow::{bail, Context};
        use prost::Message as _;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
        use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
        use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
        use crate::continuity::channel_rpc::{
            build_negotiation_request, decode_channel_protocol, encode_encrypted_fragments,
            parse_negotiation_response, unwrap_packet_bytes, wrap_packet_bytes,
            ResponseOfPeerPort, UniversalClipboardChannelClient, CHANNEL_FRAGMENT_PLAINTEXT_LEN,
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
        };
        use crate::continuity::wire::kcp::XiaomiKcpSession;
        use crate::continuity::wire::logical_channel::{
            decode_connected_payload, decode_connected_raw_payload_v2,
            decode_protocol_logical_frame, decode_typed_module_payload,
            encode_connected_module_payload_v2, encode_protocol_miconnect_frame,
            encode_typed_module_payload, PayloadModule,
        };
        use crate::continuity::wire::netbus_frame::{
            auth_handshake_inner_frame, build_miconnect_logical_frame,
            build_miconnect_physical_sync_request, decode_miconnect_frame,
            decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame, logi_conn_inner_frame,
            request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
            AuthHandshakeFrame, DeviceInfo, LogiConnRequestFrame, LogiConnResponseAckFrame,
            LogiConnSyncInfoFrame, NetworkInfo, OptionalBool, PhysConnExtOptions,
            PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
            TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
        };
        use crate::continuity::wire::sync_frame::{
            build_device_info_reply, build_device_info_sync, parse_device_info_exchange,
            DeviceInfoExchange,
        };
        use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
        use crate::services::mirror::protocol::{
            MirrorCastMessage, ProtoScreenAction, ProtoTrust, MIRROR_CAST_FULL_SERVICE_NAME,
            MIRROR_CAST_PACKAGE, MIRROR_CAST_TRUST_LEVEL,
        };

        let devices = self.current_visible_discovered_devices();
        let matched_device = if !target.is_empty() {
            devices.iter().find(|d| {
                d.device_id.eq_ignore_ascii_case(target)
                    || d.device_name.eq_ignore_ascii_case(target)
                    || d.ip_addresses.iter().any(|ip| ip.eq_ignore_ascii_case(target))
            }).cloned()
        } else {
            None
        }
        .or_else(|| {
            devices
                .into_iter()
                .find(|d| !d.ip_addresses.is_empty() && d.kcp_port.is_some())
        })
        .context("No LAN-reachable Xiaomi device found for MirrorCast")?;

        let data_dir = self.config.data_dir.clone();
        let dev_id_upper = matched_device.device_id.trim().to_ascii_uppercase();
        self.plugin_host.mirror_cast.mark_subroute_opening(&dev_id_upper);
        let live_d2d = self
            .transport
            .ble_learned_d2d
            .lock()
            .unwrap()
            .get(&dev_id_upper)
            .copied();
        let peer_did = peer_did_for_short_id(&data_dir, &matched_device.device_id);
        let disk_d2d = peer_did
            .as_deref()
            .and_then(|did| load_peer_d2d_key(&data_dir, did));
        let mut d2d = select_freshest_d2d(live_d2d, disk_d2d);
        let mut d2d_keys = d2d.map(|(key, _)| DirectionalD2dKeys::from_shared_session_key(key));
        let mut peer_key_index = d2d.map(|(_, idx)| idx);
        let identity =
            crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
        let raw_cred = identity.as_ref().and_then(|id| {
            crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
        });
        let local_cred = identity.as_ref().zip(raw_cred.as_ref()).map(|(id, cred)| {
            let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                same_account_credential: cred.clone(),
                ..Default::default()
            }
            .encode_to_vec();
            (id.uid.clone(), group_cred)
        });
        let local_device_info = identity.as_ref().zip(raw_cred).map(|(id, cred)| {
            self.build_local_trusted_device_info(id, cred)
        });

        let mut kcp_addrs = matched_device.kcp_socket_addresses();
        if kcp_addrs.is_empty() {
            if let Some(addr) = fallback_persisted_kcp_addr(&data_dir, &matched_device.device_id) {
                kcp_addrs.push(addr);
            }
        }
        let mut _p2p_join_guard: Option<crate::platform::wifi_p2p::JoinGuard> = None;
        let mut p2p_upgraded_cast: Option<(
            crate::continuity::wire::netbus_frame::WifiP2pConfig,
            String,
            u8,
            u8,
            u32,
            UniversalClipboardChannelClient,
        )> = None;
        let target_kcp_addr = if let Some(&addr) = kcp_addrs.first() {
            addr
        } else {
            // 设备当前无局域网 KCP 端点（仅 BLE 可达），通过 BLE GATT 触发手机创建 Wi-Fi Direct (P2P) GO 组并入组
            let ble_addr = self
                .transport
                .ble_device_addresses
                .lock()
                .unwrap()
                .get(&dev_id_upper)
                .copied();
            let adapter = self.ble_adapter();
            let (Some(addr), Some(adapter)) = (ble_addr, adapter) else {
                bail!(
                    "Device {} has no LAN KCP address and no active BLE route for Wi-Fi Direct P2P",
                    matched_device.device_id
                );
            };
            tracing::info!(
                %addr,
                device_id = %matched_device.device_id,
                "Device has no LAN IP; negotiating Wi-Fi Direct (P2P) Group Owner over BLE GATT for MirrorCast"
            );
            let local_dev_name = self.device_name();
            let d2d_for_ble = d2d_keys.clone();
            let cred_for_ble = local_cred.clone();
            let id_for_ble = identity.clone();
            let info_for_ble = local_device_info.clone();
            let negotiated = crate::runtime::async_rt::block_on(async move {
                crate::bluetooth::gatt_client::GattClient::negotiate_mirror_p2p_over_gatt(
                    adapter,
                    addr,
                    &local_dev_name,
                    d2d_for_ble,
                    peer_key_index,
                    cred_for_ble,
                    id_for_ble,
                    info_for_ble,
                )
                .await
            })?;
            match negotiated {
                crate::bluetooth::gatt_client::MirrorBleNegotiatedEndpoint::Lan {
                    kcp_addr,
                    learned_d2d,
                } => {
                    if let Some(new_d2d) = learned_d2d {
                        self.transport
                            .ble_learned_d2d
                            .lock()
                            .unwrap()
                            .insert(dev_id_upper.clone(), new_d2d);
                        d2d = Some(new_d2d);
                        d2d_keys = Some(DirectionalD2dKeys::from_shared_session_key(new_d2d.0));
                        peer_key_index = Some(new_d2d.1);
                    }
                    let _ = d2d;
                    kcp_addr
                }
                crate::bluetooth::gatt_client::MirrorBleNegotiatedEndpoint::P2p {
                    p2p_config,
                    kcp_addr,
                    cast_local_id,
                    peer_logical_id,
                    logi_conn_id_cast,
                    channel_client,
                    learned_d2d,
                } => {
                    if let Some(new_d2d) = learned_d2d {
                        self.transport
                            .ble_learned_d2d
                            .lock()
                            .unwrap()
                            .insert(dev_id_upper.clone(), new_d2d);
                        d2d = Some(new_d2d);
                        d2d_keys = Some(DirectionalD2dKeys::from_shared_session_key(new_d2d.0));
                        peer_key_index = Some(new_d2d.1);
                    }
                    let _ = d2d;
                    let (local_p2p_ip, guard) =
                        crate::platform::wifi_p2p::connect_to_phone_p2p_group(&p2p_config)
                            .context("Failed to join phone Wi-Fi Direct P2P Group Owner for MirrorCast")?;
                    _p2p_join_guard = guard;
                    p2p_upgraded_cast = Some((
                        p2p_config,
                        local_p2p_ip,
                        cast_local_id,
                        peer_logical_id,
                        logi_conn_id_cast,
                        channel_client,
                    ));
                    kcp_addr
                }
            }
        };
        let local_short_id = identity.as_ref().and_then(|id| {
            let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
            (bytes.len() >= 4).then(|| {
                format!("{:02X}{:02X}{:02X}{:02X}", bytes[0], bytes[1], bytes[2], bytes[3])
            })
        });
        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.as_ref().map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(u)))
            .unwrap_or_default();

        let channel = p2p_upgraded_cast
            .as_ref()
            .map(|(_, _, _, _, _, ch)| ch.clone())
            .unwrap_or_else(UniversalClipboardChannelClient::new);
        let transport_key = channel.transport_key();
        let service_name = MIRROR_CAST_FULL_SERVICE_NAME.to_string();
        let mc_service_name = "00150323".to_string();
        let is_p2p_kcp = !crate::platform::wifi_p2p::addr_is_lan(target_kcp_addr);
        let kcp_conn_type: u32 = if is_p2p_kcp { 32 } else { 128 };
        let kcp_phys_medium: u32 = if is_p2p_kcp { 32 } else { 256 };
        let request_frame = LogiConnRequestFrame {
            further_confirm: true,
            service_name: service_name.clone(),
            private_data: channel.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
            trust_level: MIRROR_CAST_TRUST_LEVEL,
            timeout: 15_000,
            request_conn_type: kcp_conn_type,
            field7_enabled: true,
            options: Vec::new(),
        };
        let request_inner = request_inner_frame(request_frame);
        let request_inner_bytes = encode_logi_conn_inner_frame(&request_inner)?;
        let mc_request_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: mc_service_name.clone(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: kcp_conn_type,
            field7_enabled: true,
            options: Vec::new(),
        });
        let mc_request_inner_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;
        let open_mc_first = local_device_info.is_some();
        let logi_conn_id_mc = (rand::random::<u32>() & 0x7FFF_FFFF).max(101);
        let logi_conn_id = p2p_upgraded_cast
            .as_ref()
            .map(|(_, _, _, _, id, _)| *id)
            .unwrap_or_else(|| logi_conn_id_mc.wrapping_add(1).max(102));
        let first_conn_id = if open_mc_first { logi_conn_id_mc } else { logi_conn_id };
        let conn_private_data = if p2p_upgraded_cast.is_some() {
            Vec::new()
        } else if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys.as_ref(), peer_key_index, local_cred.as_ref())
        {
            let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
                (mc_service_name.clone(), 0x10, &mc_request_inner_bytes)
            } else {
                (service_name.clone(), MIRROR_CAST_TRUST_LEVEL, &request_inner_bytes)
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            let sync_inner = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: if open_mc_first { 10_000 } else { 15_000 },
                trust_level: first_trust,
                device_key: key_idx,
                service_name: first_svc,
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            }))?;
            build_miconnect_logical_frame(1, 0, first_conn_id, false, &sync_inner)?
        } else {
            Vec::new()
        };

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: local_short_id.clone().unwrap_or_else(|| "442F39E7".to_string()),
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name: self.config.device_name.clone(),
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites { value: 0x0078_bcef }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: kcp_phys_medium,
            conn_private_data: conn_private_data.clone(),
            request_medium_group: kcp_conn_type,
            network_infos: vec![NetworkInfo {
                medium_type: kcp_phys_medium,
                state: 0,
                connected: true,
                is_owner: Some(OptionalBool { value: false }),
            }],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };
        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;

        tracing::info!(%target_kcp_addr, "Connecting direct KCP control session for com.xiaomi.mirror:cast");
        let mut ctrl_session = XiaomiKcpSession::connect(target_kcp_addr)
            .context("Failed to connect KCP control session for MirrorCast")?;
        ctrl_session.send_message(&phys_packet)?;

        let identity_for_hs = identity.clone();
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let mut cast_route_requested = !open_mc_first;
        let mut cast_used_auth_handshake = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut peer_port_endpoint: Option<(u16, u32)> = None;
        let ctrl_start = Instant::now();
        let ctrl_deadline = ctrl_start + Duration::from_secs(12);

        while Instant::now() < ctrl_deadline && peer_port_endpoint.is_none() {
            let Ok(msg) = ctrl_session.receive_message(Duration::from_millis(250)) else {
                continue;
            };
            let payload = if let Ok(tp) = decode_trans_packet(&msg) {
                tp.payload
            } else {
                &msg
            };
            let unsealed_buf;
            let channel_bytes = if let Ok((_dest, false, user_data)) =
                decode_phys_reuse_payload_v2(payload)
            {
                user_data
            } else if let Some(keys) = active_d2d_keys.as_ref() {
                if let Ok((_dest, plaintext)) = decode_connected_raw_payload_v2(payload, keys)
                    .or_else(|_| decode_connected_payload(payload, keys))
                {
                    unsealed_buf = plaintext;
                    unsealed_buf.as_slice()
                } else {
                    payload
                }
            } else {
                payload
            };

            if let Ok((PayloadModule::Networking, net_body)) =
                decode_typed_module_payload(channel_bytes)
            {
                if let Ok(exchange) = parse_device_info_exchange(net_body) {
                    if let DeviceInfoExchange::Request { .. } = exchange {
                        if let (Some(dev_info), Some(keys)) =
                            (local_device_info.as_ref(), active_d2d_keys.as_ref())
                        {
                            if let Ok(reply_body) = build_device_info_reply(0, Some(dev_info.clone())) {
                                if let Ok(mod_payload) =
                                    encode_typed_module_payload(PayloadModule::Networking, &reply_body)
                                {
                                    if let Ok(connected) = encode_connected_module_payload_v2(
                                        mc_peer_logical_id,
                                        &mod_payload,
                                        keys,
                                    ) {
                                        if let Ok(tp) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                            &connected,
                                        ) {
                                            let _ = ctrl_session.send_message(&tp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !cast_route_requested {
                        cast_route_requested = true;
                        if let (Some(keys), Some((account_uid, cred))) =
                            (active_d2d_keys.as_ref(), local_cred.as_ref())
                        {
                            if let (Ok(encrypted_request), Ok(encrypted_cred)) = (
                                keys.seal_outbound(&request_inner_bytes),
                                keys.seal_outbound(cred),
                            ) {
                                let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
                                let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                                    timeout: 15_000,
                                    trust_level: MIRROR_CAST_TRUST_LEVEL,
                                    device_key: learned_peer_key_index,
                                    service_name: service_name.clone(),
                                    uid_feature,
                                    encrypted_cred,
                                    field7_unknown: 0,
                                    field8_unknown: encrypted_request,
                                });
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    2,
                                    0,
                                    logi_conn_id,
                                    &sync_info,
                                    None,
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if let Ok(proto) = decode_channel_protocol(channel_bytes) {
                if proto.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
                    if let Ok(resp) = ResponseOfPeerPort::decode(proto.payload) {
                        if resp.status == 0 && resp.port > 0 && resp.port <= u32::from(u16::MAX) {
                            peer_port_endpoint = Some((resp.port as u16, resp.server_channel_id));
                            break;
                        }
                    }
                }
            }

            if let Ok(mc) = decode_miconnect_frame(payload) {
                if let Some(v0) = &mc.frame_v0 {
                    let mut all_logi_frames = v0.logi_conn_frames.clone();
                    if let Some(phys) = &v0.phys_conn_frame {
                        if let Some(
                            crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::SyncDeviceInfoResponse(
                                resp,
                            ),
                        ) = &phys.frame
                        {
                            if !resp.conn_private_data.is_empty() {
                                if let Ok(inner_mc) = decode_miconnect_frame(&resp.conn_private_data) {
                                    if let Some(inner_v0) = inner_mc.frame_v0 {
                                        all_logi_frames.extend(inner_v0.logi_conn_frames);
                                    }
                                }
                            }
                        }
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32
                            && all_logi_frames.is_empty()
                        {
                            if let (
                                Some((p2p_cfg, local_p2p_ip, upg_local_id, upg_peer_id, upg_conn_id, _)),
                                Some(keys),
                            ) = (p2p_upgraded_cast.as_ref(), active_d2d_keys.as_ref())
                            {
                                let (wifi_mac, actual_freq) =
                                    crate::platform::wifi_p2p::local_wifi_mac_and_freq();
                                let intro_freq = if p2p_cfg.channel >= 2400 {
                                    p2p_cfg.channel
                                } else {
                                    actual_freq
                                };
                                let intro_upgrade =
                                    crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                                        frame_type: 3, // ClientIntroduction
                                        server_available: None,
                                        server_query: None,
                                        client_introduction: Some(
                                            crate::continuity::wire::netbus_frame::LogiConnClientIntroductionFrame {
                                                device_id: local_short_id
                                                    .clone()
                                                    .unwrap_or_else(|| "442F39E7".to_string()),
                                                private_data: Vec::new(),
                                                need_ack: true,
                                                ip_addr: local_p2p_ip.clone(),
                                                client_config: Some(
                                                    crate::continuity::wire::netbus_frame::ConnectMediumClientConfig {
                                                        medium_type: 32,
                                                        frequency: intro_freq,
                                                        band_or_cap: crate::platform::wifi_p2p::wifi_capabilities(Some(false)),
                                                        mac_addr: wifi_mac,
                                                        wlan_info: String::new(),
                                                    },
                                                ),
                                            },
                                        ),
                                        client_introduction_ack: None,
                                    };
                                // 1. 发送独立 `LogiConnInnerType::Upgrade (7)` 帧，通知手机 `MediumUpgradeManager`
                                //    取消 8 秒 Wi-Fi Direct P2P GO 升级超时计时器并回传 `ClientIntroductionAck`。
                                let intro_inner =
                                    crate::continuity::wire::netbus_frame::upgrade_inner_frame(
                                        intro_upgrade.clone(),
                                    );
                                if let Ok(outer_upg) = encode_protocol_miconnect_frame(
                                    *upg_local_id,
                                    *upg_peer_id,
                                    *upg_conn_id,
                                    &intro_inner,
                                    Some(keys),
                                ) {
                                    if let Ok(pkt_upg) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer_upg,
                                    ) {
                                        let _ = ctrl_session.send_message(&pkt_upg);
                                    }
                                }
                                // 2. 同时发送 `LogiConnResponseAckFrame` 附带 `ClientIntroduction`，驱动手机
                                //    `LogicalConnection` 状态机进入 Connected 并下发 `ResponseOfPeerPort`。
                                let mut ack_inner =
                                    response_ack_inner_frame(LogiConnResponseAckFrame {
                                        status: 0,
                                        private_data: Vec::new(),
                                        first_sequence: 0,
                                        options: None,
                                    });
                                ack_inner.upgrade = Some(intro_upgrade);
                                if let Ok(outer) = encode_protocol_miconnect_frame(
                                    *upg_local_id,
                                    *upg_peer_id,
                                    *upg_conn_id,
                                    &ack_inner,
                                    Some(keys),
                                ) {
                                    if let Ok(pkt) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &outer,
                                    ) {
                                        tracing::info!(
                                            logi_conn_id = *upg_conn_id,
                                            peer_logical_id = *upg_peer_id,
                                            %local_p2p_ip,
                                            intro_freq,
                                            "Sent P2P Upgrade(ClientIntroduction) + LogiConnResponseAck for MirrorCast"
                                        );
                                        let _ = ctrl_session.send_message(&pkt);
                                    }
                                }
                            } else if !conn_private_data.is_empty() {
                                if let Ok(pkt) = encode_trans_packet(
                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                    &conn_private_data,
                                ) {
                                    let _ = ctrl_session.send_message(&pkt);
                                }
                            }
                        }
                    }
                    let cast_local_id: u32 = if open_mc_first { 2 } else { 1 };
                    for logi in &all_logi_frames {
                        let is_mc_frame = open_mc_first
                            && (logi.remote_id == 1 || logi.logi_conn_id == logi_conn_id_mc);
                        let is_cast_frame =
                            logi.remote_id == cast_local_id || logi.logi_conn_id == logi_conn_id;
                        if !is_mc_frame && !is_cast_frame {
                            continue;
                        }
                        if logi.local_id != 0 {
                            if is_mc_frame {
                                mc_peer_logical_id = logi.local_id as u8;
                            } else if is_cast_frame {
                                peer_logical_id = logi.local_id as u8;
                            }
                        }
                        if let Ok(inner) =
                            decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
                        {
                            match &inner.frame {
                                Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                    if logi.remote_id == 1 && open_mc_first {
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            1,
                                            mc_peer_logical_id,
                                            logi_conn_id_mc,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if resp.status == 0 {
                                            if let (Some(dev_info), Some(keys)) =
                                                (local_device_info.as_ref(), active_d2d_keys.as_ref())
                                            {
                                                if let Ok(req_body) =
                                                    build_device_info_sync(dev_info.clone())
                                                {
                                                    if let Ok(mod_payload) =
                                                        encode_typed_module_payload(
                                                            PayloadModule::Networking,
                                                            &req_body,
                                                        )
                                                    {
                                                        if let Ok(connected) =
                                                            encode_connected_module_payload_v2(
                                                                mc_peer_logical_id,
                                                                &mod_payload,
                                                                keys,
                                                            )
                                                        {
                                                            if let Ok(tp) = encode_trans_packet(
                                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                                &connected,
                                                            ) {
                                                                let _ =
                                                                    ctrl_session.send_message(&tp);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        if resp.status != 0 {
                                            bail!(
                                                "Phone rejected com.xiaomi.mirror:cast channel (status={})",
                                                resp.status
                                            );
                                        }
                                        let ack_inner =
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        let local_route_id = if open_mc_first { 2 } else { 1 };
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            local_route_id,
                                            peer_logical_id,
                                            logi_conn_id,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
                                        ) {
                                            if let Ok(pkt) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                &frame_bytes,
                                            ) {
                                                let _ = ctrl_session.send_message(&pkt);
                                            }
                                        }
                                        if cast_used_auth_handshake {
                                            if let (Ok(req_port_pkt), Some(keys)) = (
                                                channel.peer_port_request_protocol(),
                                                active_d2d_keys.as_ref(),
                                            ) {
                                                if let Ok(connected) =
                                                    crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                        peer_logical_id,
                                                        &req_port_pkt,
                                                        keys,
                                                    )
                                                {
                                                    if let Ok(tp) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                        &connected,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&tp);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
                                    if auth.key_index != 0 {
                                        learned_peer_key_index = auth.key_index;
                                    }
                                    if let Some(hs) = &mut handshake {
                                        if let Ok(Some(reply_data)) =
                                            hs.handle_server_payload(&auth.data)
                                        {
                                            let auth_reply =
                                                auth_handshake_inner_frame(AuthHandshakeFrame {
                                                    key_index: 1,
                                                    data: reply_data,
                                                });
                                            let route_local_id = (logi.remote_id as u8).max(1);
                                            let route_peer_id = (logi.local_id as u8).max(1);
                                            let route_conn_id = logi.logi_conn_id;
                                            if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                                route_local_id,
                                                route_peer_id,
                                                route_conn_id,
                                                &auth_reply,
                                                None,
                                            ) {
                                                if let Ok(pkt) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                    &frame_bytes,
                                                ) {
                                                    let _ = ctrl_session.send_message(&pkt);
                                                }
                                            }
                                        }
                                        if hs.phase() == SameAccountClientPhase::Complete {
                                            if let Some(sk) = hs.session_key() {
                                                let keys =
                                                    DirectionalD2dKeys::from_shared_session_key(*sk);
                                                let route_local_id = (logi.remote_id as u8).max(1);
                                                let route_peer_id = (logi.local_id as u8).max(1);
                                                let route_conn_id = logi.logi_conn_id;
                                                let req_in = if open_mc_first && route_local_id == 1 {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: mc_service_name.clone(),
                                                        private_data: Vec::new(),
                                                        trust_level: 0x10,
                                                        timeout: 10_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                } else {
                                                    request_inner_frame(LogiConnRequestFrame {
                                                        further_confirm: true,
                                                        service_name: service_name.clone(),
                                                        private_data: channel.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
                                                        trust_level: MIRROR_CAST_TRUST_LEVEL,
                                                        timeout: 15_000,
                                                        request_conn_type: 128,
                                                        field7_enabled: true,
                                                        options: Vec::new(),
                                                    })
                                                };
                                                if let Ok(frame_bytes) =
                                                    encode_protocol_miconnect_frame(
                                                        route_local_id,
                                                        route_peer_id,
                                                        route_conn_id,
                                                        &req_in,
                                                        Some(&keys),
                                                    )
                                                {
                                                    if let Ok(pkt) = encode_trans_packet(
                                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                        &frame_bytes,
                                                    ) {
                                                        let _ = ctrl_session.send_message(&pkt);
                                                    }
                                                }
                                                active_d2d_keys = Some(keys);
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                    if sync_info.device_key == 0 {
                                        if logi.logi_conn_id == logi_conn_id {
                                            cast_used_auth_handshake = true;
                                        }
                                        if handshake
                                            .as_ref()
                                            .is_none_or(|hs| hs.phase() != SameAccountClientPhase::NotStarted)
                                        {
                                            handshake = identity_for_hs.as_ref().and_then(|id| {
                                                SameAccountClientHandshake::new(
                                                    id.clone(),
                                                    Vec::new(),
                                                    None,
                                                )
                                                .ok()
                                            });
                                        }
                                        if let Some(hs) = &mut handshake {
                                            if hs.phase() == SameAccountClientPhase::NotStarted {
                                                if let Ok(first_auth) = hs.start() {
                                                    let auth_frame = auth_handshake_inner_frame(
                                                        AuthHandshakeFrame {
                                                            key_index: 1,
                                                            data: first_auth,
                                                        },
                                                    );
                                                    let route_local_id = (logi.remote_id as u8).max(1);
                                                    let route_peer_id = (logi.local_id as u8).max(1);
                                                    let route_conn_id = logi.logi_conn_id;
                                                    if let Ok(frame_bytes) =
                                                        encode_protocol_miconnect_frame(
                                                            route_local_id,
                                                            route_peer_id,
                                                            route_conn_id,
                                                            &auth_frame,
                                                            None,
                                                        )
                                                    {
                                                        if let Ok(pkt) = encode_trans_packet(
                                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                            &frame_bytes,
                                                        ) {
                                                            let _ = ctrl_session.send_message(&pkt);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                    bail!(
                                        "Phone disconnected com.xiaomi.mirror:cast KCP channel (code={})",
                                        disc.reason
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let Some((data_port, server_channel_id)) = peer_port_endpoint else {
            bail!("Timed out waiting for ResponseOfPeerPort for com.xiaomi.mirror:cast");
        };
        let data_addr = std::net::SocketAddr::new(target_kcp_addr.ip(), data_port);
        tracing::info!(%data_addr, server_channel_id, "Connecting com.xiaomi.mirror:cast KCP data socket");
        let mut sock = XiaomiKcpSession::connect(data_addr)?;
        sock.send_message(&build_negotiation_request(server_channel_id))?;
        let neg_reply = sock.receive_message(Duration::from_secs(5))?;
        parse_negotiation_response(&neg_reply, server_channel_id)?;

        let dev_id = matched_device.device_id.clone();
        self.plugin_host
            .mirror_cast
            .set_peer_ip(&dev_id, target_kcp_addr.ip().to_string());

        let session_id_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let open_msg = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            session_id_ms, 0, 0, 0,
        ))
        .encode();
        let trust_msg = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode();

        for pkt_bytes in [open_msg, trust_msg] {
            if let Ok(w) = wrap_packet_bytes(&pkt_bytes) {
                if let Ok(frags) = encode_encrypted_fragments(
                    &w,
                    &transport_key,
                    CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                ) {
                    for frag in frags {
                        let _ = sock.send_message(&frag);
                    }
                }
            }
        }
        let _ = sock.wait_send_drained(Duration::from_secs(3));
        tracing::info!(%dev_id, %data_addr, "Sent Handshake + SyncScreenInfo + OpenMirrorScreen over com.xiaomi.mirror:cast");

        self.plugin_host.cast.prepare_for_device(&dev_id);
        let channel_cipher = crate::continuity::channel_rpc::new_channel_cipher(&transport_key);
        let start_time = Instant::now();
        let mut last_hb = Instant::now();
        let mut saw_cast_streaming = false;
        while start_time.elapsed() < Duration::from_secs(3600) {
            if let Ok(ctrl_msgs) = ctrl_session.poll_messages() {
                for ctrl_msg in ctrl_msgs {
                    if let Ok(tp) = decode_trans_packet(&ctrl_msg) {
                        if tp.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                            if let Ok(mc) = decode_miconnect_frame(tp.payload) {
                                if let Some(ref v0) = mc.frame_v0 {
                                    if let Some(ref phys) = v0.phys_conn_frame {
                                        if let Some(
                                            crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::KeepAliveRequest(
                                                ref req,
                                            ),
                                        ) = phys.frame
                                        {
                                            let now_ms = SystemTime::now()
                                                .duration_since(UNIX_EPOCH)
                                                .unwrap_or_default()
                                                .as_millis()
                                                as u64;
                                            if let Ok(resp_frame) =
                                                crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_response(
                                                    req, now_ms,
                                                )
                                            {
                                                if let Ok(resp_pkt) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                                                    &resp_frame,
                                                ) {
                                                    let _ = ctrl_session.send_message(&resp_pkt);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if last_hb.elapsed() >= Duration::from_secs(2) {
                last_hb = Instant::now();
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1);
                if let Ok(ka_frame) =
                    crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_request(
                        crate::continuity::wire::netbus_frame::PhysConnKeepAliveRequestFrame {
                            timestamp_ms: now_ms,
                            heartbeat_flags: 1,
                            ..Default::default()
                        },
                    )
                {
                    if let Ok(ka_pkt) =
                        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &ka_frame)
                    {
                        let _ = ctrl_session.send_message(&ka_pkt);
                    }
                }
                let hb = MirrorCastMessage::Heartbeat.encode();
                if let Ok(w) = wrap_packet_bytes(&hb) {
                    if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                        &w,
                        &channel_cipher,
                        CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                    ) {
                        for frag in frags {
                            let _ = sock.send_message(&frag);
                        }
                    }
                }
            }
            let outbound_pkts = self.plugin_host.mirror_cast.drain_outbound_for(&dev_id);
            if !outbound_pkts.is_empty() {
                for out_pkt in outbound_pkts {
                    if let Ok(w) = wrap_packet_bytes(&out_pkt) {
                        if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                            &w,
                            &channel_cipher,
                            CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                        ) {
                            for frag in frags {
                                let _ = sock.send_message(&frag);
                            }
                        }
                    }
                }
                if sock.pending_send_segments()
                    > crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK
                {
                    let _ = sock.wait_send_below(
                        crate::continuity::wire::kcp::XIAOMI_KCP_STREAM_HIGH_WATERMARK,
                        Duration::from_millis(10),
                    );
                }
            }
            if let Ok(pkt) = crate::continuity::channel_rpc::receive_encrypted_business_packet_with_cipher(
                &mut sock,
                &channel_cipher,
                None,
                Duration::from_millis(2),
            ) {
                if let Ok(inner) = unwrap_packet_bytes(&pkt) {
                    let replies = crate::runtime::plugins::dispatch_plugin_payload(
                        "cast",
                        &dev_id,
                        inner,
                    );
                    for reply in replies {
                        if let Ok(w) = wrap_packet_bytes(&reply) {
                            if let Ok(frags) = crate::continuity::channel_rpc::encode_encrypted_fragments_with_cipher(
                                &w,
                                &channel_cipher,
                                CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                            ) {
                                for frag in frags {
                                    let _ = sock.send_message(&frag);
                                }
                            }
                        }
                    }
                }
            }
            let st = self.plugin_host.cast.current_state_for(&dev_id);
            if matches!(
                st,
                crate::services::mirror::session::CastSessionState::Streaming
            ) {
                saw_cast_streaming = true;
            }
            if self.plugin_host.cast.is_stop_requested_for(&dev_id)
                || (saw_cast_streaming
                    && matches!(
                        st,
                        crate::services::mirror::session::CastSessionState::Terminated
                            | crate::services::mirror::session::CastSessionState::Idle
                    ))
            {
                break;
            }
        }
        Ok(())
    }
}
