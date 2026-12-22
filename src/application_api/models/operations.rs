//! 面向应用的业务状态，协议租约、消息回执与服务内部状态机不跨越边界。

/// 显式穷举对应状态，业务新增分支时必须审查其对外语义。
macro_rules! phases {
    ($name:ident, $source:path, $($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSession {
    pub id: SessionId,
    pub device_id: String,
    /// 同一设备内的显示编号，0 表示主屏。
    pub screen_id: u32,
    pub state: MirrorState,
    /// 主屏为电脑发声状态，应用窗口为本地播放开关。
    pub audio_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

/// 页面只需设备、握手阶段和可展示的状态说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStatus {
    pub peer_id: String,
    pub phase: ClientPhase,
    pub description: &'static str,
}
