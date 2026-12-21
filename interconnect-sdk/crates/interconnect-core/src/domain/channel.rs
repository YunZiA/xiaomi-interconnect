//! 逻辑通道的物理介质、身份信任及准入策略。

/// 进程内唯一的逻辑租约身份；不携带路由引用、关闭能力或线路标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChannelLeaseKey(pub(crate) u64);

/// 已建立逻辑通道承载的物理传输介质。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediumKind { Wlan, Ble, WifiP2p }

/// 逻辑通道的建立方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelDirection { Inbound, Outbound }

/// 已认证会话提供的实际信任级别，不从发现广播或网络端点推断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthenticatedTrust { D2d, SameAccount }

/// 服务要求的最低信任级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustPolicy { Authenticated, SameAccount }

/// 服务允许的传输介质。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediumPolicy { Any, WlanOnly, BleOnly, WifiP2pOnly }

impl MediumPolicy {
    pub fn admits(self, medium: MediumKind) -> bool {
        matches!((self, medium),
            (Self::Any, _) |
            (Self::WlanOnly, MediumKind::Wlan) |
            (Self::BleOnly, MediumKind::Ble) |
            (Self::WifiP2pOnly, MediumKind::WifiP2p))
    }
}

/// 通道租约的实际阶段，不把邮箱存在或控制面应答视为数据工作者已建立。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    Opening,
    Negotiating,
    Confirmed,
    Open,
    Closed,
    Failed,
    Superseded,
}

impl ChannelState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Failed | Self::Superseded)
    }
}

/// 逻辑通道或数据流的关闭原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// 对端主动关闭或物理连接断开。
    PeerClosed,
    /// 本地服务被禁用。
    ServiceDisabled,
    /// 底层传输或加解密发生错误。
    TransportError,
    /// 所属引擎运行代次停止。
    GenerationStopped,
    /// 同一服务路由被新建立的通道替换。
    Replaced,
    /// 本地处理器或调用方主动关闭。
    LocalClosed,
}

/// 同一租约的权威快照；关闭后仍保留历史及协商失败信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelSnapshot {
    pub revision: u64,
    pub state: ChannelState,
    pub close_reason: Option<CloseReason>,
    pub wire_status: Option<u32>,
    pub detail: Option<String>,
    pub was_established: bool,
    pub was_handed_off: bool,
}

impl Default for ChannelSnapshot {
    fn default() -> Self {
        Self { revision: 0, state: ChannelState::Opening, close_reason: None,
            wire_status: None, detail: None, was_established: false, was_handed_off: false }
    }
}
