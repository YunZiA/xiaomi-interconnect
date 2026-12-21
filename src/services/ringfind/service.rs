//! 运行在共享通道上的响铃查找服务（`com.miui.circulate.ringfind`）。
//!
//! 手机侧分层设计在 Linux 侧的对应实现：
//! - `RingFindShareChannelImpl`（对应 `RingFindServiceImpl4Sharechannel`）：
//!   维护响铃状态机、应答 start/stop/getStatus、记录状态通知（`ring_state::*`）
//!   以及对端响应错误状态。
//! - `RingFindService`：对外实现 `InterconnectService` 与 `SharedChannelHandler`，
//!   既可由运行时直接挂载，也可注册进 `SharedChannelService` 路由器。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tracing::{debug, info};

use super::packet::{method, packets, ring_state, RingFindPacket};
use crate::services::shared_channel::{
    SharedChannelHandler, SharedChannelService,
};
use crate::services::{service_mask, InterconnectService};

/// 需要播放本地响铃时触发的宿主回调，传入对端设备名用于展示。
pub type RingHook = Arc<dyn Fn(&str) + Send + Sync>;

/// 响铃状态机与状态通知日志（对应 `RingFindServiceImpl4Sharechannel`）。
pub struct RingFindShareChannelImpl {
    /// 当前是否处于响铃状态。
    ringing: AtomicBool,
    /// 宿主响铃触发回调（默认仅输出 `info!` 占位日志）。
    ring_hook: RingHook,
    /// 自构造以来记录的状态通知码列表（对应 `n.a(status)` 调用）。
    notify_log: Mutex<Vec<i32>>,
    /// 最近一次远端终态/错误响应及其 UI 事件序号。
    last_peer_status: Mutex<Option<(u64, i32)>>,
}

impl Default for RingFindShareChannelImpl {
    fn default() -> Self {
        Self::new(Arc::new(|device| {
            info!(device, "RingFind: ring requested (no host audio hook)");
        }))
    }
}

impl RingFindShareChannelImpl {
    pub fn new(ring_hook: RingHook) -> Self {
        Self {
            ringing: AtomicBool::new(false),
            ring_hook,
            notify_log: Mutex::new(Vec::new()),
            last_peer_status: Mutex::new(None),
        }
    }

    /// 查询当前响铃状态（对应 Java `z()`：`F.d() ? 100 : 101`）。
    pub fn status(&self) -> i32 {
        if self.ringing.load(Ordering::SeqCst) {
            ring_state::RINGING
        } else {
            ring_state::IDLE
        }
    }

    pub fn is_ringing(&self) -> bool {
        self.ringing.load(Ordering::SeqCst)
    }

    /// 开始响铃（对应 Java `g0(userName, deviceName)`），返回写入 `[1, 1, status]` 响应的状态码。
    pub fn start_ring(&self, user_name: &str, device_name: &str) -> i32 {
        debug!(user_name, device_name, "RingFind: start ring");
        self.ringing.store(true, Ordering::SeqCst);
        (self.ring_hook)(device_name);
        self.push_notify(ring_state::RINGING);
        ring_state::RINGING
    }

    /// 在 UI 状态中跟踪远端手机是否正在响铃，而不触发本地 PC 音频播放。
    pub fn set_remote_ringing(&self, active: bool) -> i32 {
        self.ringing.store(active, Ordering::SeqCst);
        if active {
            ring_state::RINGING
        } else {
            ring_state::IDLE
        }
    }

    /// 停止响铃（对应 Java `I()`），返回写入 `[1, 2, status]` 响应的状态码。
    pub fn stop_ring(&self) -> i32 {
        debug!("RingFind: stop ring");
        self.ringing.store(false, Ordering::SeqCst);
        self.push_notify(ring_state::IDLE);
        ring_state::IDLE
    }

    /// 超时自动停止路径（对应 `c.i()` / `b.i()`）。
    pub fn stop_for_timeout(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::RING_TIMEOUT);
        }
    }

    /// 对端断连或要求停止服务时的强制清理路径。
    pub fn stop_all(&self) {
        if self.ringing.swap(false, Ordering::SeqCst) {
            self.push_notify(ring_state::RING_INTERRUPT);
        }
    }

    /// 记录状态通知码（对应 Java `A.a(status)`）。
    pub fn push_notify(&self, status: i32) {
        self.notify_log.lock().unwrap().push(status);
    }
    /// 记录从远端 RingFind 对端收到的响应状态码，并按需更新响铃状态与 UI 事件序号。
    pub fn record_peer_response(&self, method: u8, status: i32) {
        match status {
            ring_state::RINGING => self.ringing.store(true, Ordering::SeqCst),
            ring_state::IDLE
            | ring_state::ERROR
            | ring_state::NOT_SUPPORT
            | ring_state::RING_INTERRUPT
            | ring_state::LOSS_AUDIO_FOCUS
            | ring_state::RING_TIMEOUT
            | ring_state::STOP_RING_BY_USER
            | ring_state::STOP_SERVICE_STATUS => self.ringing.store(false, Ordering::SeqCst),

            _ => {}
        }

        if let Some(message) = ring_state::user_message(status) {
            let mut last = self.last_peer_status.lock().unwrap();
            let sequence = last
                .as_ref()
                .map_or(1, |(sequence, _)| sequence.wrapping_add(1).max(1));
            *last = Some((sequence, status));
            info!(method, status, message, "Remote RingFind status received");
        }
    }

    /// 返回最近一次终态/错误状态及其事件序号，供快照驱动的 UI 通知消费。
    pub fn latest_peer_status(&self) -> Option<(u64, i32)> {
        *self.last_peer_status.lock().unwrap()
    }

    /// 获取已记录的状态通知码快照（用于测试与诊断）。
#[cfg(target_os = "linux")]
    pub fn notifications(&self) -> Vec<i32> {
        self.notify_log.lock().unwrap().clone()
    }

    /// 根据已解码的请求报文生成线缆响应（对应 `RequestHandlerService.c`）。
    pub fn handle_request(&self, packet: &RingFindPacket) -> Option<Vec<u8>> {
        match packet {
            RingFindPacket::StartRing {
                user_name,
                device_name,
                ..
            } => Some(packets::response(
                method::START_RING,
                self.start_ring(user_name, device_name),
            )),
            RingFindPacket::StopRing { .. } => Some(packets::response(
                method::STOP_RING,
                self.stop_ring(),
            )),
            RingFindPacket::GetStatus => {
                let status = self.status();
                self.push_notify(status);
                Some(packets::response(method::GET_STATUS, status))
            }
            RingFindPacket::StopServiceRequest => {
                self.stop_all();
                None
            }
            RingFindPacket::Response { method, status } => {
                self.record_peer_response(*method, *status);
                None
            }
        }
    }
}

/// RingFind 服务门面（同时实现 `InterconnectService` 与 `SharedChannelHandler`）。
///
/// Android 端 ringfind 仅挂在 `shared_channel` 下；Rust 端既保留独立
/// `InterconnectService` 实现以便直接挂载，也支持注册进 `SharedChannelService`。
pub struct RingFindService {
    impl_: Arc<RingFindShareChannelImpl>,
}

impl Default for RingFindService {
    fn default() -> Self {
        Self::new(Arc::new(RingFindShareChannelImpl::default()))
    }
}

impl RingFindService {
    /// 围绕共享状态机构建独立 RingFind 服务实例。
    pub fn new(impl_: Arc<RingFindShareChannelImpl>) -> Self {
        Self {
            impl_,
        }
    }

    /// 将当前服务注册为 `SharedChannelService` 的 `ringfind` 业务处理器；
    /// 响应通过 handler 返回值沿共享通道回传。
    pub fn attach_to_shared_channel(
        service: &Arc<RingFindService>,
        channel: &mut SharedChannelService,
    ) {
        channel.register_handler(service.clone());
    }


    /// 返回底层共享状态机句柄（对应 `RingFindServiceImpl4Sharechannel`）。
    pub fn impl_handle(&self) -> Arc<RingFindShareChannelImpl> {
        self.impl_.clone()
    }

    /// `InterconnectService` 与 `SharedChannelHandler` 共用的核心字节分派入口。
    pub fn handle_ringfind_bytes(&self, peer_id: &str, data: &[u8]) -> Option<Vec<u8>> {
        match RingFindPacket::decode(data) {
            Ok(packet) => {
                if packet.is_stop_service_signal() {
                    self.impl_.stop_all();
                    return None;
                }
                self.impl_.handle_request(&packet)
            }
            Err(error) => {
                debug!(peer_id, %error, "ringfind undecodable payload ignored");
                None
            }
        }
    }
}

impl SharedChannelHandler for RingFindService {
    fn handler_name(&self) -> &'static str {
        "ringfind"
    }

    fn handle_data(&self, device_id: &str, _channel_id: i32, data: &[u8]) -> Option<Vec<u8>> {
        self.handle_ringfind_bytes(device_id, data)
    }
}

impl InterconnectService for RingFindService {
    fn service_name(&self) -> &'static str {
        "ringfind"
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }





}


#[cfg(test)]
mod tests {
    use super::{method, ring_state, RingFindPacket, RingFindShareChannelImpl, RingFindService};
    use std::sync::Arc;

    #[test]
    fn remote_errors_clear_ring_state_and_publish_sequenced_messages() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.set_remote_ringing(true);

        assert!(service
            .handle_request(&RingFindPacket::Response {
                method: method::START_RING,
                status: ring_state::NOT_SUPPORT,
            })
            .is_none());
        assert!(!service.is_ringing());
        assert_eq!(
            ring_state::user_message(ring_state::NOT_SUPPORT),
            Some("对方设备不支持响铃查找")
        );
        assert_eq!(
            service.latest_peer_status(),
            Some((1, ring_state::NOT_SUPPORT))
        );

        for (sequence, status, message) in [
            (2, ring_state::ERROR, "对方响铃查找失败"),
            (3, ring_state::RING_INTERRUPT, "对方响铃已中断"),
            (
                4,
                ring_state::LOSS_AUDIO_FOCUS,
                "对方因音频焦点丢失停止响铃",
            ),
            (5, ring_state::RING_TIMEOUT, "对方响铃查找超时"),
            (6, ring_state::STOP_RING_BY_USER, "对方已手动停止响铃"),
        ] {
            service.record_peer_response(method::START_RING, status);
            assert_eq!(service.latest_peer_status(), Some((sequence, status)));
            assert_eq!(ring_state::user_message(status), Some(message));
        }
    }

    /// 304 停止服务哨兵清除响铃状态，但不生成面向用户的提示事件。
    #[test]
    fn stop_service_sentinel_clears_remote_ringing_without_toast() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.set_remote_ringing(true);

        service.record_peer_response(method::STOP_SERVICE, ring_state::STOP_SERVICE_STATUS);

        assert!(!service.is_ringing());
        assert_eq!(service.latest_peer_status(), None);
    }

    #[test]
    fn stop_service_does_not_disable_future_ring_requests() {
        let state = Arc::new(RingFindShareChannelImpl::new(Arc::new(|_| {})));
        let service = RingFindService::new(state.clone());
        let start = RingFindPacket::StartRing {
            user_name: "mock-user".into(), device_name: "mock-phone".into(), timestamp: "0".into(),
        }.encode();
        assert!(service.handle_ringfind_bytes("mock-peer", &start).is_some());
        assert!(state.is_ringing());
        service.handle_ringfind_bytes("mock-peer", &RingFindPacket::StopServiceRequest.encode());
        assert!(!state.is_ringing());
        assert!(service.handle_ringfind_bytes("mock-peer", &start).is_some());
        assert!(state.is_ringing());
    }
}
