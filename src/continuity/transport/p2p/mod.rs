//! Wi-Fi Direct 升级协商、会话和业务通道交接。

mod channel_handoff;
mod session;

use channel_handoff::P2pChannelHandoff;
pub(crate) use channel_handoff::P2pHandoffKey;
use interconnect_core::driver_api::StopToken;
pub use interconnect_core::sdk::protocol::p2p::*;
pub(crate) use session::spawn_p2p_client_upgrade_worker;
use std::sync::Arc;

/// 每次会话代次持有独立交接队列与停止令牌；协商策略通过 Runtime 注入。
pub(crate) struct P2pTransport {
    pub(crate) policy: Arc<P2pPolicy>,
    pub(crate) handoff: P2pChannelHandoff,
    pub(crate) stop: StopToken,
}

impl P2pTransport {
    pub(crate) fn new(policy: Arc<P2pPolicy>, stop: StopToken) -> Self {
        Self {
            policy,
            handoff: P2pChannelHandoff::new(stop.clone()),
            stop,
        }
    }

    /// 禁止旧任务交付回退通道并释放尚未交接的监听器。
    pub(crate) fn request_stop(&self) {
        self.stop.request_stop();
        self.handoff.clear();
    }
}

impl Default for P2pTransport {
    fn default() -> Self {
        Self::new(Arc::new(P2pPolicy::default()), StopToken::default())
    }
}
