//! `shared_channel` 的 `InterconnectService` 实现，对应
//! `com.miui.circulate.channel.SharedChannelImpl` / `SharedChannelService`。
//!
//! 每台对端设备共用一条高信任等级通道（`ServerChannelOptions(48)`），承载各类轻量级
//! 流转业务（RingFind、DeviceProfile 等），无需为每个子业务单独建立 NetBus 流。
//!
//! 帧封包与解密由通道层完成，向本服务交付的是剥离信封后的原始 `EXTRA_SHARE_CHANNEL_DATA`
//! 载荷，因此本服务仅做业务路由而不叠加二次封包。

use std::sync::Arc;

use tracing::warn;

use super::protocol::{
    MAX_SHARED_CHANNEL_FRAME_LEN, SHARED_CHANNEL_SERVICE_NAME,
};
use super::router::{SharedChannelHandler, SharedChannelRouter};
use crate::services::{service_mask, InterconnectService};

/// `SharedChannelImpl` 服务端口。
pub struct SharedChannelService {
    router: SharedChannelRouter,
}

impl Default for SharedChannelService {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedChannelService {
    pub fn new() -> Self {
        Self {
            router: SharedChannelRouter::new(),
        }
    }

    /// 挂载子业务处理器（如 `ringfind`、`deviceprofile` 等）。
    pub fn register_handler(&mut self, handler: Arc<dyn SharedChannelHandler>) {
        self.router.register(handler);
    }

    /// 返回已挂载的子业务处理器数量。
    pub fn handler_count(&self) -> usize {
        self.router.handler_count()
    }

    /// 入站分发入口（对应 `SharedChannelReceiver.onReceive`）：校验载荷长度后交由路由器分派。
    pub fn handle_channel_data(
        &self,
        peer_id: &str,
        channel_id: i32,
        data: &[u8],
    ) -> Option<Vec<u8>> {
        self.handle_channel_data_leased(peer_id, channel_id, None, data)
    }

    pub fn handle_channel_data_leased(&self, peer_id: &str, channel_id: i32, lease: Option<&interconnect_core::sdk::ChannelLeaseId>, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() > MAX_SHARED_CHANNEL_FRAME_LEN {
            warn!(
                peer_id,
                channel_id,
                len = data.len(),
                "shared_channel payload exceeds the frame limit"
            );
            return None;
        }
        self.router.dispatch_leased(peer_id, channel_id, lease, data)
    }
}

impl InterconnectService for SharedChannelService {
    fn service_name(&self) -> &'static str {
        SHARED_CHANNEL_SERVICE_NAME
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }





}

