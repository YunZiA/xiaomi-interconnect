//! 面向应用的业务状态，协议租约、消息回执与服务内部状态机不跨越边界。

/// 显式穷举对应状态，业务新增分支时必须审查其对外语义。
macro_rules! phases {
    ($name:ident, $source:path, $($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        pub enum $name { $($variant),+ }
        impl From<$source> for $name {
            fn from(value: $source) -> Self {
                use $source as Source;
                match value { $(Source::$variant => Self::$variant),+ }
            }
        }
    };
}

phases!(
    MirrorState,
    crate::services::mirror::session::CastSessionState,
    Idle,
    Negotiating,
    Streaming,
    Paused,
    Terminated
);
phases!(
    RingPhase,
    crate::services::ringfind::remote_state::RemoteRingPhase,
    Connecting,
    Queued,
    Sending,
    AwaitingConfirmation,
    Ringing,
    Stopped,
    Failed,
    Unknown
);
phases!(
    TransferPhase,
    crate::services::file_transfer::engine::TransferPhase,
    Connecting,
    Preparing,
    AwaitingAcceptance,
    Transferring,
    AwaitingConfirmation,
    Completed,
    Failed,
    Cancelled,
    OutcomeUnknown
);
phases!(
    ClientPhase,
    crate::services::notify_trans::ClientPhase,
    Disconnected,
    ExchangingKey,
    Subscribing,
    Ready,
    PermissionDenied,
    SwitchOff,
    Failed,
    TimedOut
);

/// 一次屏幕操作的本地唯一身份，重连或换端口会分配新值。手机给出的会话号可以为零或复用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub(crate) uuid::Uuid);

impl serde::Serialize for SessionId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
        uuid::Uuid::parse_str(&raw)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MirrorSession {
    pub id: SessionId,
    pub device_id: String,
    /// 同一设备内的显示编号，0 表示主屏。
    pub screen_id: u32,
    pub state: MirrorState,
    /// 主屏为电脑发声状态，应用窗口为本地播放开关。
    pub audio_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RingOperation {
    pub target: String,
    pub operation_id: u64,
    pub start: bool,
    pub phase: RingPhase,
}

impl RingOperation {
    pub fn wants_ringing(&self) -> bool {
        self.start
            && matches!(
                self.phase,
                RingPhase::Connecting
                    | RingPhase::Queued
                    | RingPhase::Sending
                    | RingPhase::AwaitingConfirmation
                    | RingPhase::Ringing
            )
    }
}

/// 将通知流转客户端状态文案映射回静态字符串，未知文案回退为空串。
fn static_client_description(raw: &str) -> &'static str {
    match raw {
        "等待手机连接" => "等待手机连接",
        "正在与手机协商通知密钥" => "正在与手机协商通知密钥",
        "正在订阅手机应用通知" => "正在订阅手机应用通知",
        "手机通知流转已就绪" => "手机通知流转已就绪",
        "等待手机授予通知流转权限，授权后将继续协商" => {
            "等待手机授予通知流转权限，授权后将继续协商"
        }
        "手机通知流转开关已关闭，请在手机上开启" => {
            "手机通知流转开关已关闭，请在手机上开启"
        }
        "手机拒绝了通知流转请求" => "手机拒绝了通知流转请求",
        "手机未回应通知流转请求，请检查手机权限后重新连接" => {
            "手机未回应通知流转请求，请检查手机权限后重新连接"
        }
        _ => "",
    }
}

/// 跨进程反序列化载体：规避 `serde_derive` 对 `&'static str` 字段自动施加 `'de: 'static` 约束。
#[derive(serde::Deserialize)]
struct ClientStatusWire {
    peer_id: String,
    phase: ClientPhase,
    description: String,
}

impl From<ClientStatusWire> for ClientStatus {
    fn from(wire: ClientStatusWire) -> Self {
        Self {
            peer_id: wire.peer_id,
            phase: wire.phase,
            description: static_client_description(&wire.description),
        }
    }
}

impl ClientPhase {
    /// 按当前界面语言返回通知流转客户端阶段说明。
    pub fn localized_description(self) -> &'static str {
        match self {
            Self::Disconnected => crate::i18n::tr("等待手机连接", "Waiting for phone connection"),
            Self::ExchangingKey => crate::i18n::tr(
                "正在与手机协商通知密钥",
                "Negotiating notification key with phone",
            ),
            Self::Subscribing => {
                crate::i18n::tr("正在订阅手机应用通知", "Subscribing to phone notifications")
            }
            Self::Ready => crate::i18n::tr("手机通知流转已就绪", "Notification relay is ready"),
            Self::PermissionDenied => crate::i18n::tr(
                "等待手机授予通知流转权限，授权后将继续协商",
                "Waiting for notification permission on your phone",
            ),
            Self::SwitchOff => crate::i18n::tr(
                "手机通知流转开关已关闭，请在手机上开启",
                "Notification relay is turned off on your phone",
            ),
            Self::Failed => {
                crate::i18n::tr("手机拒绝了通知流转请求", "Phone declined notification relay")
            }
            Self::TimedOut => crate::i18n::tr(
                "手机未回应通知流转请求，请检查手机权限后重新连接",
                "Phone did not respond. Check permissions and reconnect.",
            ),
        }
    }
}

/// 页面只需设备、握手阶段和可展示的状态说明。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ClientStatus {
    pub peer_id: String,
    pub phase: ClientPhase,
    pub description: &'static str,
}

impl ClientStatus {
    /// 动态按当前语言返回阶段描述，避免跨进程缓存旧语言。
    pub fn localized_description(&self) -> &'static str {
        self.phase.localized_description()
    }
}

impl<'de> serde::Deserialize<'de> for ClientStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ClientStatusWire::deserialize(deserializer).map(Self::from)
    }
}
