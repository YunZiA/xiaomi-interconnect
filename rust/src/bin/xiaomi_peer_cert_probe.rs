//! Privacy-safe first-flight Xiaomi AccountPair peer-certificate probe.
//!
//! This utility initiates the recovered `wifi_lan1` physical sync and embeds a
//! native-shaped MessageCenter SyncInfo/DeviceAuth ClientNotify. It verifies
//! the phone's ServerNotify certificate chain and ephemeral transcript against
//! the locally enrolled Xiaomi level-2 certificate, then deliberately stops
//! before ClientFinished because the Linux identity may not yet have a level-3
//! leaf certificate.
//!
//! No account identifier, device id, certificate, key, address, packet bytes,
//! device name, or clipboard contents are printed.

use anyhow::{bail, Context};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use clipboard_sync_native::{
    continuity::{
        auth::account_pair::AccountPairPeerProbe,
        discovery::mdns as discovery,
        identity::{
            account::{refresh_token, ServiceToken},
            bootstrap::BootstrapPaths,
            cert_enrol::{DeviceIdentity, IdmCertClient},
            idm_http::{is_refreshable_auth_error, PassportAuth},
            profile::{LinuxDeviceProfile, LinuxHardwareDescriptor},
            x509::VerifiedXiaomiPeer,
        },
        wire::{
            kcp::XiaomiKcpSession,
            netbus_frame::{
                auth_handshake_inner_frame, build_miconnect_logical_frame,
                build_miconnect_physical_keep_alive_response, build_miconnect_physical_sync_request,
                decode_logi_conn_inner_frame, decode_miconnect_frame, decode_sync_info_embedded_frame,
                encode_logi_conn_inner_frame, logi_conn_inner_frame, phys_conn_frame,
                sync_info_inner_frame, AuthHandshakeFrame, DeviceInfo, LogiConnFrame,
                LogiConnInnerType, LogiConnSyncInfoFrame, NetworkInfo, OptionalBool,
                PhysConnExtOptions, PhysConnFrameType, PhysConnSyncDeviceInfoRequestFrame,
                UidFeatureInfo, WifiCapabilites, TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
            },
            trans_packet::{decode_trans_packet, encode_trans_packet},
        },
    },
    host::{config::AppConfig, storage::Database},
    runtime::sync_state::XIAOMI_ACCOUNT_SID,
};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fmt,
    net::SocketAddr,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

const WIFI_LAN1_MEDIUM_TYPE: u32 = 0x100;
const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80;
const MESSAGE_CENTER_SYNC_SERVICE: &str = "00150323";
const SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
const LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;

#[derive(Debug, Clone, Copy)]
struct Options {
    scan_timeout: Duration,
    response_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            scan_timeout: Duration::from_secs(8),
            response_timeout: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptFailure {
    OpenTransport,
    EncodeBootstrap,
    SendBootstrap,
    ReceiveTransport,
    DecodeEnvelope,
    DecodePhysical,
    DecodeLogical,
    UnexpectedPhysicalFrame,
    PhysicalRejected(u32),
    MissingPhysicalDeviceInfo,
    LogicalRouteMismatch,
    UnexpectedLogicalFrame,
    PeerCertificateRejected,
    PeerSyncAccountMismatch,
    KeepAliveResponseFailed,
    Timeout {
        physical_accepted: bool,
        logical_server_notify_seen: bool,
        peer_acknowledged: bool,
    },
}

impl fmt::Display for AttemptFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenTransport => formatter.write_str("无法建立 UDP/KCP 传输"),
            Self::EncodeBootstrap => formatter.write_str("无法编码物理/逻辑引导帧"),
            Self::SendBootstrap => formatter.write_str("无法发送物理/逻辑引导帧"),
            Self::ReceiveTransport => formatter.write_str("接收 UDP/KCP 数据失败"),
            Self::DecodeEnvelope => formatter.write_str("收到无效的小米 TransPack 帧"),
            Self::DecodePhysical => formatter.write_str("收到无效的小米物理协议帧"),
            Self::DecodeLogical => formatter.write_str("收到无效的小米逻辑协议帧"),
            Self::UnexpectedPhysicalFrame => formatter.write_str("收到非预期的小米物理协议消息"),
            Self::PhysicalRejected(code) => {
                write!(formatter, "手机拒绝物理设备信息同步（结果码 {code}）")
            }
            Self::MissingPhysicalDeviceInfo => formatter.write_str("物理同步响应缺少手机设备信息"),
            Self::LogicalRouteMismatch => formatter.write_str("逻辑通道路由标识不匹配"),
            Self::UnexpectedLogicalFrame => {
                formatter.write_str("逻辑认证阶段收到非 AuthHandshake 消息")
            }
            Self::PeerCertificateRejected => {
                formatter.write_str("手机证书链或 AccountPair 临时密钥签名验证失败")
            }
            Self::PeerSyncAccountMismatch => {
                formatter.write_str("手机返回的 SyncInfo 不属于当前小米账号")
            }
            Self::KeepAliveResponseFailed => formatter.write_str("应答小米物理保活失败"),
            Self::Timeout {
                physical_accepted,
                logical_server_notify_seen,
                peer_acknowledged,
            } => write!(
                formatter,
                "等待手机认证首包超时（物理同步：{}，ServerNotify：{}，KCP 确认：{}）",
                yes_no(*physical_accepted),
                yes_no(*logical_server_notify_seen),
                yes_no(*peer_acknowledged),
            ),
        }
    }
}

impl std::error::Error for AttemptFailure {}

struct AttemptSuccess {
    peer: VerifiedXiaomiPeer,
    same_account: bool,
    certificate_did_matches_physical_hash: bool,
    certificate_did_equals_physical_id: bool,
    physical_device_type: u32,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = parse_options()?;
    let data_dir = default_data_dir()?;
    let config = AppConfig::load_or_default(data_dir.clone());
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let database = Database::open(&config.db_path()).context("open local credential database")?;
    let token_json = database
        .get_kv("xiaomi_credential")?
        .context("Xiaomi account credential is not available")?;
    let mut token: ServiceToken =
        serde_json::from_str(&token_json).context("parse stored Xiaomi account credential")?;
    validate_token(&token)?;

    let profile =
        LinuxDeviceProfile::load_or_create(&paths.profile, &LinuxHardwareDescriptor::detect())
            .context("load Linux Xiaomi device profile")?;
    let mut identity = DeviceIdentity::load(&paths.identity)
        .context("load partial Xiaomi device certificate identity")?;
    let fetched_level2 =
        ensure_level2_certificate(&mut identity, &mut token, &database, &paths.identity).await?;
    if fetched_level2 {
        println!("小米二级证书已重新获取并安全保存。");
    }
    if identity.did != profile.device_id_hash_base64() {
        bail!("local Xiaomi certificate DID does not match the raw device-id hash");
    }
    if !identity
        .certificate_subject()?
        .matches_account(&token.user_id)
    {
        bail!("local Xiaomi certificate subject is not derived from the signed-in account");
    }

    println!("本机状态：账号凭证、原始设备标识和小米二级证书已就绪。");
    println!(
        "正在被动发现小米设备（{} 秒）…",
        options.scan_timeout.as_secs()
    );
    let devices = discovery::scan_once(options.scan_timeout).context("scan Xiaomi Lyra peers")?;
    let endpoints = unique_kcp_endpoints(&devices);
    println!(
        "发现 {} 台设备，得到 {} 个 KCP 候选端点。",
        devices.len(),
        endpoints.len()
    );
    if endpoints.is_empty() {
        bail!("未发现带 wifi_lan1 KCP 地址的小米设备");
    }

    let mut failures = Vec::new();
    for (index, endpoint) in endpoints.into_iter().enumerate() {
        let attempt = index + 1;
        println!("正在执行手机证书首包验证 {attempt}…");
        match probe_endpoint(
            u32::try_from(attempt).unwrap_or(u32::MAX),
            endpoint,
            &config,
            &profile,
            &identity,
            &token.user_id,
            options.response_timeout,
        ) {
            Ok(success) => {
                print_success(&success);
                return Ok(());
            }
            Err(error) => {
                println!("验证尝试 {attempt} 未完成：{error}");
                failures.push(error);
            }
        }
    }

    bail!(
        "所有 {} 个 KCP 候选端点均未完成手机证书首包验证",
        failures.len()
    )
}

async fn ensure_level2_certificate(
    identity: &mut DeviceIdentity,
    token: &mut ServiceToken,
    database: &Database,
    identity_path: &std::path::Path,
) -> anyhow::Result<bool> {
    if identity
        .level2_cert_pem
        .as_deref()
        .is_some_and(|certificate| !certificate.trim().is_empty())
    {
        return Ok(false);
    }

    let first_client = IdmCertClient::online(PassportAuth::from_token(token))
        .context("initialize Xiaomi certificate client")?;
    let level2 = match first_client.request_level2_cert().await {
        Ok(certificate) => certificate,
        Err(error) if is_refreshable_auth_error(&error) => {
            let refreshed = refresh_token(token)
                .await
                .map_err(|_| anyhow::anyhow!("Xiaomi account session refresh failed"))?;
            validate_token(&refreshed)?;
            let encoded = serde_json::to_string(&refreshed)
                .context("serialize refreshed Xiaomi credential")?;
            database
                .set_kv("xiaomi_credential", &encoded)
                .context("persist refreshed Xiaomi credential")?;
            *token = refreshed;
            let retry_client = IdmCertClient::online(PassportAuth::from_token(token))
                .context("initialize refreshed Xiaomi certificate client")?;
            retry_client
                .request_level2_cert()
                .await
                .map_err(|_| anyhow::anyhow!("Xiaomi level-2 certificate request was rejected"))?
        }
        Err(_) => bail!("Xiaomi level-2 certificate request failed"),
    };

    identity.level2_cert_pem = Some(level2);
    identity
        .save(identity_path)
        .context("persist partial Xiaomi certificate identity")?;
    Ok(true)
}

fn probe_endpoint(
    attempt_number: u32,
    endpoint: SocketAddr,
    config: &AppConfig,
    profile: &LinuxDeviceProfile,
    identity: &DeviceIdentity,
    account_uid: &str,
    timeout: Duration,
) -> Result<AttemptSuccess, AttemptFailure> {
    let local_phys_conn_id = random_nonzero_u32();
    let local_logical_id = random_nonzero_u8();
    let logical_conn_id = random_nonzero_u32();
    let local_key_index = random_nonzero_u32();

    let mut account_pair =
        AccountPairPeerProbe::new(identity).map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let client_notify = account_pair
        .start()
        .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let embedded_auth =
        encode_logi_conn_inner_frame(&auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: local_key_index,
            data: client_notify,
        }))
        .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let uid_feature = UidFeatureInfo::for_account_uid(account_uid)
        .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let sync_info = encode_logi_conn_inner_frame(&sync_info_inner_frame(LogiConnSyncInfoFrame {
        timeout: LOGICAL_SYNC_TIMEOUT_MS,
        trust_level: SAME_ACCOUNT_TRUST_LEVEL,
        device_key: 0,
        service_name: MESSAGE_CENTER_SYNC_SERVICE.to_owned(),
        uid_feature: Some(uid_feature),
        encrypted_cred: Vec::new(),
        field7_unknown: 0,
        field8_unknown: embedded_auth,
    }))
    .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let private_data =
        build_miconnect_logical_frame(local_logical_id, 0, logical_conn_id, false, &sync_info)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let physical_request = make_physical_request(config, profile.did(), &private_data)
        .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let physical_request =
        build_miconnect_physical_sync_request(local_phys_conn_id, physical_request)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;
    let physical_request =
        encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &physical_request)
            .map_err(|_| AttemptFailure::EncodeBootstrap)?;

    let mut session =
        XiaomiKcpSession::connect(endpoint).map_err(|_| AttemptFailure::OpenTransport)?;
    session
        .send_message(&physical_request)
        .map_err(|_| AttemptFailure::SendBootstrap)?;

    let deadline = Instant::now() + timeout;
    let mut physical_accepted = false;
    let mut peer_physical_device_id: Option<String> = None;
    let mut peer_physical_device_type = 0;
    let mut logical_server_notify_seen = false;
    let mut verified_peer: Option<VerifiedXiaomiPeer> = None;
    let mut capture_sequence = 0u32;

    while Instant::now() < deadline {
        let messages = session
            .poll_messages()
            .map_err(|_| AttemptFailure::ReceiveTransport)?;
        for message in messages {
            capture_sequence = capture_sequence.saturating_add(1);
            capture_message(attempt_number, capture_sequence, &message);
            let packet =
                decode_trans_packet(&message).map_err(|_| AttemptFailure::DecodeEnvelope)?;
            match packet.data_type {
                TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                    let frame = decode_miconnect_frame(packet.payload)
                        .map_err(|_| AttemptFailure::DecodePhysical)?;
                    let physical = frame
                        .frame_v0
                        .and_then(|v0| v0.phys_conn_frame)
                        .ok_or(AttemptFailure::DecodePhysical)?;
                    let frame_type = PhysConnFrameType::try_from(physical.frame_type)
                        .map_err(|_| AttemptFailure::UnexpectedPhysicalFrame)?;
                    match (frame_type, physical.frame) {
                        (
                            PhysConnFrameType::SyncDeviceInfoResponse,
                            Some(phys_conn_frame::Frame::SyncDeviceInfoResponse(response)),
                        ) => {
                            if response.result_code != 0 {
                                return Err(AttemptFailure::PhysicalRejected(response.result_code));
                            }
                            let device_info = response
                                .device_info
                                .ok_or(AttemptFailure::MissingPhysicalDeviceInfo)?;
                            peer_physical_device_id = Some(device_info.device_id);
                            peer_physical_device_type = device_info.device_type;
                            physical_accepted = true;
                            if !response.conn_private_data.is_empty() {
                                if let Some(peer) = process_logical_outer(
                                    &response.conn_private_data,
                                    local_logical_id,
                                    logical_conn_id,
                                    account_uid,
                                    &mut account_pair,
                                    &mut logical_server_notify_seen,
                                )? {
                                    verified_peer = Some(peer);
                                }
                            }
                        }
                        (
                            PhysConnFrameType::KeepAliveRequest,
                            Some(phys_conn_frame::Frame::KeepAliveRequest(request)),
                        ) => {
                            let now_ms = linux_monotonic_ms()
                                .ok_or(AttemptFailure::KeepAliveResponseFailed)?;
                            let response =
                                build_miconnect_physical_keep_alive_response(&request, now_ms)
                                    .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            let response =
                                encode_trans_packet(TRANS_DATA_TYPE_PHYSICAL_PROTOCOL, &response)
                                    .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                            session
                                .send_message(&response)
                                .map_err(|_| AttemptFailure::KeepAliveResponseFailed)?;
                        }
                        (
                            PhysConnFrameType::KeepAliveResponse,
                            Some(phys_conn_frame::Frame::KeepAliveResponse(_)),
                        ) => {}
                        _ => return Err(AttemptFailure::UnexpectedPhysicalFrame),
                    }
                }
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                    if let Some(peer) = process_logical_outer(
                        packet.payload,
                        local_logical_id,
                        logical_conn_id,
                        account_uid,
                        &mut account_pair,
                        &mut logical_server_notify_seen,
                    )? {
                        verified_peer = Some(peer);
                    }
                }
                _ => {
                    // Application payload is impossible before DeviceAuth is
                    // complete. Ignore unrelated transport classes so one noisy
                    // peer cannot hide a valid response in the same poll.
                }
            }
        }

        if physical_accepted {
            if let (Some(peer), Some(raw_device_id)) =
                (verified_peer.take(), peer_physical_device_id.as_deref())
            {
                let hashed_physical_id =
                    URL_SAFE_NO_PAD.encode(Sha256::digest(raw_device_id.as_bytes()));
                return Ok(AttemptSuccess {
                    same_account: peer.subject.matches_account(account_uid),
                    certificate_did_matches_physical_hash: peer.subject.did == hashed_physical_id,
                    certificate_did_equals_physical_id: peer.subject.did == raw_device_id,
                    physical_device_type: peer_physical_device_type,
                    peer,
                });
            }
        }
        thread::sleep(Duration::from_millis(5));
    }

    Err(AttemptFailure::Timeout {
        physical_accepted,
        logical_server_notify_seen,
        peer_acknowledged: session.pending_send_segments() == 0,
    })
}

fn process_logical_outer(
    bytes: &[u8],
    local_logical_id: u8,
    logical_conn_id: u32,
    account_uid: &str,
    account_pair: &mut AccountPairPeerProbe,
    logical_server_notify_seen: &mut bool,
) -> Result<Option<VerifiedXiaomiPeer>, AttemptFailure> {
    let outer = decode_miconnect_frame(bytes).map_err(|_| AttemptFailure::DecodeLogical)?;
    let logical_frames = outer
        .frame_v0
        .ok_or(AttemptFailure::DecodeLogical)?
        .logi_conn_frames;
    for logical in logical_frames {
        if let Some(peer) = process_logical_frame(
            logical,
            local_logical_id,
            logical_conn_id,
            account_uid,
            account_pair,
            logical_server_notify_seen,
        )? {
            return Ok(Some(peer));
        }
    }
    Ok(None)
}

fn process_logical_frame(
    logical: LogiConnFrame,
    local_logical_id: u8,
    logical_conn_id: u32,
    account_uid: &str,
    account_pair: &mut AccountPairPeerProbe,
    logical_server_notify_seen: &mut bool,
) -> Result<Option<VerifiedXiaomiPeer>, AttemptFailure> {
    let peer_local_id =
        u8::try_from(logical.local_id).map_err(|_| AttemptFailure::LogicalRouteMismatch)?;
    if peer_local_id == 0
        || logical.logi_conn_id != logical_conn_id
        || (logical.remote_id != 0 && logical.remote_id != u32::from(local_logical_id))
        || logical.encrypt
    {
        return Err(AttemptFailure::LogicalRouteMismatch);
    }
    let inner =
        decode_logi_conn_inner_frame(&logical.data).map_err(|_| AttemptFailure::DecodeLogical)?;
    let inner_type = LogiConnInnerType::try_from(inner.frame_type)
        .map_err(|_| AttemptFailure::UnexpectedLogicalFrame)?;
    match (inner_type, inner.frame) {
        (
            LogiConnInnerType::AuthHandshake,
            Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)),
        ) => {
            *logical_server_notify_seen = true;
            let peer = account_pair
                .handle_server_notify(&auth.data)
                .map_err(|_| AttemptFailure::PeerCertificateRejected)?
                .clone();
            Ok(Some(peer))
        }
        (LogiConnInnerType::SyncInfo, Some(logi_conn_inner_frame::Frame::SyncInfo(sync_info))) => {
            if !sync_info
                .uid_feature
                .as_ref()
                .is_some_and(|feature| feature.matches_account_uid(account_uid))
            {
                return Err(AttemptFailure::PeerSyncAccountMismatch);
            }
            if let Some(embedded) = decode_sync_info_embedded_frame(&sync_info)
                .map_err(|_| AttemptFailure::DecodeLogical)?
            {
                let auth = match embedded.frame {
                    Some(logi_conn_inner_frame::Frame::AuthHandshake(auth)) => auth,
                    _ => return Err(AttemptFailure::UnexpectedLogicalFrame),
                };
                *logical_server_notify_seen = true;
                let peer = account_pair
                    .handle_server_notify(&auth.data)
                    .map_err(|_| AttemptFailure::PeerCertificateRejected)?
                    .clone();
                return Ok(Some(peer));
            }
            // Current HyperOS phones answer the initiator's embedded first
            // flight with a UID-feature-only reciprocal SyncInfo before
            // emitting DeviceAuth ServerNotify. Keep waiting on this route.
            Ok(None)
        }
        _ => Err(AttemptFailure::UnexpectedLogicalFrame),
    }
}

fn make_physical_request(
    config: &AppConfig,
    raw_device_id: &str,
    private_data: &[u8],
) -> anyhow::Result<PhysConnSyncDeviceInfoRequestFrame> {
    Ok(PhysConnSyncDeviceInfoRequestFrame {
        timestamp_ms: unix_timestamp_ms()?,
        device_info: Some(DeviceInfo {
            field1_unknown: 0,
            device_id: raw_device_id.to_owned(),
            has_temp_device_id: false,
            temp_device_id: String::new(),
            device_type: 4,
            device_name: config.device_name.clone(),
            field7_unknown: 0,
            field8_unknown: String::new(),
            group_id: 0,
            wifi_capabilities: Some(WifiCapabilites { value: 0 }),
            field11_unknown: None,
            field12_unknown: None,
            field13_unknown: 0,
            field14_unknown: 0,
            field15_unknown: String::new(),
            field16_unknown: String::new(),
        }),
        local_medium_type: WIFI_LAN1_MEDIUM_TYPE,
        conn_private_data: private_data.to_vec(),
        request_medium_group: WIFI_LAN_MEDIUM_GROUP,
        network_infos: vec![NetworkInfo {
            medium_type: WIFI_LAN1_MEDIUM_TYPE,
            state: 0,
            connected: true,
            is_owner: Some(OptionalBool { value: false }),
        }],
        ext_options: Some(PhysConnExtOptions {
            exclusive_conn: Some(OptionalBool { value: false }),
        }),
    })
}

fn capture_message(attempt: u32, sequence: u32, bytes: &[u8]) {
    let Some(directory) = std::env::var_os("XIAOMI_PEER_PROBE_CAPTURE_DIR").map(PathBuf::from)
    else {
        return;
    };
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    let file = directory.join(format!("a{attempt:03}_{sequence:04}.bin"));
    if std::fs::write(&file, bytes).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn print_success(success: &AttemptSuccess) {
    let subject = &success.peer.subject;
    println!("手机证书首包验证成功：证书链、AES-GCM 凭据和临时密钥签名均有效。");
    println!(
        "证书主题结构：Lyra=是，UID 长度={}，DID 长度={}，设备类型={}，能力字段={}。",
        subject.uid.len(),
        subject.did.len(),
        subject.device_type,
        if subject.ability.is_some() {
            "存在"
        } else {
            "不存在"
        },
    );
    println!(
        "证书编码约束：UID 为 Base64URL-no-pad={}，DID 为 Base64URL-no-pad={}。",
        yes_no(is_base64url_no_pad(&subject.uid)),
        yes_no(is_base64url_no_pad(&subject.did)),
    );
    println!(
        "身份关系：同账号={}，证书 DID=SHA256(手机物理 DeviceId)={}，证书 DID=物理 DeviceId={}。",
        yes_no(success.same_account),
        yes_no(success.certificate_did_matches_physical_hash),
        yes_no(success.certificate_did_equals_physical_id),
    );
    println!(
        "物理设备类型={}；探针已按设计在 ClientFinished 前停止，未冒充完成双向认证。",
        success.physical_device_type,
    );
}

fn validate_token(token: &ServiceToken) -> anyhow::Result<()> {
    if token.sid != XIAOMI_ACCOUNT_SID
        || token.user_id.is_empty()
        || token.user_id.len() > 512
        || token.service_token.is_empty()
        || token.ssecurity.is_empty()
    {
        bail!("stored Xiaomi account credential is incomplete or belongs to another service");
    }
    Ok(())
}

fn unique_kcp_endpoints(devices: &[discovery::DiscoveredXiaomiDevice]) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    for endpoint in devices
        .iter()
        .flat_map(discovery::DiscoveredXiaomiDevice::kcp_socket_addresses)
    {
        let unusable_link_local_v6 = match endpoint {
            SocketAddr::V6(address) => {
                address.ip().is_unicast_link_local() && address.scope_id() == 0
            }
            SocketAddr::V4(_) => false,
        };
        if !unusable_link_local_v6 && seen.insert(endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints.sort_by_key(|endpoint| endpoint.is_ipv6());
    endpoints
}

fn parse_options() -> anyhow::Result<Options> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scan-seconds" => {
                let value = args
                    .next()
                    .context("--scan-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --scan-seconds")?;
                options.scan_timeout = Duration::from_secs(value.clamp(1, 60));
            }
            "--response-seconds" => {
                let value = args
                    .next()
                    .context("--response-seconds requires an integer")?
                    .parse::<u64>()
                    .context("parse --response-seconds")?;
                options.response_timeout = Duration::from_secs(value.clamp(1, 120));
            }
            "--help" | "-h" => {
                println!(
                    "用法: cargo run --bin xiaomi_peer_cert_probe -- [--scan-seconds N] [--response-seconds N]"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    Ok(options)
}

fn default_data_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/share/clipboard-sync"))
}

fn unix_timestamp_ms() -> anyhow::Result<u64> {
    let value = chrono::Utc::now().timestamp_millis();
    if value <= 0 {
        bail!("system clock is invalid for Xiaomi protocol timestamp");
    }
    Ok(value as u64)
}

fn linux_monotonic_ms() -> Option<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0) as u64)
}

fn random_nonzero_u32() -> u32 {
    loop {
        let value = OsRng.next_u32();
        if value != 0 {
            return value;
        }
    }
}

fn random_nonzero_u8() -> u8 {
    loop {
        let value = (OsRng.next_u32() & 0xff) as u8;
        if value != 0 {
            return value;
        }
    }
}

fn is_base64url_no_pad(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('=')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && URL_SAFE_NO_PAD
            .decode(value)
            .is_ok_and(|decoded| URL_SAFE_NO_PAD.encode(decoded) == value)
}

const fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}
