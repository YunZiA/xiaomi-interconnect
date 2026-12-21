//! 单条请求的本地交付事实，不代表对端已执行请求。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeliveryId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    Queued,
    Claimed,
    /// 完整请求已由传输接口接受，业务执行结果仍需独立确认。
    Submitted,
    /// 确认未发送且旧工作者不再有发送权。
    NotSent,
    /// 已尝试提交，但无法证明请求是否进入传输层。
    OutcomeUnknown,
}

impl DeliveryState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Submitted | Self::NotSent | Self::OutcomeUnknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryFailure {
    Cancelled,
    ChannelClosed {
        reason: Option<super::channel::CloseReason>,
        wire_status: Option<u32>,
        detail: Option<String>,
    },
    WorkerAbandoned,
    Transport(String),
    /// 兼容消费者已取走载荷，但没有提供传输结果。
    UntrackedConsumer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverySnapshot {
    pub id: DeliveryId,
    pub state: DeliveryState,
    pub failure: Option<DeliveryFailure>,
}
