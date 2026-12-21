//! 妙享投屏 BLE GATT -> Wi-Fi Direct (P2P) 建组协商客户端。
//!
//! 当目标小米手机未与电脑处于同一局域网 Wi-Fi（仅 BLE 可达）时，通过 BLE GATT：
//! 1. 建立 `com.xiaomi.continuity.messagecenter`（`local_id = 1`）并同步携带 P2P 介质能力（`medium_type = 32`）的 `TrustedDeviceInfoFrame`；
//! 2. 在 `local_id = 2` 上发起 `com.xiaomi.mirror:cast` 逻辑通道请求，携带 `request_conn_type = 32` 与 `ServerQuery` 升级帧；
//! 3. 接收手机创建的 Wi-Fi Direct Group Owner 参数（`WifiP2pConfig`：SSID、密码、频段及 `192.168.49.1` KCP 端口），交由平台 P2P 模块入组后建立高速投屏会话。

use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use super::{gatt_session_lock, GattClient, GattFrameReassembler, HighPriorityGattGuard};
use crate::bluetooth::bluez_adapter::{Adapter, Address};
use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::UniversalClipboardChannelClient;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::logical_channel::{
    decode_connected_payload, decode_connected_raw_payload_v2, decode_protocol_logical_frame,
    decode_typed_module_payload, encode_connected_module_payload_v2,
    encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    auth_handshake_inner_frame, build_miconnect_physical_sync_request, decode_miconnect_frame,
    decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame, logi_conn_inner_frame,
    phys_conn_frame, request_inner_frame, response_ack_inner_frame, sync_info_inner_frame,
    AuthHandshakeFrame, DeviceInfo, LogiConnRequestFrame, LogiConnResponseAckFrame,
    LogiConnSyncInfoFrame, MiConnectFrame, MiConnectVersion, NetworkInfo, OptionalBool,
    PhysConnExtOptions, PhysConnFrame, PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame,
    PhysConnUpdateDeviceInfoFrame, UidFeatureInfo, V0Frame, WifiCapabilites, WifiP2pConfig,
    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, build_device_info_sync, parse_device_info_exchange,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
use crate::services::mirror::protocol::{
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE, MIRROR_CAST_TRUST_LEVEL,
};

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
        channel_client: UniversalClipboardChannelClient,
        learned_d2d: Option<([u8; 32], u32)>,
    },
}

impl GattClient {
    /// 通过 BLE GATT 与手机协商投屏链路（优先获取同网段 LAN 地址，异网/无 Wi-Fi 时触发手机建立 Wi-Fi Direct P2P GO 组）。
    pub async fn negotiate_mirror_p2p_over_gatt(
        adapter: Arc<Adapter>,
        addr: Address,
        local_device_name: &str,
        d2d_keys: Option<DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<TrustedDeviceInfoFrame>,
    ) -> Result<MirrorBleNegotiatedEndpoint> {
        let _prio_guard = HighPriorityGattGuard::enter();
        let _session_guard = gatt_session_lock(addr).lock_owned().await;
        let mut last_err = None;
        for attempt in 0..2 {
            let client = match Self::connect(&adapter, addr).await {
                Ok(c) => c,
                Err(err) => {
                    last_err = Some(err);
                    if attempt == 0 {
                        sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            };
            let res = client
                .negotiate_mirror_p2p_inner(
                    local_device_name,
                    d2d_keys.as_ref(),
                    peer_key_index,
                    local_cred.as_ref(),
                    identity.clone(),
                    local_device_info.as_ref(),
                )
                .await;
            match res {
                Ok(ep) => return Ok(ep),
                Err(err) => {
                    let msg = format!("{err:#}");
                    last_err = Some(err);
                    if attempt == 0
                        && (msg.contains("Not Connected")
                            || msg.contains("Not connected")
                            || msg.contains("DisconnectRequest"))
                    {
                        sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            anyhow::anyhow!("BLE GATT mirror P2P negotiation failed")
        }))
    }

    async fn negotiate_mirror_p2p_inner(
        &self,
        local_device_name: &str,
        d2d_keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        local_cred: Option<&(String, Vec<u8>)>,
        identity: Option<DeviceIdentity>,
        local_device_info: Option<&TrustedDeviceInfoFrame>,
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

        let local_short_id = local_dev_info_p2p
            .as_ref()
            .map(|d| d.device_id.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                identity.as_ref().and_then(|id| {
                    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
                    let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
                    (bytes.len() >= 4).then(|| {
                        format!(
                            "{:02X}{:02X}{:02X}{:02X}",
                            bytes[0], bytes[1], bytes[2], bytes[3]
                        )
                    })
                })
            });

        let channel = UniversalClipboardChannelClient::new();
        let service_name = MIRROR_CAST_FULL_SERVICE_NAME.to_string();
        let mc_service_name = "00150323".to_string();
        let p2p_query = crate::platform::wifi_p2p::build_p2p_upgrade_query_frame();

        let build_cast_request_inner = |ch: &UniversalClipboardChannelClient| {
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

        let mc_request_inner = request_inner_frame(LogiConnRequestFrame {
            further_confirm: false,
            service_name: mc_service_name.clone(),
            private_data: Vec::new(),
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 2,
            field7_enabled: true,
            options: Vec::new(),
        });
        let mc_request_bytes = encode_logi_conn_inner_frame(&mc_request_inner)?;

        let open_mc_first = local_dev_info_p2p.is_some();
        let logi_conn_id_mc = (rand::random::<u32>() & 0x7FFF_FFFF).max(101);
        let logi_conn_id_cast = logi_conn_id_mc.wrapping_add(1).max(102);
        let first_conn_id = if open_mc_first {
            logi_conn_id_mc
        } else {
            logi_conn_id_cast
        };

        let first_sync_info = if let (Some(keys), Some(key_idx), Some((account_uid, cred))) =
            (d2d_keys, peer_key_index, local_cred)
        {
            let (first_svc, first_trust, first_req_bytes) = if open_mc_first {
                (mc_service_name.clone(), 0x10, &mc_request_bytes)
            } else {
                (
                    service_name.clone(),
                    MIRROR_CAST_TRUST_LEVEL,
                    &cast_request_bytes,
                )
            };
            let encrypted_request = keys.seal_outbound(first_req_bytes)?;
            let encrypted_cred = keys.seal_outbound(cred)?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            Some(LogiConnSyncInfoFrame {
                timeout: 20_000,
                trust_level: first_trust,
                device_key: key_idx,
                service_name: first_svc,
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            })
        } else {
            None
        };

        let conn_private_data = first_sync_info
            .as_ref()
            .map(prost::Message::encode_to_vec)
            .unwrap_or_default();

        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| {
                hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(
                    u,
                ))
            })
            .unwrap_or_default();

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: local_short_id.unwrap_or_else(|| "442F39E7".to_string()),
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name: if local_device_name.is_empty() {
                    crate::paths::default_device_name().to_string()
                } else {
                    local_device_name.to_string()
                },
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites {
                    value: crate::platform::wifi_p2p::wifi_capabilities(Some(false)),
                }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: 2,
            conn_private_data,
            request_medium_group: 2,
            network_infos: vec![
                NetworkInfo {
                    medium_type: 2,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
                NetworkInfo {
                    medium_type: 128,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
                NetworkInfo {
                    medium_type: 32,
                    state: 0,
                    connected: true,
                    is_owner: Some(OptionalBool { value: false }),
                },
            ],
            ext_options: Some(PhysConnExtOptions {
                exclusive_conn: Some(OptionalBool { value: false }),
            }),
        };

        let uid_feature_bytes = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .and_then(|u| UidFeatureInfo::for_account_uid(u).ok())
            .map(|uf| prost::Message::encode_to_vec(&uf))
            .unwrap_or_default();
        let phys_update_packet = phys_req.device_info.clone().and_then(|dev_info| {
            use prost::Message as _;
            let update_mc = MiConnectFrame {
                version: MiConnectVersion::V0 as i32,
                frame_v0: Some(V0Frame {
                    logi_conn_frames: Vec::new(),
                    phys_conn_frame: Some(PhysConnFrame {
                        phys_conn_id: 1,
                        frame_type: PhysConnFrameType::UpdateDeviceInfo as i32,
                        frame: Some(phys_conn_frame::Frame::UpdateDeviceInfo(
                            PhysConnUpdateDeviceInfoFrame {
                                device_info: Some(dev_info),
                                field3_unknown: uid_feature_bytes,
                            },
                        )),
                    }),
                }),
            };
            encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &update_mc.encode_to_vec()).ok()
        });

        let phys_frame = build_miconnect_physical_sync_request(1, phys_req)?;
        let phys_packet = encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &phys_frame)?;
        info!(
            %self.address,
            "Sending BLE GATT physical sync request to negotiate Mirror Wi-Fi Direct (P2P)"
        );
        self.write_payload(&phys_packet).await?;

        let mut frame_reassembler = GattFrameReassembler::new();
        let identity_for_hs = identity.clone();
        let mut handshake =
            identity.and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());
        let mut active_d2d_keys = d2d_keys.cloned();
        let mut learned_d2d: Option<([u8; 32], u32)> = None;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 1_u8;
        let cast_local_id: u8 = if open_mc_first { 2 } else { 1 };
        let mut cast_route_requested = !open_mc_first;
        let mut phys_confirmed = false;
        let mut fallback_logi_sent = false;
        let start = Instant::now();
        let deadline = start + Duration::from_secs(18);

        let send_cast_route_sync_info = |keys: &DirectionalD2dKeys,
                                         cred_tuple: &(String, Vec<u8>),
                                         key_idx: u32|
         -> Option<Vec<u8>> {
            let (account_uid, cred) = cred_tuple;
            let encrypted_request = keys.seal_outbound(&cast_request_bytes).ok()?;
            let encrypted_cred = keys.seal_outbound(cred).ok()?;
            let uid_feature = UidFeatureInfo::for_account_uid(account_uid).ok();
            let sync_info = sync_info_inner_frame(LogiConnSyncInfoFrame {
                timeout: 20_000,
                trust_level: MIRROR_CAST_TRUST_LEVEL,
                device_key: key_idx,
                service_name: service_name.clone(),
                uid_feature,
                encrypted_cred,
                field7_unknown: 0,
                field8_unknown: encrypted_request,
            });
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
            let wait_dur = if !phys_confirmed && !fallback_logi_sent {
                Duration::from_millis(450)
            } else {
                Duration::from_millis(1500)
            };
            let Some(data) = (match timeout(wait_dur, notify_stream.recv()).await {
                Ok(Some(d)) => Some(d),
                Ok(None) => break,
                Err(_) => {
                    // InitialConnectedState 重入处理：450ms 未收到物理层响应则直接发送逻辑层 SyncInfo
                    if !phys_confirmed && !fallback_logi_sent {
                        fallback_logi_sent = true;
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
                                        %self.address,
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
            let payload = if let Ok(tp) = decode_trans_packet(&raw_payload) {
                tp.payload
            } else if raw_payload.len() >= 4
                && (raw_payload[1] == 0x04 || raw_payload[0] == 0x09 || raw_payload[0] == 0x11)
            {
                &raw_payload[4..]
            } else {
                &raw_payload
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
                    let peer_dev_opt = match exchange {
                        DeviceInfoExchange::Request { device } => {
                            if let (Some(dev_info), Some(keys)) =
                                (local_dev_info_p2p.as_ref(), active_d2d_keys.as_ref())
                            {
                                if let Ok(reply_body) =
                                    build_device_info_reply(0, Some(dev_info.clone()))
                                {
                                    if let Ok(mod_payload) = encode_typed_module_payload(
                                        PayloadModule::Networking,
                                        &reply_body,
                                    ) {
                                        if let Ok(connected) = encode_connected_module_payload_v2(
                                            mc_peer_logical_id,
                                            &mod_payload,
                                            keys,
                                        ) {
                                            if let Ok(tp) = encode_trans_packet(
                                                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                                                &connected,
                                            ) {
                                                let _ = self.write_payload(&tp).await;
                                            }
                                        }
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
                            if peer_dev.kcp_port > 0
                                && peer_dev.kcp_port <= u32::from(u16::MAX)
                                && crate::platform::wifi_p2p::addr_is_lan(SocketAddr::new(
                                    ip,
                                    peer_dev.kcp_port as u16,
                                ))
                            {
                                let kcp_addr = SocketAddr::new(ip, peer_dev.kcp_port as u16);
                                info!(
                                    %self.address,
                                    %kcp_addr,
                                    "Phone reported reachable LAN KCP endpoint over BLE GATT!"
                                );
                                return Ok(MirrorBleNegotiatedEndpoint::Lan {
                                    kcp_addr,
                                    learned_d2d,
                                });
                            }
                        }
                    }

                    if !cast_route_requested {
                        cast_route_requested = true;
                        if let Some(update_pkt) = &phys_update_packet {
                            let _ = self.write_payload(update_pkt).await;
                            sleep(Duration::from_millis(40)).await;
                        }
                        if let (Some(keys), Some(cred)) = (active_d2d_keys.as_ref(), local_cred) {
                            if let Some(pkt) =
                                send_cast_route_sync_info(keys, cred, learned_peer_key_index)
                            {
                                info!(
                                    %self.address,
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
                        phys_confirmed = true;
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
                                %self.address,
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
                        let is_mc_frame = open_mc_first
                            && (logi.remote_id == 1
                                || logi.logi_conn_id == logi_conn_id_mc
                                || (logi.remote_id == 0 && !cast_route_requested));
                        if logi.local_id != 0 {
                            if is_mc_frame {
                                mc_peer_logical_id = logi.local_id as u8;
                            } else {
                                peer_logical_id = logi.local_id as u8;
                            }
                        }
                        let Ok(inner) =
                            decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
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
                                            %self.address,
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
                                    %self.address,
                                    "Phone sent LogiConnUpgradeFrame(Reset) during Mirror P2P negotiation"
                                );
                            }
                            if upg.server_query.is_some() {
                                let reply_upg =
                                    crate::platform::wifi_p2p::build_p2p_upgrade_reply_for_query(
                                        upg.server_query.as_ref(),
                                        "",
                                    );
                                let mut ack_inner =
                                    response_ack_inner_frame(LogiConnResponseAckFrame {
                                        status: 0,
                                        private_data: Vec::new(),
                                        first_sequence: 0,
                                        options: None,
                                    });
                                ack_inner.upgrade = Some(reply_upg);
                                if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                    cast_local_id,
                                    peer_logical_id,
                                    logi_conn_id_cast,
                                    &ack_inner,
                                    active_d2d_keys.as_ref(),
                                ) {
                                    if let Ok(packet) = encode_trans_packet(
                                        TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                        &frame_bytes,
                                    ) {
                                        info!(
                                            %self.address,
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
                                        %self.address,
                                        status = resp.status,
                                        mc_peer_logical_id,
                                        "Received LogiConnResponse for 00150323 in Mirror P2P negotiation"
                                    );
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
                                        if let Ok(packet) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &frame_bytes,
                                        ) {
                                            let _ = self.write_payload(&packet).await;
                                        }
                                    }
                                    if resp.status == 0 {
                                        if let (Some(dev_info), Some(keys)) =
                                            (local_dev_info_p2p.as_ref(), active_d2d_keys.as_ref())
                                        {
                                            if let Ok(req_body) =
                                                build_device_info_sync(dev_info.clone())
                                            {
                                                if let Ok(mod_payload) = encode_typed_module_payload(
                                                    PayloadModule::Networking,
                                                    &req_body,
                                                ) {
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
                                                            let _ = self.write_payload(&tp).await;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    info!(
                                        %self.address,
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
                                            response_ack_inner_frame(LogiConnResponseAckFrame {
                                                status: 0,
                                                private_data: Vec::new(),
                                                first_sequence: 0,
                                                options: None,
                                            });
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            cast_local_id,
                                            peer_logical_id,
                                            logi_conn_id_cast,
                                            &ack_inner,
                                            active_d2d_keys.as_ref(),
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
                                if auth.key_index != 0 {
                                    learned_peer_key_index = auth.key_index;
                                }
                                if let Some(hs) = &mut handshake {
                                    if let Ok(Some(reply_data)) =
                                        hs.handle_server_payload(&auth.data)
                                    {
                                        let auth_reply =
                                            auth_handshake_inner_frame(AuthHandshakeFrame {
                                                key_index: learned_peer_key_index,
                                                data: reply_data,
                                            });
                                        let route_local_id = if is_mc_frame {
                                            1
                                        } else if logi.remote_id != 0 {
                                            logi.remote_id as u8
                                        } else {
                                            cast_local_id
                                        };
                                        let route_peer_id = (logi.local_id as u8).max(1);
                                        let route_conn_id = logi.logi_conn_id;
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
                                    if hs.phase() == SameAccountClientPhase::Complete {
                                        if let Some(sk) = hs.session_key() {
                                            learned_d2d = Some((*sk, learned_peer_key_index));
                                            let keys =
                                                DirectionalD2dKeys::from_shared_session_key(*sk);
                                            let route_local_id = if is_mc_frame {
                                                1
                                            } else if logi.remote_id != 0 {
                                                logi.remote_id as u8
                                            } else {
                                                cast_local_id
                                            };
                                            let route_peer_id = (logi.local_id as u8).max(1);
                                            let route_conn_id = logi.logi_conn_id;
                                            let req_in = if open_mc_first && route_local_id == 1 {
                                                request_inner_frame(LogiConnRequestFrame {
                                                    further_confirm: true,
                                                    service_name: mc_service_name.clone(),
                                                    private_data: Vec::new(),
                                                    trust_level: 0x10,
                                                    timeout: 10_000,
                                                    request_conn_type: 2,
                                                    field7_enabled: true,
                                                    options: Vec::new(),
                                                })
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
                                            active_d2d_keys = Some(keys);
                                        }
                                    }
                                }
                            }
                            Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                if sync_info.device_key == 0 {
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
                                                let route_local_id = if is_mc_frame {
                                                    1
                                                } else if logi.remote_id != 0 {
                                                    logi.remote_id as u8
                                                } else {
                                                    cast_local_id
                                                };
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
                                }
                            }
                            Some(logi_conn_inner_frame::Frame::Disconnect(disc)) => {
                                warn!(
                                    %self.address,
                                    local_id = logi.local_id,
                                    remote_id = logi.remote_id,
                                    status = disc.status,
                                    reason = %disc.reason,
                                    "Mirror BLE->P2P logical route disconnected"
                                );
                                if is_mc_frame && !cast_route_requested {
                                    cast_route_requested = true;
                                    if let Some(update_pkt) = &phys_update_packet {
                                        let _ = self.write_payload(update_pkt).await;
                                        sleep(Duration::from_millis(40)).await;
                                    }
                                    if let (Some(keys), Some(cred)) =
                                        (active_d2d_keys.as_ref(), local_cred)
                                    {
                                        if let Some(pkt) = send_cast_route_sync_info(
                                            keys,
                                            cred,
                                            learned_peer_key_index,
                                        ) {
                                            info!(
                                                %self.address,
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
            %self.address,
            "Timed out waiting for phone Wi-Fi Direct P2P Group Owner config over BLE GATT"
        );
        bail!("Timed out waiting for phone Wi-Fi Direct P2P Group Owner config over BLE GATT")
    }
}

