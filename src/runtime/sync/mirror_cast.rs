//! 妙享投屏（`com.xiaomi.mirror:cast`）控制信令与数据通道路由。
//!
//! 职责划分：
//! - 优先复用当前已认证的活跃 WLAN KCP 会话发起 `com.xiaomi.mirror:cast` 子路由；
//! - 若活跃 SDK 会话不可用、在断网窗口里超时，或设备仅 BLE 在线，则由 SDK 认证 LAN
//!   根线路并在不可达时回退至 BLE GATT 协商，获取最新 LAN 端口
//!   或请求手机建立 Wi-Fi Direct (P2P) Group Owner 后完成数据通道建连；
//! - 通过 [`SubrouteOpeningGuard`] 保证任何异常或提前退出均释放子路由握手锁，不阻塞重试。

use super::{
    fallback_persisted_kcp_addr, load_peer_d2d_key, save_peer_d2d_key,
    select_freshest_d2d,
};
use crate::services::mirror::ble_gatt::MirrorGattSession;
use crate::services::mirror::ble_gatt::{BleMirrorLanPolicy, MirrorBleNegotiatedEndpoint};
use crate::continuity::auth::chain::{SameAccountClientHandshake, SameAccountClientPhase};
use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use crate::continuity::channel_rpc::{
    build_negotiation_request, decode_channel_protocol, encode_encrypted_fragments,
    encode_encrypted_fragments_with_cipher, finish_plugin_channel, new_channel_cipher,
    parse_negotiation_response, receive_encrypted_business_packet_with_cipher, unwrap_packet_bytes,
    wrap_packet_bytes, ChannelRpcClient, ResponseOfPeerPort, CHANNEL_FRAGMENT_PLAINTEXT_LEN,
    CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
};
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::logical_channel::{
    decode_connected_payload, decode_connected_raw_payload_v2, decode_protocol_logical_frame,
    encode_connected_payload_v2, encode_protocol_miconnect_frame,
};
use crate::continuity::wire::netbus_frame::{
    auth_handshake_inner_frame,
    build_miconnect_physical_keep_alive_request, build_miconnect_physical_keep_alive_response,
    build_miconnect_physical_sync_request, decode_miconnect_frame, decode_phys_reuse_payload_v2,
    phys_conn_frame, request_inner_frame,
    response_ack_inner_frame, upgrade_inner_frame, AuthHandshakeFrame,
    ConnectMediumClientConfig, DeviceInfo, LogiConnClientIntroductionFrame, LogiConnRequestFrame,
    LogiConnResponseAckFrame, LogiConnUpgradeFrame, NetworkInfo,
    OptionalBool, PhysConnExtOptions, PhysConnFrameType, PhysConnKeepAliveRequestFrame,
    PhysConnSyncDeviceInfoRequestFrame, WifiCapabilites, WifiP2pConfig,
    TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
};
use crate::continuity::wire::trans_packet::{decode_trans_packet, encode_trans_packet};
use crate::continuity::transport::p2p::{self as wifi_p2p, P2pPreference};
use interconnect_core::driver_api::wifi_p2p::P2pJoinGuard;
use interconnect_core::{driver_api::StopToken, sdk::protocol::peer::ShortDeviceId};
use crate::runtime::Runtime;
use crate::services::mirror::protocol::{
    MirrorCastChannelService, MirrorCastMessage, ProtoScreenAction, ProtoTrust,
    MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE, MIRROR_CAST_TRUST_LEVEL,
};
use crate::services::mirror::session::CastSessionState;
use anyhow::{bail, Context};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use prost::Message as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod native;
/// Wi-Fi Direct (P2P) KCP 控制建连物理响应超时与总超时。
const P2P_PHYS_SYNC_TIMEOUT: Duration = Duration::from_secs(6);
const P2P_CTRL_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
/// 数据通道已建立后等待手机下发 `ON_CREATE` 并开始 RTSP 推流的启动超时。
const MIRROR_DATA_STARTUP_TIMEOUT: Duration = Duration::from_secs(25);
const MIRROR_DATA_MAX_DURATION: Duration = Duration::from_secs(3600);

/// 投屏子路由握手锁定守卫：确保任何错误或提前返回时都清理 `subroute_opening_at` 而不破坏已建立会话。
struct SubrouteOpeningGuard {
    mirror_cast: Arc<MirrorCastChannelService>,
    targets: Vec<String>,
    stop: Option<StopToken>,
}

impl SubrouteOpeningGuard {
    fn new(
        mirror_cast: Arc<MirrorCastChannelService>,
        primary: &str,
        secondary: Option<&str>,
    ) -> Self {
        let mut targets = Vec::new();
        for raw in std::iter::once(primary).chain(secondary) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && !targets
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                targets.push(trimmed.to_string());
            }
        }
        let guard = Self {
            mirror_cast,
            targets,
            stop: None,
        };
        guard.refresh();
        guard
    }

    /// 在耗时的 BLE 协商与 Wi-Fi Direct 入组前刷新锁定时间戳，防止 10 秒窗口过期导致重复触发。
    fn refresh(&self) {
        if self.stop.as_ref().is_some_and(StopToken::is_stopped) { return; }
        for target in &self.targets {
            self.mirror_cast.mark_subroute_opening(target);
        }
    }
}

impl Drop for SubrouteOpeningGuard {
    fn drop(&mut self) {
        if self.stop.as_ref().is_some_and(StopToken::is_stopped) { return; }
        for target in &self.targets {
            self.mirror_cast.clear_subroute_opening(target);
        }
    }
}

struct P2pUpgradeContext {
    p2p_config: WifiP2pConfig,
    local_p2p_ip: String,
    cast_local_id: u8,
    peer_logical_id: u8,
    logi_conn_id_cast: u32,
}

struct MirrorControlReady {
    ctrl_session: XiaomiKcpSession,
    data_port: u16,
    server_channel_id: u32,
    transport_key: [u8; 32],
    user_security_key: [u8; 32],
    peer_ip: std::net::IpAddr,
}

/// 根据已失败的局域网端点集合与强制 P2P 标志构造 BLE GATT 协商策略。
pub(crate) fn next_ble_lan_policy(
    failed_lan_addrs: &[SocketAddr],
    force_p2p: bool,
) -> BleMirrorLanPolicy {
    if force_p2p {
        BleMirrorLanPolicy::ForceP2p
    } else {
        BleMirrorLanPolicy::AllowExcept(failed_lan_addrs.to_vec())
    }
}

impl Runtime {
    fn persist_mirror_d2d_key(
        &self,
        data_dir: &Path,
        dev_id_upper: &str,
        peer_did: Option<&str>,
        learned: ([u8; 32], u32),
    ) {
        self.transport
            .ble_learned_d2d
            .lock()
            .unwrap()
            .insert(dev_id_upper.to_string(), learned);
        if let Some(did) = peer_did {
            save_peer_d2d_key(data_dir, did, learned.0, learned.1, None);
        }
    }

    pub(crate) fn send_xiaomi_mirror_cast(
        self: &Arc<Self>,
        target_device_id: &str,
    ) -> bool {
        let Some(stop) = self.engine.stop_token() else { return false; };
        if self.check_native_mirror_run(&stop).is_err() { return false; }
        let target = target_device_id.trim().to_string();
        let devices = self.current_visible_discovered_devices();
        let matched_device = if target.is_empty() {
            devices.iter().find(|d| d.supports_automatic_session() && !d.kcp_socket_addresses().is_empty())
                .or_else(|| devices.iter().find(|d| d.supports_automatic_session()))
        } else {
            match super::resolve_visible_device(&devices, &target) {
                Ok(device) => device,
                Err(error) => { self.set_last_error(format!("投屏目标无效：{error}")); return false; }
            }
        }.cloned();
        let Some(matched_device) = matched_device else { return false; };
        let mut guard = SubrouteOpeningGuard::new(self.plugin_host.mirror_cast.clone(), &matched_device.device_id, Some(&target));
        guard.stop = Some(stop.clone());
        let Ok(bindings) = self.session_bindings() else { return false; };
        let runtime = Arc::clone(self);
        std::thread::Builder::new()
            .name("xiaomi-mirror-initiator".into())
            .spawn(move || {
                if let Err(err) = runtime.start_mirror_via_continuity_kcp(matched_device, &guard, &stop, bindings.p2p) {
                    tracing::warn!(
                        %target,
                        ?err,
                        "投屏线路开通失败"
                    );
                    if !stop.is_stopped() { runtime.set_last_error(format!("投屏连接失败：{err}")); }
                }
            })
            .is_ok()
    }

    fn start_mirror_via_continuity_kcp(
        self: &Arc<Self>,
        matched_device: crate::continuity::discovery::mdns::DiscoveredXiaomiDevice,
        opening_guard: &SubrouteOpeningGuard,
        stop: &StopToken,
        transport: Arc<crate::continuity::transport::p2p::P2pTransport>,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        let data_dir = self.config.data_dir.clone();
        let dev_id_upper = matched_device.device_id.trim().to_ascii_uppercase();
        let peer_did = self.current_credential().and_then(|account| super::devices::peer_did_for_short_id_in_account(&data_dir, &dev_id_upper, &account.user_id));
        let pin = peer_did.as_deref().and_then(ShortDeviceId::from_cert_did);

        let live_d2d = self
            .transport
            .ble_learned_d2d
            .lock()
            .unwrap()
            .get(&dev_id_upper)
            .copied();
        let disk_d2d = peer_did
            .as_deref()
            .and_then(|did| load_peer_d2d_key(&data_dir, did));
        let d2d = select_freshest_d2d(live_d2d, disk_d2d);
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
        let local_device_info = identity
            .as_ref()
            .zip(raw_cred)
            .map(|(id, cred)| self.build_local_trusted_device_info(id, cred));

        let mut kcp_addrs = matched_device.kcp_socket_addresses();
        if kcp_addrs.is_empty() {
            if let Some(addr) = fallback_persisted_kcp_addr(
                &data_dir,
                &matched_device.device_id,
                self.current_credential()
                    .as_ref()
                    .map(|token| token.user_id.as_str()),
            ) {
                kcp_addrs.push(addr);
            }
        }

        let mut failed_lan_addrs = Vec::new();
        let mut lan_err: Option<anyhow::Error> = None;

        // 阶段 1：局域网认证和投屏 RPC 一律由 SDK 所有。同账号可信缓存只用于提供候选地址。
        if self.p2p_policy.p2p_preference() != P2pPreference::Always {
            let lan_addr = kcp_addrs.first().copied();
            match self.wait_native_mirror_peer(&matched_device, pin, lan_addr, false, stop, opening_guard) {
                Ok(peer) => return self.open_native_mirror_cast(&peer, stop, opening_guard),
                Err(err) => {
                    self.check_native_mirror_run(stop)?;
                    if let Some(lan_addr) = lan_addr { failed_lan_addrs.push(lan_addr); }
                    tracing::debug!(?lan_addr, %err, "原生 WLAN 未就绪，尝试 BLE 网络协商");
                    lan_err = Some(err);
                }
            }
        }

        // 阶段 2：LAN 不可用或快速探测失败后，经 BLE GATT 刷新手机网络信息或建组 Wi-Fi Direct P2P。
        let ble_addr = self.admitted_ble_route_address(&dev_id_upper);
        let adapter = self.ble_central();
        let (Some(addr), Some(adapter)) = (ble_addr, adapter) else {
            if let Some(err) = lan_err {
                bail!("局域网直连失败且当前无可用 BLE 路由回退至 Wi-Fi Direct：{err}");
            }
            bail!(
                "设备 {} 无局域网 KCP 地址且无可用 BLE 路由",
                matched_device.device_id
            );
        };

        let mut force_p2p = self.p2p_policy.p2p_preference() == P2pPreference::Always;
        loop {
            self.check_native_mirror_run(stop)?;
            opening_guard.refresh();
            let lan_policy = next_ble_lan_policy(&failed_lan_addrs, force_p2p);
            tracing::info!(
                %addr,
                device_id = %matched_device.device_id,
                ?lan_policy,
                "Negotiating MirrorCast endpoint over BLE GATT"
            );
            let local_dev_name = self.device_name();
            let d2d_for_ble = d2d_keys.clone();
            let cred_for_ble = local_cred.clone();
            let id_for_ble = identity.clone();
            let info_for_ble = local_device_info.clone();
            let adapter_for_ble = Arc::clone(&adapter);
            let route_runtime = Arc::clone(self);
            let route_id = matched_device.device_id.clone();
            let account_generation = self.account_session_generation();
            let route_stop = stop.clone();
            let negotiated = crate::host::async_rt::block_on(async move {
                let can_connect = || {
                    route_runtime.account_session_generation() == account_generation
                        && !route_stop.is_stopped() && route_runtime.effective_mirror_relay_enabled()
                        && route_runtime.admitted_ble_route_address(&route_id) == Some(addr)
                };
                MirrorGattSession::negotiate_mirror_p2p_over_gatt(
                    adapter_for_ble,
                    addr,
                    route_runtime.local_ble_short_id(),
                    &local_dev_name,
                    d2d_for_ble,
                    peer_key_index,
                    cred_for_ble,
                    id_for_ble,
                    info_for_ble,
                    lan_policy,
                    &can_connect,
                    &route_runtime.p2p_policy,
                )
                .await
            })?;
            self.check_native_mirror_run(stop)?;

            match negotiated {
                MirrorBleNegotiatedEndpoint::Lan {
                    kcp_addr,
                    learned_d2d,
                } => {
                    if let Some(new_d2d) = learned_d2d {
                        self.persist_mirror_d2d_key(&data_dir, &dev_id_upper, peer_did.as_deref(), new_d2d);
                        d2d_keys = Some(DirectionalD2dKeys::from_shared_session_key(new_d2d.0));
                        peer_key_index = Some(new_d2d.1);
                    }
                    match self.wait_native_mirror_peer(&matched_device, pin, Some(kcp_addr), true, stop, opening_guard) {
                        Ok(peer) => return self.open_native_mirror_cast(&peer, stop, opening_guard),
                        Err(err) => {
                            self.check_native_mirror_run(stop)?;
                            tracing::warn!(
                                %kcp_addr,
                                ?err,
                                "BLE-refreshed LAN KCP endpoint failed; retrying BLE GATT with ForceP2p"
                            );
                            failed_lan_addrs.push(kcp_addr);
                            if !force_p2p {
                                force_p2p = true;
                                continue;
                            }
                            return Err(err);
                        }
                    }
                }
                MirrorBleNegotiatedEndpoint::P2p {
                    p2p_config,
                    kcp_addr,
                    cast_local_id,
                    peer_logical_id,
                    logi_conn_id_cast,
                    channel_client,
                    learned_d2d,
                } => {
                    if let Some(new_d2d) = learned_d2d {
                        self.persist_mirror_d2d_key(&data_dir, &dev_id_upper, peer_did.as_deref(), new_d2d);
                        d2d_keys = Some(DirectionalD2dKeys::from_shared_session_key(new_d2d.0));
                        peer_key_index = Some(new_d2d.1);
                    }
                    opening_guard.refresh();
                    transport.stop.check()?;
                    let association =
                        wifi_p2p::connect_to_phone_p2p_group(transport.policy.driver(), &p2p_config, transport.stop.clone())
                            .context("加入手机 Wi-Fi Direct (P2P) 群组失败")?;
                    let local_p2p_ip = association.local_addr.to_string();
                    let p2p_join_guard = Some(association.guard);
                    opening_guard.refresh();
                    self.check_native_mirror_run(stop)?;
                    let p2p_ctx = P2pUpgradeContext {
                        p2p_config,
                        local_p2p_ip,
                        cast_local_id,
                        peer_logical_id,
                        logi_conn_id_cast,
                    };
                    let ready = self.connect_mirror_p2p_control_and_data(
                        &data_dir,
                        &dev_id_upper,
                        peer_did.as_deref(),
                        &identity,
                        &local_cred,
                        &mut d2d_keys,
                        &mut peer_key_index,
                        kcp_addr,
                        &p2p_ctx,
                        channel_client,
                        P2P_PHYS_SYNC_TIMEOUT,
                        P2P_CTRL_TOTAL_TIMEOUT,
                        stop,
                    )?;
                    // 将 p2p_join_guard 一直保持至数据循环退出，投屏结束或失败时自动恢复原 Wi-Fi。
                    return self.run_mirror_data_loop(
                        &matched_device.device_id,
                        peer_did.as_deref(),
                        ready,
                        p2p_join_guard,
                        stop,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_mirror_p2p_control_and_data(
        &self,
        data_dir: &Path,
        dev_id_upper: &str,
        peer_did: Option<&str>,
        identity: &Option<DeviceIdentity>,
        local_cred: &Option<(String, Vec<u8>)>,
        d2d_keys: &mut Option<DirectionalD2dKeys>,
        peer_key_index: &mut Option<u32>,
        target_kcp_addr: SocketAddr,
        p2p_ctx: &P2pUpgradeContext,
        existing_channel: ChannelRpcClient,
        phys_sync_timeout: Duration,
        ctrl_total_timeout: Duration,
        stop: &StopToken,
    ) -> anyhow::Result<MirrorControlReady> {
        self.check_native_mirror_run(stop)?;
        // BLE 已完成业务线路协商；P2P 建链只恢复这条线路，不另建普通 WLAN 根会话。
        let local_short_id = identity.as_ref().and_then(|id| {
            let bytes = URL_SAFE_NO_PAD.decode(&id.did).ok()?;
            (bytes.len() >= 4).then(|| {
                format!(
                    "{:02X}{:02X}{:02X}{:02X}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                )
            })
        }).unwrap_or_else(|| hex::encode_upper(self.local_ble_short_id()));
        let uid_hash_hex = identity
            .as_ref()
            .map(|id| id.uid.as_str())
            .or_else(|| local_cred.as_ref().map(|(uid, _)| uid.as_str()))
            .filter(|u| !u.is_empty())
            .map(|u| hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(u)))
            .unwrap_or_default();

        let channel = existing_channel;
        let transport_key = channel.transport_key();
        let user_security_key = channel.user_security_key();
        let service_name = MIRROR_CAST_FULL_SERVICE_NAME.to_string();
        let kcp_conn_type: u32 = 32;
        let kcp_phys_medium: u32 = 32;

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
        let logi_conn_id = p2p_ctx.logi_conn_id_cast;

        let identity_for_hs = identity.clone();
        let mut handshake = identity
            .clone()
            .and_then(|id| SameAccountClientHandshake::new(id, Vec::new(), None).ok());

        let phys_req = PhysConnSyncDeviceInfoRequestFrame {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            device_info: Some(DeviceInfo {
                field1_unknown: 0,
                device_id: local_short_id.clone(),
                has_temp_device_id: !uid_hash_hex.is_empty(),
                temp_device_id: uid_hash_hex,
                device_type: 4,
                device_name: self.config.device_name.clone(),
                field7_unknown: 0,
                field8_unknown: String::new(),
                group_id: 0,
                wifi_capabilities: Some(WifiCapabilites {
                    value: self.p2p_policy.wifi_capabilities(Some(false)),
                }),
                field11_unknown: None,
                field12_unknown: None,
                field13_unknown: 0,
                field14_unknown: 0,
                field15_unknown: String::new(),
                field16_unknown: String::new(),
            }),
            local_medium_type: kcp_phys_medium,
            conn_private_data: Vec::new(),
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

        tracing::info!(
            %target_kcp_addr,
            "连接 BLE 已协商的 Wi-Fi Direct 投屏控制线路"
        );
        let mut ctrl_session = {
            // Wi-Fi Direct 刚关联完成时，部分网卡/路由可能在百毫秒内尚未完全就绪，最多重试 12 次。
            let mut last_err = None;
            let mut connected = None;
            for _ in 0..12 {
                self.check_native_mirror_run(stop)?;
                match XiaomiKcpSession::connect(target_kcp_addr) {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            connected.ok_or_else(|| {
                last_err.unwrap_or_else(|| anyhow::anyhow!("P2P KCP control connect failed"))
            })?
        };
        ctrl_session.send_message(&phys_packet)?;

        let mut active_d2d_keys = d2d_keys.clone();
        let mut peer_logical_id = p2p_ctx.peer_logical_id;
        let effective_cast_local_id = u32::from(p2p_ctx.cast_local_id);
        let mut cast_used_auth_handshake = false;
        let mut p2p_intro_sent = false;
        let mut received_any_ctrl_packet = false;
        let mut learned_peer_key_index = peer_key_index.unwrap_or(1);
        let mut peer_port_endpoint: Option<(u16, u32)> = None;
        let ctrl_start = Instant::now();
        let ctrl_deadline = ctrl_start + ctrl_total_timeout;

        while Instant::now() < ctrl_deadline && peer_port_endpoint.is_none() {
            self.check_native_mirror_run(stop)?;
            let Ok(msg) = ctrl_session.receive_message(Duration::from_millis(250)) else {
                if !received_any_ctrl_packet && ctrl_start.elapsed() >= phys_sync_timeout {
                    bail!("对端 KCP 控制端点 {target_kcp_addr} 在 {phys_sync_timeout:?} 内无任何响应");
                }
                continue;
            };
            received_any_ctrl_packet = true;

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
                            phys_conn_frame::Frame::SyncDeviceInfoResponse(resp),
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
                        if phys.frame_type == PhysConnFrameType::SyncDeviceInfoResponse as i32 {
                            if let Some(keys) = active_d2d_keys.as_ref() {
                                let p2p = p2p_ctx;
                                if !p2p_intro_sent {
                                    p2p_intro_sent = true;
                                    let wifi = self.p2p_policy.local_wifi_info();
                                    let (wifi_mac, actual_freq) = (wifi.mac_addr, wifi.frequency_mhz);
                                    let intro_freq = if p2p.p2p_config.channel >= 2400 {
                                        p2p.p2p_config.channel
                                    } else {
                                        actual_freq
                                    };
                                    let intro_upgrade = LogiConnUpgradeFrame {
                                        frame_type: 3, // ClientIntroduction
                                        server_available: None,
                                        server_query: None,
                                        client_introduction: Some(
                                            LogiConnClientIntroductionFrame {
                                                device_id: local_short_id.clone(),
                                                private_data: Vec::new(),
                                                need_ack: true,
                                                ip_addr: p2p.local_p2p_ip.clone(),
                                                client_config: Some(ConnectMediumClientConfig {
                                                    medium_type: 32,
                                                    frequency: intro_freq,
                                                    band_or_cap: self.p2p_policy.wifi_capabilities(Some(
                                                        false,
                                                    )),
                                                    mac_addr: wifi_mac,
                                                    wlan_info: String::new(),
                                                }),
                                            },
                                        ),
                                        client_introduction_ack: None,
                                    };
                                    // 1. 独立发送 `Upgrade(ClientIntroduction)`，取消手机侧 8 秒 P2P 升级超时定时器。
                                    let intro_inner = upgrade_inner_frame(intro_upgrade.clone());
                                    if let Ok(outer_upg) = encode_protocol_miconnect_frame(
                                        p2p.cast_local_id,
                                        p2p.peer_logical_id,
                                        p2p.logi_conn_id_cast,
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
                                    // 2. 同时在 `LogiConnResponseAck` 中携带 `ClientIntroduction`，推进 `LogicalConnection` 状态机。
                                    let mut ack_inner =
                                        response_ack_inner_frame(LogiConnResponseAckFrame {
                                            status: 0,
                                            private_data: Vec::new(),
                                            first_sequence: 0,
                                            options: None,
                                        });
                                    ack_inner.upgrade = Some(intro_upgrade);
                                    if let Ok(outer) = encode_protocol_miconnect_frame(
                                        p2p.cast_local_id,
                                        p2p.peer_logical_id,
                                        p2p.logi_conn_id_cast,
                                        &ack_inner,
                                        Some(keys),
                                    ) {
                                        if let Ok(pkt) = encode_trans_packet(
                                            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                            &outer,
                                        ) {
                                            tracing::info!(
                                                logi_conn_id = p2p.logi_conn_id_cast,
                                                peer_logical_id = p2p.peer_logical_id,
                                                local_p2p_ip = %p2p.local_p2p_ip,
                                                intro_freq,
                                                "Sent P2P Upgrade(ClientIntroduction) + LogiConnResponseAck for MirrorCast"
                                            );
                                            let _ = ctrl_session.send_message(&pkt);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    for logi in &all_logi_frames {
                        let is_cast_frame = logi.remote_id == effective_cast_local_id
                            || logi.logi_conn_id == logi_conn_id;
                        if !is_cast_frame {
                            continue;
                        }
                        if logi.local_id != 0 {
                            peer_logical_id = logi.local_id as u8;
                        }
                        if let Ok(inner) =
                            decode_protocol_logical_frame(logi, active_d2d_keys.as_ref())
                        {
                            match &inner.frame {
                                Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Response(resp)) => {
                                    {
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
                                        if let Ok(frame_bytes) = encode_protocol_miconnect_frame(
                                            effective_cast_local_id as u8,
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
                                                if let Ok(connected) = encode_connected_payload_v2(
                                                    peer_logical_id,
                                                    &req_port_pkt,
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
                                Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::AuthHandshake(auth)) => {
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
                                                let learned = (*sk, learned_peer_key_index);
                                                self.persist_mirror_d2d_key(
                                                    data_dir,
                                                    dev_id_upper,
                                                    peer_did,
                                                    learned,
                                                );
                                                *d2d_keys = Some(keys.clone());
                                                *peer_key_index = Some(learned_peer_key_index);
                                                let route_local_id = (logi.remote_id as u8).max(1);
                                                let route_peer_id = (logi.local_id as u8).max(1);
                                                let route_conn_id = logi.logi_conn_id;
                                                let req_in = request_inner.clone();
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
                                Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::SyncInfo(sync_info)) => {
                                    if sync_info.device_key == 0 {
                                        if logi.logi_conn_id == logi_conn_id {
                                            cast_used_auth_handshake = true;
                                        }
                                        if handshake.as_ref().is_none_or(|hs| {
                                            hs.phase() != SameAccountClientPhase::NotStarted
                                        }) {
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
                                                    let route_local_id =
                                                        (logi.remote_id as u8).max(1);
                                                    let route_peer_id =
                                                        (logi.local_id as u8).max(1);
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
                                Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Disconnect(disc)) => {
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

        Ok(MirrorControlReady {
            ctrl_session,
            data_port,
            server_channel_id,
            transport_key,
            user_security_key,
            peer_ip: target_kcp_addr.ip(),
        })
    }

    fn run_mirror_data_loop(
        &self,
        dev_id: &str,
        peer_did: Option<&str>,
        mut ready: MirrorControlReady,
        _p2p_join_guard: Option<Box<dyn P2pJoinGuard>>,
        stop: &StopToken,
    ) -> anyhow::Result<()> {
        self.check_native_mirror_run(stop)?;
        let data_addr = SocketAddr::new(ready.peer_ip, ready.data_port);
        tracing::info!(
            %data_addr,
            server_channel_id = ready.server_channel_id,
            "Connecting com.xiaomi.mirror:cast KCP data socket"
        );
        let mut sock = XiaomiKcpSession::connect(data_addr)?;
        sock.send_message(&build_negotiation_request(ready.server_channel_id))?;
        let neg_reply = sock.receive_message(Duration::from_secs(5))?;
        parse_negotiation_response(&neg_reply, ready.server_channel_id)?;
        self.check_native_mirror_run(stop)?;

        *self.last_error.lock().unwrap() = None;
        let ip_str = ready.peer_ip.to_string();
        self.plugin_host.mirror_cast.set_peer_ip(dev_id, &ip_str);
        if let Some(did) = peer_did {
            self.plugin_host.mirror_cast.set_peer_ip(did, &ip_str);
        }
        self.plugin_host.cast.prepare_for_device(dev_id);

        let service_name = MIRROR_CAST_FULL_SERVICE_NAME;
        let route_sender = self.plugin_host.register_route_sender(dev_id, service_name);

        let session_id_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let open_msg = MirrorCastMessage::ScreenAction(ProtoScreenAction::open_mirror_screen(
            session_id_ms,
            0,
            0,
            0,
        ))
        .encode();
        let trust_msg = MirrorCastMessage::Trust(ProtoTrust::query_phone_auth_status()).encode();

        for pkt_bytes in [open_msg, trust_msg] {
            if let Ok(w) = wrap_packet_bytes(&pkt_bytes) {
                if let Ok(frags) = encode_encrypted_fragments(
                    &w,
                    &ready.transport_key,
                    CHANNEL_FRAGMENT_PLAINTEXT_LEN,
                ) {
                    for frag in frags {
                        let _ = sock.send_message(&frag);
                    }
                }
            }
        }
        let _ = sock.wait_send_drained(Duration::from_secs(3));
        tracing::info!(
            %dev_id,
            %data_addr,
            "Sent OpenMirrorScreen + QueryPhoneAuthStatus over com.xiaomi.mirror:cast"
        );

        let channel_cipher = new_channel_cipher(&ready.transport_key);
        let fallback_cipher = new_channel_cipher(&ready.user_security_key);
        let start_time = Instant::now();
        let mut last_hb = Instant::now();
        let mut saw_cast_streaming = false;
        let mut startup_timed_out = false;

        while start_time.elapsed() < MIRROR_DATA_MAX_DURATION {
            if self.check_native_mirror_run(stop).is_err() || !route_sender.is_current() {
                break;
            }
            if !saw_cast_streaming && start_time.elapsed() >= MIRROR_DATA_STARTUP_TIMEOUT {
                startup_timed_out = true;
                break;
            }

            if let Ok(ctrl_msgs) = ready.ctrl_session.poll_messages() {
                for ctrl_msg in ctrl_msgs {
                    if let Ok(tp) = decode_trans_packet(&ctrl_msg) {
                        if tp.data_type == TRANS_DATA_TYPE_PHYSICAL_PROTOCOL {
                            if let Ok(mc) = decode_miconnect_frame(tp.payload) {
                                if let Some(ref v0) = mc.frame_v0 {
                                    if let Some(ref phys) = v0.phys_conn_frame {
                                        if let Some(
                                            phys_conn_frame::Frame::KeepAliveRequest(ref req),
                                        ) = phys.frame
                                        {
                                            let now_ms = SystemTime::now()
                                                .duration_since(UNIX_EPOCH)
                                                .unwrap_or_default()
                                                .as_millis()
                                                as u64;
                                            if let Ok(resp_frame) =
                                                build_miconnect_physical_keep_alive_response(
                                                    req, now_ms,
                                                )
                                            {
                                                if let Ok(resp_pkt) = encode_trans_packet(
                                                    TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                                                    &resp_frame,
                                                ) {
                                                    let _ = ready.ctrl_session.send_message(&resp_pkt);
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
                if let Ok(ka_frame) = build_miconnect_physical_keep_alive_request(
                    PhysConnKeepAliveRequestFrame {
                        timestamp_ms: now_ms,
                        heartbeat_flags: 1,
                        ..Default::default()
                    },
                ) {
                    if let Ok(ka_pkt) =
                        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &ka_frame)
                    {
                        let _ = ready.ctrl_session.send_message(&ka_pkt);
                    }
                }
                let hb = MirrorCastMessage::Heartbeat.encode();
                if let Ok(w) = wrap_packet_bytes(&hb) {
                    if let Ok(frags) = encode_encrypted_fragments_with_cipher(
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

            self.plugin_host.flush_cast_broadcast();
            self.plugin_host.flush_route(dev_id, service_name);
            let outbound_pkts = route_sender.take_pending();
            if !outbound_pkts.is_empty() {
                for out_pkt in outbound_pkts {
                    if let Ok(w) = wrap_packet_bytes(&out_pkt) {
                        if let Ok(frags) = encode_encrypted_fragments_with_cipher(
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

            if let Ok(pkt) = receive_encrypted_business_packet_with_cipher(
                &mut sock,
                &channel_cipher,
                Some(&fallback_cipher),
                Duration::from_millis(2),
            ) {
                let inner = unwrap_packet_bytes(&pkt).unwrap_or(&pkt);
                let replies = self.plugin_host.dispatch("cast", dev_id, inner);
                for reply in replies {
                    if let Ok(w) = wrap_packet_bytes(&reply) {
                        if let Ok(frags) = encode_encrypted_fragments_with_cipher(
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

            let st = self.plugin_host.cast.current_state_for(dev_id);
            if matches!(st, CastSessionState::Streaming) {
                saw_cast_streaming = true;
            }
            if self.plugin_host.cast.is_stop_requested_for(dev_id)
                || (saw_cast_streaming
                    && matches!(st, CastSessionState::Terminated | CastSessionState::Idle))
            {
                break;
            }
        }

        if !stop.is_stopped() {
            self.plugin_host.flush_cast_broadcast();
            self.plugin_host.flush_route(dev_id, service_name);
            let _ = finish_plugin_channel(&mut sock, &ready.transport_key, Some(&route_sender));
        }

        if startup_timed_out {
            bail!("投屏数据通道已建立，但未在 25 秒内收到手机画面就绪响应");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mirror::protocol::ProtoHandshake;

    #[test]
    fn subroute_opening_guard_clears_lockout_on_drop_without_wiping_session() {
        let svc = Arc::new(MirrorCastChannelService::new(
            "DEV_PC_01",
            "Test Workstation",
        ));
        let hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
            "AABBCCDD",
            "Test Phone",
        ))
        .encode();
        svc.handle_channel_payload("AABBCCDD", &hs).unwrap();

        {
            let _guard = SubrouteOpeningGuard::new(
                Arc::clone(&svc),
                "AABBCCDD",
                Some("did-fictional-peer"),
            );
            assert!(svc.is_subroute_opening("AABBCCDD", Duration::from_secs(10)));
            assert!(svc.is_subroute_opening("did-fictional-peer", Duration::from_secs(10)));
            assert!(svc.has_session_for("AABBCCDD"));
        }

        assert!(!svc.is_subroute_opening("AABBCCDD", Duration::from_secs(10)));
        assert!(!svc.is_subroute_opening("did-fictional-peer", Duration::from_secs(10)));
        assert!(svc.has_session_for("AABBCCDD"));
    }

    #[test]
    fn next_ble_lan_policy_respects_failed_addrs_and_force_p2p() {
        let failed: SocketAddr = "10.20.30.40:60109".parse().unwrap();
        assert_eq!(
            next_ble_lan_policy(&[failed], false),
            BleMirrorLanPolicy::AllowExcept(vec![failed])
        );
        assert_eq!(
            next_ble_lan_policy(&[failed], true),
            BleMirrorLanPolicy::ForceP2p
        );
    }
}
