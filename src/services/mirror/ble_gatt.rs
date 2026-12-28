//! 妙享投屏 BLE GATT -> Wi-Fi Direct (P2P) 建组协商客户端。
//!
//! 当目标小米手机未与电脑处于同一局域网 Wi-Fi（仅 BLE 可达）时，通过 BLE GATT：
//! 1. 建立 `com.xiaomi.continuity.messagecenter`（`local_id = 1`）并同步 `medium_types = 0` 的本机 `TrustedDeviceInfoFrame`（P2P 能力由 `PhysConn` 与后续 `ServerQuery` 协商）；
//! 2. 在 `local_id = 2` 上发起 `com.xiaomi.mirror:cast` 逻辑通道请求，携带 `request_conn_type = 32` 与 `ServerQuery` 升级帧；
//! 3. 接收手机创建的 Wi-Fi Direct Group Owner 参数（`WifiP2pConfig`：SSID、密码、频段及 `192.168.49.1` KCP 端口），交由平台 P2P 模块入组后建立高速投屏会话。

use crate::continuity::netbus::ble_session::{
    encrypted_sync_info, BlePhysicalBootstrap, BleAuthentication, BlePayloadMode,
    business_request, encode_logical_packet, BleBusinessLink, BleOpening, BleBusinessFrame, run_interactive_gatt_retry_with_lease, BleInteractiveRetryPolicy, InteractiveGattLease,
};
use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;
use tracing::{info, warn};

use interconnect_core::driver_api::{BleEndpoint, GattNotifications};
use interconnect_core::sdk::ble::{BleSessionManager, GattClient};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::ChannelRpcClient;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::logical_channel::{
    decode_protocol_logical_frame, decode_typed_module_payload, PayloadModule,
};
use crate::continuity::wire::netbus_frame::{
    encode_logi_conn_inner_frame, logi_conn_inner_frame, request_inner_frame,
    sync_info_inner_frame, WifiP2pConfig,
};
use crate::continuity::wire::sync_frame::{
    build_device_info_reply, parse_device_info_exchange,
    DeviceInfoExchange, TrustedDeviceInfoFrame,
};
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
    if !same_subnet
        || !matches!(
            candidate.ip(),
            IpAddr::V4(ip) if crate::continuity::transport::p2p::is_usable_lan_unicast_ipv4(ip)
        )
    {
        return false;
    }
    match policy {
        BleMirrorLanPolicy::ForceP2p => false,
        BleMirrorLanPolicy::AllowExcept(failed) => !failed.contains(&candidate),
    }
}

/// 对端 `TrustedDeviceInfoFrame` 显式上报 Wi-Fi 开关关闭（`2`）且无局域网 IP 时，
/// 手机无法建立 LAN 或 Wi-Fi Direct Group Owner，直接快速失败并提示用户。
fn peer_wifi_disabled(peer_dev: &TrustedDeviceInfoFrame) -> bool {
    peer_dev.wifi_switch == 2 && peer_dev.ip.trim().is_empty()
}

/// 校验投屏 BLE $\to$ P2P `ServerAvailable` 帧的路由归属、加密认证与同帧应答状态；
/// 不属于当前投屏逻辑路由时返回 `Ok(None)`，非法或拒绝帧返回 `Err`，通过时返回更新后的对端逻辑地址。
fn validate_cast_p2p_offer_frame(
    logi: &crate::continuity::wire::netbus_frame::LogiConnFrame,
    inner: &crate::continuity::wire::netbus_frame::LogiConnInnerFrame,
    is_mc_frame: bool,
    cast_local_id: u8,
    logi_conn_id_cast: u32,
    current_peer_logical_id: u8,
    has_active_keys: bool,
) -> Result<Option<u8>> {
    if is_mc_frame
        || logi.logi_conn_id != logi_conn_id_cast
        || (logi.remote_id != 0 && logi.remote_id != u32::from(cast_local_id))
    {
        return Ok(None);
    }
    anyhow::ensure!(
        logi.encrypt && has_active_keys,
        "拒绝未加密的投屏 P2P ServerAvailable 升级帧"
    );
    if let Some(logi_conn_inner_frame::Frame::Response(resp)) = &inner.frame {
        if resp.status != 0 {
            bail!(
                "Phone rejected MirrorCast BLE->P2P channel (status={})",
                resp.status
            );
        }
    }
    let resolved_peer_id = u8::try_from(logi.local_id)
        .ok()
        .filter(|&id| id != 0)
        .unwrap_or(current_peer_logical_id);
    Ok(Some(resolved_peer_id))
}

/// BLE GATT 投屏建链协商结果。
pub enum MirrorBleNegotiatedEndpoint {
    /// 手机在 `MessageCenter` 交换中上报了同网段可达的局域网 KCP 地址。
    Lan {
        kcp_addr: SocketAddr,
        learned_d2d: Option<([u8; 32], u32)>,
    },
    /// 手机已建立 Wi-Fi Direct Group Owner，桌面端以客户端入组并续接投屏。
    P2p {
        p2p_config: WifiP2pConfig,
        kcp_addr: SocketAddr,
        cast_local_id: u8,
        peer_logical_id: u8,
        logi_conn_id_cast: u32,
        channel_client: ChannelRpcClient,
        learned_d2d: Option<([u8; 32], u32)>,
    },
    /// 本机已建立不切主网的 Autonomous GO，等待手机连入并续接投屏。
    LocalGo {
        hosted: interconnect_core::sdk::protocol::p2p::PreparedOutboundLocalGo,
        cast_local_id: u8,
        peer_logical_id: u8,
        logi_conn_id_cast: u32,
        channel_client: ChannelRpcClient,
        learned_d2d: Option<([u8; 32], u32)>,
    },
}

/// 收到 GO 参数不等于介质已升级。保留通知订阅及设备独占租约，直到 KCP 数据线路接管。
pub(crate) struct MirrorBleHandoff {
    _notifications: GattNotifications,
    _lease: InteractiveGattLease,
}

pub(crate) struct MirrorGattSession(Arc<GattClient>);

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
        endpoint: BleEndpoint,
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
    ) -> Result<(MirrorBleNegotiatedEndpoint, MirrorBleHandoff)> {
        let keys = d2d_keys.as_ref();
        let credential = local_cred.as_ref();
        let local_info = local_device_info.as_ref();
        let lan_policy = &lan_policy;
        let ((negotiated, notifications), lease) = run_interactive_gatt_retry_with_lease(
            &adapter,
            endpoint,
            can_connect,
            BleInteractiveRetryPolicy {
                operation: "MirrorCast",
                delay: Duration::from_millis(250),
                retry_timeout: false,
            },
            |client| {
                let identity = identity.clone();
                async move {
                    let session = Self(client);
                    let mut notifications = session.subscribe_notifications().await
                        .context("订阅投屏 BLE GATT 通知失败")?;
                    let negotiated = session.negotiate_mirror_p2p_inner(
                        fallback_short_id,
                        local_device_name,
                        keys,
                        peer_key_index,
                        credential,
                        identity,
                        local_info,
                        lan_policy,
                        p2p,
                        &mut notifications,
                    ).await?;
                    Ok((negotiated, notifications))
                }
            },
        ).await?;
        Ok((negotiated, MirrorBleHandoff { _notifications: notifications, _lease: lease }))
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
        notify_stream: &mut GattNotifications,
    ) -> Result<MirrorBleNegotiatedEndpoint> {
        let local_short_id = crate::continuity::netbus::ble_session::resolve_local_short_id(
            local_device_info.map(|d| d.device_id.as_str()),
            identity.as_ref().map(|id| id.did.as_str()),
            fallback_short_id,
        );
        let channel = ChannelRpcClient::for_identity(identity.as_ref())?;
        let service_name = MIRROR_CAST_FULL_SERVICE_NAME.to_string();
        let initial_p2p_query = p2p.build_p2p_upgrade_query_frame_for_service(&service_name, false);
        let open_mc_first = local_device_info.is_some();
        if !open_mc_first && initial_p2p_query.is_none() {
            bail!("当前直连策略或无线网卡不支持异网 Wi-Fi Direct 投屏，请将手机和电脑接入同一局域网");
        }

        let build_cast_request_inner =
            |ch: &ChannelRpcClient, query: &crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame| {
                let mut inner = request_inner_frame(business_request(
                    true,
                    service_name.clone(),
                    ch.connection_private_data_for_app(MIRROR_CAST_PACKAGE),
                    MIRROR_CAST_TRUST_LEVEL,
                    20_000,
                    32,
                ));
                inner.upgrade = Some(query.clone());
                inner
            };

        let mc_request_inner =
            crate::continuity::netbus::ble_session::message_center_request(false);
        let first_inner = if open_mc_first {
            mc_request_inner.clone()
        } else {
            let query = initial_p2p_query
                .as_ref()
                .context("缺少已授权的投屏 P2P 协商帧")?;
            build_cast_request_inner(&channel, query)
        };
        use crate::continuity::netbus::routes::NetBusSessionEngine;
        let logi_conn_id_mc = NetBusSessionEngine::new_ble_connection_id();
        let logi_conn_id_cast = logi_conn_id_mc.wrapping_add(1).max(102);
        let first_conn_id = if open_mc_first {
            logi_conn_id_mc
        } else {
            logi_conn_id_cast
        };

        let mut auth_state = BleAuthentication::new(identity.clone(), d2d_keys, peer_key_index);

        // 投屏需要内联认证，不能在缺少凭据时发送裸业务请求。
        let mut link = BleBusinessLink::prepare(
            &mut auth_state, 1, first_conn_id,
            &first_inner,
            20_000, peer_key_index, local_cred, BleOpening::SyncOnly,
        )?;

        let account_uid = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.map(|(uid, _)| uid.as_str()));

        let bootstrap = BlePhysicalBootstrap::new(
            local_short_id,
            crate::paths::device_name_or_default(local_device_name),
            account_uid,
            link.take_private_data(),
            true,
            p2p.wifi_capabilities(Some(false)),
        ).with_identity(identity.as_ref());

        let phys_update_packet = bootstrap.device_update_packet().ok().flatten();
        let phys_packet = bootstrap.sync_packet()?;
        info!(
            %self.endpoint,
            "Sending BLE GATT physical sync request to negotiate Mirror Wi-Fi Direct (P2P)"
        );
        self.write_payload(&phys_packet).await?;

        let mut learned_d2d: Option<([u8; 32], u32)> = None;
        let mut mc_peer_logical_id = 1_u8;
        let mut peer_logical_id = 0_u8;
        let cast_local_id: u8 = if open_mc_first { 2 } else { 1 };
        let mut cast_route_requested = !open_mc_first;
        let start = Instant::now();
        let deadline = start + Duration::from_secs(18);

        let send_cast_route_sync_info = |keys: &DirectionalD2dKeys,
                                         cred_tuple: &(String, Vec<u8>),
                                         key_idx: u32,
                                         query: &crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame|
         -> Option<Vec<u8>> {
            let (account_uid, cred) = cred_tuple;
            let cast_inner = build_cast_request_inner(&channel, query);
            let cast_bytes = encode_logi_conn_inner_frame(&cast_inner).ok()?;
            let sync_info = sync_info_inner_frame(
                encrypted_sync_info(
                    20_000,
                    MIRROR_CAST_TRUST_LEVEL,
                    service_name.clone(),
                    key_idx,
                    keys,
                    account_uid,
                    cred,
                    &cast_bytes,
                )
                .ok()?,
            );
            encode_logical_packet(
                cast_local_id,
                0,
                logi_conn_id_cast,
                &sync_info,
                None,
            ).ok()
        };

        while Instant::now() < deadline {
            let wait_dur = link.wait_duration(|| {
                Duration::from_millis(1500)
            });
            let raw_payload = match link.reader.receive(notify_stream, wait_dur, |_| {}).await {
                BleBusinessFrame::Frame(payload) => payload,
                BleBusinessFrame::Partial => continue,
                BleBusinessFrame::Closed => break,
                BleBusinessFrame::Timeout => {
                    // InitialConnectedState 重入处理：450ms 未收到物理层响应则直接发送逻辑层 SyncInfo
                    if link.on_timeout() {
                        if let Some(update_pkt) = &phys_update_packet {
                            let _ = self.write_payload(update_pkt).await;
                            sleep(Duration::from_millis(60)).await;
                        }
                        if let Some(packet) = link.opening() { self.write_payload(packet).await?; }
                    }
                    continue;
                }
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
                                (local_device_info, auth_state.active_keys.as_ref())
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
                        if peer_wifi_disabled(&peer_dev) {
                            warn!(
                                %self.endpoint,
                                wifi_switch = peer_dev.wifi_switch,
                                wifi_connect_status = peer_dev.wifi_connect_status,
                                "Peer phone Wi-Fi switch is disabled; cannot establish LAN or Wi-Fi Direct MirrorCast"
                            );
                            bail!("对端手机未开启 Wi-Fi，无法建立局域网或 Wi-Fi Direct 投屏连接");
                        }
                    }

                    if !cast_route_requested {
                        let Some(cast_p2p_query) =
                            p2p.build_p2p_upgrade_query_frame_for_service(&service_name, false)
                        else {
                            bail!("局域网连接不可达，且当前策略不允许或不支持 Wi-Fi Direct (P2P) 投屏回退");
                        };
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
                                &cast_p2p_query,
                            ) {
                                info!(
                                    %self.endpoint,
                                    "Requesting com.xiaomi.mirror:cast with role-checked Wi-Fi Direct (P2P) ServerQuery over BLE GATT"
                                );
                                let _ = self.write_payload(&pkt).await;
                            }
                        }
                    }
                }
            }

            if let Some(control) = link.control(payload)? {
                if let Some(packet) = control.opening { self.write_payload(packet).await?; }
                for logi in &control.frames {
                        let is_mc_frame =
                            crate::continuity::netbus::routes::is_ble_message_center_frame(
                                logi,
                                open_mc_first,
                                logi_conn_id_mc,
                                cast_route_requested,
                            );
                        if is_mc_frame {
                            if logi.local_id != 0 && logi.remote_id != 0 {
                                if let Ok(id) = u8::try_from(logi.local_id) {
                                    mc_peer_logical_id = id;
                                }
                            }
                        } else if logi.logi_conn_id == logi_conn_id_cast
                            && (logi.remote_id == 0 || logi.remote_id == u32::from(cast_local_id))
                            && logi.local_id != 0
                        {
                            if let Ok(id) = u8::try_from(logi.local_id) {
                                peer_logical_id = id;
                            }
                        }
                        let Ok(inner) =
                            decode_protocol_logical_frame(logi, auth_state.active_keys.as_ref())
                        else {
                            continue;
                        };

                        if let Some(upg) = &inner.upgrade {
                            if let Some(avail) = &upg.server_available {
                                anyhow::ensure!(
                                    p2p.allow_client_join_for_service(&service_name, false),
                                    "未授权的投屏客户端切网入组请求，请接入同一局域网后重试"
                                );
                                if let Some(srv_cfg) = &avail.server_config {
                                    if let Some(p2p_cfg) = &srv_cfg.wifi_p2p_config {
                                        let Some(resolved_peer_id) = validate_cast_p2p_offer_frame(
                                            logi,
                                            &inner,
                                            is_mc_frame,
                                            cast_local_id,
                                            logi_conn_id_cast,
                                            peer_logical_id,
                                            auth_state.active_keys.is_some(),
                                        )? else {
                                            continue;
                                        };
                                        peer_logical_id = resolved_peer_id;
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
                                            channel = p2p_cfg.channel,
                                            band_type = p2p_cfg.band_type,
                                            auth_type = p2p_cfg.auth_type,
                                            has_bssid = !p2p_cfg.mac_addr.trim().is_empty(),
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
                            if let Some(peer_query) = upg.server_query.as_ref() {
                                if p2p.allow_host_autonomous_go(&service_name, false)
                                    && peer_query.can_be_client
                                {
                                    let keys = auth_state
                                        .active_keys
                                        .as_ref()
                                        .context("投屏本地 Autonomous GO 协商缺少认证密钥")?;
                                    let ack_inner =
                                        crate::continuity::netbus::routes::accepted_response_ack();
                                    if let Ok(ack_pkt) = encode_logical_packet(
                                        cast_local_id,
                                        peer_logical_id,
                                        logi_conn_id_cast,
                                        &ack_inner,
                                        Some(keys),
                                    ) {
                                        let _ = self.write_payload(&ack_pkt).await;
                                    }
                                    let local_device_type = identity
                                        .as_ref()
                                        .map_or(
                                            crate::host::device_profile::DeviceMode::XiaomiPc
                                                .device_type(),
                                            |id| id.device_type,
                                        );
                                    let hosted = interconnect_core::sdk::protocol::p2p::PreparedOutboundLocalGo::prepare(
                                        p2p,
                                        &service_name,
                                        false,
                                        Some(peer_query),
                                        local_device_type,
                                        &interconnect_core::driver_api::StopToken::default(),
                                    )?;
                                    let avail_inner =
                                        crate::continuity::wire::netbus_frame::upgrade_inner_frame(
                                            hosted.server_available().clone(),
                                        );
                                    let avail_pkt = encode_logical_packet(
                                        cast_local_id,
                                        peer_logical_id,
                                        logi_conn_id_cast,
                                        &avail_inner,
                                        Some(keys),
                                    )?;
                                    self.write_payload(&avail_pkt).await?;
                                    return Ok(MirrorBleNegotiatedEndpoint::LocalGo {
                                        hosted,
                                        cast_local_id,
                                        peer_logical_id,
                                        logi_conn_id_cast,
                                        channel_client: channel,
                                        learned_d2d,
                                    });
                                }
                                anyhow::ensure!(
                                    p2p.allow_client_join_for_service(&service_name, false),
                                    "当前策略不允许投屏切换主 Wi-Fi 入组，请接入同一局域网后重试"
                                );
                                let reply_upg =
                                    p2p.build_p2p_upgrade_reply_for_query(
                                        Some(peer_query),
                                        "",
                                    );
                                let mut ack_inner =
                                    crate::continuity::netbus::routes::accepted_response_ack();
                                ack_inner.upgrade = Some(reply_upg);
                                if let Ok(packet) = encode_logical_packet(
                                    cast_local_id,
                                    peer_logical_id,
                                    logi_conn_id_cast,
                                    &ack_inner,
                                    auth_state.active_keys.as_ref(),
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

                        match &inner.frame {
                            Some(logi_conn_inner_frame::Frame::Response(resp)) => {
                                if is_mc_frame {
                                    info!(
                                        %self.endpoint,
                                        status = resp.status,
                                        mc_peer_logical_id,
                                        "Received LogiConnResponse for 00150323 in Mirror P2P negotiation"
                                    );
                                    let info = local_device_info.filter(|_| resp.status == 0);
                                    let _ = auth_state.acknowledge(self, (1, mc_peer_logical_id, logi_conn_id_mc), info).await;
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
                                        let _ = auth_state.acknowledge(self, (cast_local_id, peer_logical_id, logi_conn_id_cast), None).await;
                                    }
                                }
                            }
                            Some(frame @ (logi_conn_inner_frame::Frame::AuthHandshake(_) | logi_conn_inner_frame::Frame::SyncInfo(_))) => {
                                let route = crate::continuity::netbus::ble_session::reply_route(logi, is_mc_frame, cast_local_id);
                                if let Some(packet) = auth_state.handshake_reply(frame, route, true) {
                                    self.write_payload(&packet).await?;
                                }
                                if let Some(sk) = auth_state.pending_open_key() {
                                    learned_d2d = Some((sk, auth_state.peer_key_index));
                                    let req_in = if open_mc_first && route.0 == 1 {
                                        crate::continuity::netbus::ble_session::message_center_request(true)
                                    } else {
                                        let Some(query) = p2p
                                            .build_p2p_upgrade_query_frame_for_service(&service_name, false)
                                        else {
                                            bail!("当前策略不允许或不支持 Wi-Fi Direct (P2P) 投屏直连");
                                        };
                                        build_cast_request_inner(&channel, &query)
                                    };
                                    auth_state.open_authenticated(self, route, &req_in).await?;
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
                                    let Some(cast_p2p_query) = p2p
                                        .build_p2p_upgrade_query_frame_for_service(&service_name, false)
                                    else {
                                        bail!("局域网连接不可达，且当前策略不允许或不支持 Wi-Fi Direct (P2P) 投屏回退");
                                    };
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
                                            &cast_p2p_query,
                                        ) {
                                            info!(
                                                %self.endpoint,
                                                "Requesting com.xiaomi.mirror:cast with role-checked Wi-Fi Direct (P2P) ServerQuery after MC disconnect"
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
        // 手机 P2P 固定子网 192.168.49.1 不是局域网地址
        assert!(!should_use_ble_lan_shortcut(
            p2p_ep,
            true,
            P2pPreference::Auto,
            &BleMirrorLanPolicy::AllowExcept(Vec::new()),
        ));
        // CGNAT 100.64.0.0/10 与校园网非 RFC1918 同子网地址在 same_subnet == true 时允许走 LAN 短路
        for campus_ep in [
            "100.64.10.20:60109".parse().unwrap(),
            "198.51.100.20:60109".parse().unwrap(),
        ] {
            assert!(should_use_ble_lan_shortcut(
                campus_ep,
                true,
                P2pPreference::Auto,
                &BleMirrorLanPolicy::AllowExcept(Vec::new()),
            ));
            assert!(!should_use_ble_lan_shortcut(
                campus_ep,
                false,
                P2pPreference::Auto,
                &BleMirrorLanPolicy::AllowExcept(Vec::new()),
            ));
        }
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

    #[test]
    fn peer_wifi_disabled_triggers_only_when_switch_off_and_no_ip() {
        let mut dev = TrustedDeviceInfoFrame::default();
        assert!(!peer_wifi_disabled(&dev));

        dev.wifi_switch = 1;
        assert!(!peer_wifi_disabled(&dev));

        dev.wifi_switch = 2;
        assert!(peer_wifi_disabled(&dev));

        dev.ip = "192.0.2.10".into();
        assert!(!peer_wifi_disabled(&dev));
    }

    #[test]
    fn cast_p2p_offer_validates_encryption_route_and_peer_logical_id() {
        use crate::continuity::wire::netbus_frame::{
            LogiConnFrame, LogiConnInnerFrame, LogiConnResponseFrame,
        };

        let base_logi = LogiConnFrame {
            local_id: 0,
            remote_id: 2,
            logi_conn_id: 305,
            encrypt: true,
            ..Default::default()
        };
        let empty_inner = LogiConnInnerFrame::default();

        // 对端未分配 local_id 时保留 0，绝不误指向 MessageCenter (1)。
        assert_eq!(
            validate_cast_p2p_offer_frame(&base_logi, &empty_inner, false, 2, 305, 0, true)
                .unwrap(),
            Some(0)
        );
        // 分配了非零 local_id 时正确绑定。
        let assigned = LogiConnFrame {
            local_id: 6,
            ..base_logi.clone()
        };
        assert_eq!(
            validate_cast_p2p_offer_frame(&assigned, &empty_inner, false, 2, 305, 0, true).unwrap(),
            Some(6)
        );
        // MessageCenter 帧或路由编号不匹配时跳过。
        assert_eq!(
            validate_cast_p2p_offer_frame(&assigned, &empty_inner, true, 2, 305, 0, true).unwrap(),
            None
        );
        let wrong_conn = LogiConnFrame {
            logi_conn_id: 304,
            ..assigned.clone()
        };
        assert_eq!(
            validate_cast_p2p_offer_frame(&wrong_conn, &empty_inner, false, 2, 305, 0, true)
                .unwrap(),
            None
        );
        // 未加密 ServerAvailable 必须拒绝。
        let unencrypted = LogiConnFrame {
            encrypt: false,
            ..assigned.clone()
        };
        assert!(
            validate_cast_p2p_offer_frame(&unencrypted, &empty_inner, false, 2, 305, 0, true)
                .is_err()
        );
        // 同帧携带非零拒绝 Response 时必须立即报错。
        let rejected_inner = LogiConnInnerFrame {
            frame: Some(logi_conn_inner_frame::Frame::Response(
                LogiConnResponseFrame {
                    status: 15035,
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let err = validate_cast_p2p_offer_frame(&assigned, &rejected_inner, false, 2, 305, 0, true)
            .unwrap_err();
        assert!(err.to_string().contains("15035"), "{err:#}");
    }
}
