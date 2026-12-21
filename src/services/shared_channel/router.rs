//! `shared_channel` 服务内部业务路由器。
//!
//! `SharedChannelImpl` 会将每条入站 `EXTRA_SHARE_CHANNEL_DATA` 载荷分发到已挂载的
//! 各子业务（ringfind、deviceprofile、tv-lyra 等）。此处用已注册处理器列表替代
//! Android 广播：各 [`SharedChannelHandler`] 认领自己能识别的载荷并可选返回响应载荷，
//! 沿同一通道回传。

use std::sync::Arc;

use tracing::debug;

use super::protocol::{
    caller_handler_name, response_caller_id, unwrap_caller_payload, wrap_caller_payload,
};

/// 挂载到 `shared_channel` 的子业务处理器（如 RingFind、DeviceProfile）。
///
/// 对应 Android 端按业务注册的 `BroadcastReceiver`：检查对端传来的原始
/// `EXTRA_SHARE_CHANNEL_DATA` 字节，若消费并返回响应则产出 `Some(response)`，
/// 返回 `None` 表示无需回复或交由下一个处理器尝试。
pub trait SharedChannelHandler: Send + Sync {
    /// 用于日志与 caller 路由匹配的业务标识（如 `"ringfind"`、`"deviceprofile"`）。
    fn handler_name(&self) -> &'static str;

    /// 检查并处理 `data`；属于本业务且需要应答时返回 `Some(response_bytes)`，
    /// 否则返回 `None`。
    fn handle_data(&self, device_id: &str, channel_id: i32, data: &[u8]) -> Option<Vec<u8>>;
    fn handle_leased_data(&self, device_id: &str, channel_id: i32, _lease: Option<&interconnect_core::sdk::ChannelLeaseId>, data: &[u8]) -> Option<Vec<u8>> {
        self.handle_data(device_id, channel_id, data)
    }
}

/// 基于有序处理器列表的默认共享通道路由器。
///
/// 优先按首字节 caller ID 精确匹配处理器名称；无精确匹配时按注册顺序依次试探，
/// 最先返回 `Some` 的处理器胜出。
#[derive(Default)]
pub struct SharedChannelRouter {
    handlers: Vec<Arc<dyn SharedChannelHandler>>,
}

impl SharedChannelRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册子业务处理器（对应 `SharedChannelReceiver`）。
    pub fn register(&mut self, handler: Arc<dyn SharedChannelHandler>) {
        debug!(handler = handler.handler_name(), "shared_channel handler registered");
        self.handlers.push(handler);
    }

    /// 返回已注册的子业务处理器数量。
    pub fn handler_count(&self) -> usize {
        self.handlers.len()
    }

    /// 将单条 `EXTRA_SHARE_CHANNEL_DATA` 载荷分派给子业务处理器，必要时返回待回传字节。
    pub fn dispatch(&self, device_id: &str, channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
        self.dispatch_leased(device_id, channel_id, None, data)
    }

    pub fn dispatch_leased(&self, device_id: &str, channel_id: i32, lease: Option<&interconnect_core::sdk::ChannelLeaseId>, data: &[u8]) -> Option<Vec<u8>> {
        if let Some((caller_id, inner)) = unwrap_caller_payload(data) {
            if let Some(target_name) = caller_handler_name(caller_id) {
                let mut matched_handler = false;
                for handler in &self.handlers {
                    if handler.handler_name() == target_name {
                        matched_handler = true;
                        if let Some(response) = handler.handle_leased_data(device_id, channel_id, lease, inner) {
                            let resp_caller = response_caller_id(caller_id).unwrap_or(caller_id);
                            debug!(
                                handler = handler.handler_name(),
                                channel_id,
                                caller_id,
                                resp_caller,
                                bytes = inner.len(),
                                "shared_channel caller-prefixed payload claimed"
                            );
                            return Some(wrap_caller_payload(resp_caller, &response));
                        }
                    }
                }
                if matched_handler {
                    return None;
                }
            } else {
                for handler in &self.handlers {
                    if let Some(response) = handler.handle_leased_data(device_id, channel_id, lease, inner) {
                        let resp_caller = response_caller_id(caller_id).unwrap_or(caller_id);
                        debug!(
                            handler = handler.handler_name(),
                            channel_id,
                            caller_id,
                            resp_caller,
                            bytes = inner.len(),
                            "shared_channel caller-prefixed payload claimed by fallback handler"
                        );
                        return Some(wrap_caller_payload(resp_caller, &response));
                    }
                }
            }
        }
        for handler in &self.handlers {
            if let Some(response) = handler.handle_leased_data(device_id, channel_id, lease, data) {
                debug!(
                    handler = handler.handler_name(),
                    channel_id,
                    bytes = data.len(),
                    "shared_channel payload claimed"
                );
                return Some(response);
            }
        }
        debug!(channel_id, bytes = data.len(), "shared_channel payload unrouted");
        None
    }
}

