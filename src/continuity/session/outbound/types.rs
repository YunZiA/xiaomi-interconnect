use super::*;
/// 从调用方私有文件加载的隐私剪贴板素材；探针绝不打印明文内容，仅通过 SHA-256 比对收到的文本。
pub(super) struct ClipboardProbeRequest {
    pub(super) send_text: Option<String>,
    pub(super) expected_sha256: Option<[u8; 32]>,
    pub(super) ready_file: Option<PathBuf>,
    pub(super) settle_time: Duration,
}

impl ClipboardProbeRequest {
    pub(super) fn enabled(&self) -> bool {
        self.send_text.is_some() || self.expected_sha256.is_some()
    }
}

pub(super) use interconnect_core::sdk::protocol::session::client_auth::HandshakeFailureKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttemptFailure {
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
    UnexpectedLogicalFrame(i32),
    PeerSyncAccountMismatch,
    PeerKeyIndexChanged,
    HandshakeAlert(Option<u64>),
    HandshakeValidationFailed(SameAccountClientPhase, HandshakeFailureKind),
    SendAuthPayload,
    EncodeLogicalOpen,
    SendLogicalOpen,
    LogicalOpenRejected(u32),
    LogicalConnectionClosed(u32),
    SendApplicationPayload,
    DecodeApplicationPayload,
    ApplicationRouteMismatch,
    DeviceInfoRejected(i32),
    AdvKeyRejected(i32),
    KeepAliveResponseFailed,
    Timeout {
        physical_accepted: bool,
        auth_frames: u32,
        client_auth_payloads: u32,
        phase: SameAccountClientPhase,
        peer_acknowledged: bool,
        logical_request_sent: bool,
        logical_connected: bool,
        device_info_request_sent: bool,
        device_info_reply_received: bool,
        remote_device_info_received: bool,
        adv_request_sent: bool,
        remote_adv_key_received: bool,
        local_adv_key_sent: bool,
        clipboard_sent: bool,
        clipboard_messages_received: u32,
        clipboard_expected_match: bool,
    },
}

impl fmt::Display for AttemptFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenTransport => formatter.write_str("无法建立 UDP/KCP 传输"),
            Self::EncodeBootstrap => formatter.write_str("无法编码物理/逻辑认证引导帧"),
            Self::SendBootstrap => formatter.write_str("无法发送物理/逻辑认证引导帧"),
            Self::ReceiveTransport => formatter.write_str("接收 UDP/KCP 数据失败"),
            Self::DecodeEnvelope => formatter.write_str("收到无效的小米 TransPack 帧"),
            Self::DecodePhysical => formatter.write_str("收到无效的小米物理协议帧"),
            Self::DecodeLogical => formatter.write_str("收到无效的小米逻辑协议帧"),
            Self::UnexpectedPhysicalFrame => formatter.write_str("物理握手阶段收到非预期帧"),
            Self::PhysicalRejected(code) => {
                write!(formatter, "小米设备拒绝物理同步（结果码 {code}）")
            }
            Self::MissingPhysicalDeviceInfo => {
                formatter.write_str("物理同步响应缺少设备信息")
            }
            Self::LogicalRouteMismatch => formatter.write_str("逻辑连接路由字段不匹配"),
            Self::UnexpectedLogicalFrame(frame_type) => {
                write!(formatter, "认证阶段收到非预期逻辑帧（类型 {frame_type}）")
            }
            Self::PeerSyncAccountMismatch => {
                formatter.write_str("手机返回的 SyncInfo 不属于当前小米账号")
            }
            Self::PeerKeyIndexChanged => {
                formatter.write_str("手机在同一次 DeviceAuth 中更改了密钥索引")
            }
            Self::HandshakeAlert(Some(code)) => {
                write!(formatter, "手机返回 DeviceAuth Alert（结果码 {code}）")
            }
            Self::HandshakeAlert(None) => {
                formatter.write_str("手机返回无法解析结果码的 DeviceAuth Alert")
            }
            Self::HandshakeValidationFailed(phase, kind) => {
                write!(formatter, "DeviceAuth 密码学验证失败（阶段 {phase:?}，分类 {kind:?}）")
            }
            Self::SendAuthPayload => formatter.write_str("无法发送 DeviceAuth 后续帧"),
            Self::EncodeLogicalOpen => {
                formatter.write_str("无法编码 MessageCenter 逻辑连接请求")
            }
            Self::SendLogicalOpen => formatter.write_str("无法发送 MessageCenter 逻辑连接请求"),
            Self::LogicalOpenRejected(code) => {
                write!(formatter, "手机拒绝 MessageCenter 逻辑连接（结果码 {code}）")
            }
            Self::LogicalConnectionClosed(code) => {
                write!(formatter, "手机关闭 MessageCenter 逻辑连接（结果码 {code}）")
            }
            Self::SendApplicationPayload => {
                formatter.write_str("无法发送已认证的小米逻辑载荷")
            }
            Self::DecodeApplicationPayload => {
                formatter.write_str("无法验证/解析已认证的小米逻辑载荷")
            }
            Self::ApplicationRouteMismatch => {
                formatter.write_str("已认证的小米逻辑载荷目标路由不匹配")
            }
            Self::DeviceInfoRejected(result) => {
                write!(formatter, "手机拒绝 TrustedDeviceInfo 同步（结果码 {result}）")
            }
            Self::AdvKeyRejected(result) => {
                write!(formatter, "手机拒绝 AdvKey 同步（结果码 {result}）")
            }
            Self::KeepAliveResponseFailed => formatter.write_str("应答小米物理保活失败"),
            Self::Timeout {
                physical_accepted,
                auth_frames,
                client_auth_payloads,
                phase,
                peer_acknowledged,
                logical_request_sent,
                logical_connected,
                device_info_request_sent,
                device_info_reply_received,
                remote_device_info_received,
                adv_request_sent,
                remote_adv_key_received,
                local_adv_key_sent,
                clipboard_sent,
                clipboard_messages_received,
                clipboard_expected_match,
            } => write!(
                formatter,
                "等待认证/MessageCenter/剪贴板完成超时（物理同步：{}，手机认证帧：{auth_frames}，Linux 认证帧：{client_auth_payloads}，阶段：{phase:?}，KCP 确认：{}，逻辑请求：{}，逻辑连接：{}，已发送设备信息：{}，已收到设备信息应答：{}，已收到手机设备信息：{}，已请求 AdvKey：{}，已收到远端 AdvKey：{}，已回复本地 AdvKey：{}，已发送剪贴板：{}，收到剪贴板消息：{clipboard_messages_received}，匹配期望哈希：{}）",
                yes_no(*physical_accepted),
                yes_no(*peer_acknowledged),
                yes_no(*logical_request_sent),
                yes_no(*logical_connected),
                yes_no(*device_info_request_sent),
                yes_no(*device_info_reply_received),
                yes_no(*remote_device_info_received),
                yes_no(*adv_request_sent),
                yes_no(*remote_adv_key_received),
                yes_no(*local_adv_key_sent),
                yes_no(*clipboard_sent),
                yes_no(*clipboard_expected_match),
            ),
        }
    }
}

impl AttemptFailure {
    /// 供诊断视图消费的稳定、脱敏失败分类码；不得包含结果码、对端标识、地址或协议原文。
    pub(super) fn diagnostic_code(&self) -> &'static str {
        match self {
            Self::OpenTransport => "kcp_open_failed",
            Self::EncodeBootstrap | Self::SendBootstrap => "physical_sync_send_failed",
            Self::ReceiveTransport => "kcp_receive_failed",
            Self::DecodeEnvelope | Self::DecodePhysical | Self::UnexpectedPhysicalFrame => {
                "physical_sync_protocol_failed"
            }
            Self::PhysicalRejected(_) => "physical_sync_rejected",
            Self::MissingPhysicalDeviceInfo => "physical_sync_missing_device_info",
            Self::DecodeLogical
            | Self::LogicalRouteMismatch
            | Self::UnexpectedLogicalFrame(_)
            | Self::EncodeLogicalOpen
            | Self::SendLogicalOpen
            | Self::LogicalOpenRejected(_)
            | Self::LogicalConnectionClosed(_) => "message_center_open_failed",
            Self::PeerSyncAccountMismatch
            | Self::PeerKeyIndexChanged
            | Self::HandshakeAlert(_)
            | Self::HandshakeValidationFailed(_, _)
            | Self::SendAuthPayload => "account_pair_failed",
            Self::SendApplicationPayload
            | Self::DecodeApplicationPayload
            | Self::ApplicationRouteMismatch => "networking_sync_failed",
            Self::DeviceInfoRejected(_) => "device_info_rejected",
            Self::AdvKeyRejected(_) => "adv_key_rejected",
            Self::KeepAliveResponseFailed => "physical_keepalive_failed",
            Self::Timeout {
                physical_accepted,
                logical_connected,
                device_info_reply_received,
                remote_adv_key_received,
                ..
            } if !physical_accepted => "physical_sync_timeout",
            Self::Timeout {
                logical_connected, ..
            } if !logical_connected => "message_center_timeout",
            Self::Timeout {
                device_info_reply_received,
                ..
            } if !device_info_reply_received => "device_info_timeout",
            Self::Timeout {
                remote_adv_key_received,
                ..
            } if !remote_adv_key_received => "adv_key_timeout",
            Self::Timeout { .. } => "realtime_route_timeout",
        }
    }
}

impl std::error::Error for AttemptFailure {}
pub(super) use super::client_state::LogicalClientState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MessageCenterRoutePhase {
    New,
    RequestSent,
    Connected,
}

pub(super) struct MessageCenterRoute {
    pub(super) local_id: u8,
    pub(super) peer_id: Option<u8>,
    pub(super) logi_conn_id: u32,
    pub(super) phase: MessageCenterRoutePhase,
    pub(super) response_private_data_len: usize,
}

/// 手机在已认证的出站物理连接上主动打开的 MessageCenter 或其他业务子路由。
pub(super) struct PeerInitiatedMessageCenterRoute {
    pub(super) state: crate::continuity::session::peer_subroute::PeerSubroute,
}
impl std::ops::Deref for PeerInitiatedMessageCenterRoute {
    type Target = crate::continuity::session::peer_subroute::PeerSubroute;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl std::ops::DerefMut for PeerInitiatedMessageCenterRoute {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub(super) use crate::continuity::netbus::routes::ClientRoutePhase as ClientClipboardRoutePhase;

pub(super) use crate::continuity::session::shared_routes::ClipboardFetchTarget;

/// 电脑收到 MessageCenter 中文件或文本公告后打开的客户端业务子路由。
pub(super) struct ClientInitiatedClipboardRoute {
    pub(super) state: crate::continuity::session::clipboard_subroute::ClipboardSubroute,
    pub(super) identity: DeviceIdentity,
}

impl std::ops::Deref for ClientInitiatedClipboardRoute {
    type Target = crate::continuity::session::clipboard_subroute::ClipboardSubroute;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for ClientInitiatedClipboardRoute {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub(super) use crate::continuity::netbus::service::SupportedLogicalService;

pub(super) use crate::continuity::netbus::routes::PeerRoutePhase as PeerInitiatedRoutePhase;

pub(super) struct RealtimeSessionContext<'a> {
    pub(super) discovery_device_id: &'a str,
    pub(super) discovery_name: &'a str,
    pub(super) commands: &'a XiaomiServiceCommandBus,
    pub(super) connection_tracker: &'a Arc<XiaomiServiceConnectionTracker>,
    pub(super) bindings: &'a SessionBindings,
    pub(super) local_device_info: &'a Arc<Mutex<PublishedDeviceInfo>>,
}

/// 仅在真机联调验证时按需开启的私有协议抓包器；剪贴板明文绝不进日志，启用时以 `0600` 权限写入 `XIAOMI_INBOUND_CAPTURE_DIR`。
#[derive(Clone, Copy)]
pub(super) struct RealtimeCaptureSession {
    pub(super) index: u64,
}

impl RealtimeCaptureSession {
    pub(super) fn start(discovery_name: &str) -> Option<Self> {
        let directory = realtime_capture_directory()?;
        let index = REALTIME_CAPTURE_SESSION_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
        let session = Self { index };
        let metadata = serde_json::to_vec(&serde_json::json!({
            "direction": "outbound",
            "device_name": sanitize_realtime_device_name(discovery_name)
                .unwrap_or_else(|| "Xiaomi device".to_owned()),
            "session_index": index,
        }))
        .ok()?;
        session.capture_in(&directory, "session", "json", &metadata);
        Some(session)
    }

    pub(super) fn capture_bytes(&self, kind: &str, bytes: &[u8]) {
        let Some(directory) = realtime_capture_directory() else {
            return;
        };
        self.capture_in(&directory, kind, "bin", bytes);
    }

    pub(super) fn capture_note(&self, state: &str) {
        let Some(directory) = realtime_capture_directory() else {
            return;
        };
        let Ok(metadata) = serde_json::to_vec(&serde_json::json!({
            "direction": "outbound",
            "session_index": self.index,
            "state": state,
        })) else {
            return;
        };
        self.capture_in(&directory, "state", "json", &metadata);
    }

    pub(super) fn capture_in(&self, directory: &Path, kind: &str, extension: &str, bytes: &[u8]) {
        if !kind
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return;
        }
        let sequence = REALTIME_CAPTURE_FILE_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
        let path = directory.join(format!(
            "{sequence:04}_outbound_{kind}_o{}.{}",
            self.index, extension
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let Ok(mut file) = options.open(path) else {
            return;
        };
        let _ = file.write_all(bytes);
        let _ = file.flush();
    }
}

pub(super) fn realtime_capture_directory() -> Option<PathBuf> {
    let directory = std::env::var_os("XIAOMI_INBOUND_CAPTURE_DIR").map(PathBuf::from)?;
    std::fs::create_dir_all(&directory).ok()?;
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    Some(directory)
}

#[derive(Default)]
pub(super) struct PostAuthState {
    pub(super) device_info_request_sent: bool,
    pub(super) device_info_reply_result: Option<i32>,
    pub(super) remote_device_info_received: bool,
    pub(super) local_device_info_replied: bool,
    pub(super) adv_request_sent: bool,
    pub(super) remote_adv_key: Option<[u8; ADV_KEY_LEN]>,
    pub(super) remote_adv_key_received_at: Option<Instant>,
    pub(super) local_adv_key_sent: bool,
    pub(super) networking_payloads_received: u32,
    pub(super) other_networking_payloads_received: u32,
    pub(super) message_center_payloads_received: u32,
    pub(super) clipboard_sent_at: Option<Instant>,
    pub(super) clipboard_messages_received: u32,
    pub(super) clipboard_text_messages_received: u32,
    pub(super) clipboard_expected_match: bool,
    pub(super) ready_signaled: bool,
    pub(super) received_clipboard_texts: VecDeque<String>,
    pub(super) received_clipboard_fetches: VecDeque<ClipboardFetchTarget>,
    pub(super) realtime_capture: Option<RealtimeCaptureSession>,
}

/// 仅在物理与认证后设备信息交换完成才获知的可读元数据；证书 DID 仍是源身份权威依据。
#[derive(Clone, Default)]
pub(super) struct RealtimePeerDisplayInfo {
    pub(super) device_id: Option<String>,
    pub(super) device_name: Option<String>,
    pub(super) name_rank: u8,
    pub(super) device_type: Option<u32>,
}

impl RealtimePeerDisplayInfo {
    pub(super) fn update_from_physical(&mut self, device: &DeviceInfo) {
        if let Some(id) =
            crate::continuity::netbus::peer::ShortDeviceId::from_hex(&device.device_id)
        {
            self.device_id = Some(id.to_string());
        }
        self.update_name(&device.device_name, 3);
        self.update_device_type(device.device_type);
    }

    pub(super) fn update_from_trusted(&mut self, device: &TrustedDeviceInfoFrame) {
        use crate::continuity::netbus::peer::ShortDeviceId;
        if let Some(id) = ShortDeviceId::from_hex(&device.device_id_short)
            .or_else(|| ShortDeviceId::from_hex(&device.device_id))
        {
            self.device_id = Some(id.to_string());
        }
        self.update_name(&device.device_name, 4);
        self.update_name(&device.market_name, 2);
        self.update_name(&device.model_name, 1);
        if device.device_type > 0 {
            self.update_device_type(device.device_type as u32);
        }
    }
    pub(super) fn update_name(&mut self, value: &str, rank: u8) {
        let Some(value) = sanitize_realtime_device_name(value) else {
            return;
        };
        if self.device_name.is_none() || rank > self.name_rank {
            self.device_name = Some(value);
            self.name_rank = rank;
        }
    }

    pub(super) fn update_device_type(&mut self, device_type: u32) {
        if device_type != 0 {
            self.device_type = Some(device_type);
        }
    }

    pub(super) fn source_type(&self, peer: &VerifiedXiaomiPeer) -> &'static str {
        crate::continuity::device_type::source_label(
            self.device_type.unwrap_or(peer.subject.device_type),
        )
    }

    pub(super) fn source_name(&self, peer: &VerifiedXiaomiPeer, discovery_name: &str) -> String {
        if let Some(name) = &self.device_name {
            return name.clone();
        }
        if let Some(name) = sanitize_realtime_device_name(discovery_name) {
            return name;
        }
        match self.source_type(peer) {
            "phone" => "小米手机".to_owned(),
            "pad" => "小米平板".to_owned(),
            "pc" => "小米电脑".to_owned(),
            _ => "小米设备".to_owned(),
        }
    }
}

pub(super) fn sanitize_realtime_device_name(value: &str) -> Option<String> {
    let candidate: String = value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect();
    let candidate = candidate.trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}
