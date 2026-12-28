//! 运行在共享通道上的响铃查找服务（`com.miui.circulate.ringfind`）。
//!
//! 手机侧分层设计在 Linux 侧的对应实现：
//! - `RingFindShareChannelImpl`（对应 `RingFindServiceImpl4Sharechannel`）：
//!   维护响铃状态机、应答 start/stop/getStatus、记录状态通知（`ring_state::*`）
//!   以及对端响应错误状态。
//! - `RingFindService`：对外实现 `InterconnectService` 与 `SharedChannelHandler`，
//!   既可由运行时直接挂载，也可注册进 `SharedChannelService` 路由器。

use crate::host::lock_policy::{CacheMutex, CriticalMutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tracing::{debug, info};

use super::packet::{method, packets, ring_state, RingFindPacket};
use super::remote_state::{RemoteRingBook, RemoteRingPhase, RemoteRingSnapshot, RingToken};
use crate::services::shared_channel::{
    SharedChannelHandler, SharedChannelService,
};
use crate::services::{service_mask, InterconnectService};

/// 需要播放本地响铃时触发的宿主回调，传入对端设备名用于展示。
pub type RingHook = Arc<dyn Fn(&str) + Send + Sync>;

/// 响铃状态机与状态通知日志（对应 `RingFindServiceImpl4Sharechannel`）。
pub struct RingFindShareChannelImpl {
    observer: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// 当前是否处于响铃状态。
    ringing: AtomicBool,
    remote: CriticalMutex<RemoteRingBook>,
    /// 宿主响铃触发回调（默认仅输出 `info!` 占位日志）。
    ring_hook: RingHook,
    /// 自构造以来记录的状态通知码列表（对应 `n.a(status)` 调用）。
    notify_log: CacheMutex<Vec<i32>>,
    /// 最近一次远端终态/错误响应及其 UI 事件序号。
    last_peer_status: CacheMutex<Option<(u64, i32)>>,
    /// 最近一次本端失败（例如缺少蓝牙路由或 GATT 建链失败）及其 UI 事件序号。
    last_local_status: CacheMutex<Option<(u64, String)>>,
    /// 串行递增的响铃状态事件序号；远端响应与本端失败共享同一序号源以保证单调递增。
    peer_status_sequence: AtomicU64,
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
            observer: Default::default(),
            ringing: AtomicBool::new(false),
            remote: CriticalMutex::new(RemoteRingBook::default(), "响铃远端操作账本"),
            ring_hook,
            notify_log: CacheMutex::new_default("响铃通知诊断"),
            last_peer_status: CacheMutex::new_default("远端响铃通知"),
            last_local_status: CacheMutex::new_default("本地响铃状态通知"),
            peer_status_sequence: AtomicU64::new(0),
        }
    }

    /// 装配时注册一次。手机回执、本地音频超时和后台失败均可能脱离命令线程发生。
    pub(crate) fn observe_state(&self, callback: impl Fn() + Send + Sync + 'static) {
        assert!(self.observer.set(Box::new(callback)).is_ok());
    }

    fn changed(&self) {
        if let Some(observer) = self.observer.get() {
            observer();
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

    pub(crate) fn begin_remote(&self, target: &str, peer: &str, start: bool) -> RingToken {
        let Ok(mut book) = self.remote.lock() else {
            return RingToken {
                trace: crate::host::logging::Trace::background(crate::host::logging::Operation::Ring),
                peer: crate::continuity::netbus::peer::canonical_peer_key(peer),
                id: 0,
            };
        };
        let token = book.begin(target, peer, start, std::time::Instant::now());
        drop(book);
        self.changed();
        token
    }

    pub(crate) fn remote_is_current(&self, token: &RingToken) -> bool {
        self.remote
            .lock()
            .map(|book| book.is_current(token))
            .unwrap_or(false)
    }

    /// 入队与凭据绑定在同一业务锁下完成，极快的手机响应也不能抢在操作登记之前。
    pub(crate) fn queue_remote_delivery(
        &self,
        token: &RingToken,
        submit: impl FnOnce() -> anyhow::Result<(interconnect_core::sdk::ChannelSender, interconnect_core::sdk::DeliveryReceipt)>,
    ) -> anyhow::Result<bool> {
        let mut book = self.remote.lock()?;
        if !book.is_current(token) { return Ok(false); }
        let (sender, receipt) = submit()?;
        let bound = book.bind(token, sender.lease_id(), receipt);
        drop(book);
        if bound { self.changed(); }
        Ok(bound)
    }

    pub(crate) fn remote_phase(&self, token: &RingToken, phase: RemoteRingPhase) -> bool {
        let Ok(mut book) = self.remote.lock() else {
            return false;
        };
        let changed = book.set_phase(token, phase);
        drop(book);
        if changed { self.changed(); }
        changed
    }

    pub(crate) fn remote_response(&self, token: &RingToken, lease: Option<&interconnect_core::sdk::ChannelLeaseId>, method: u8, status: i32) {
        let Ok(mut book) = self.remote.lock() else {
            return;
        };
        let matched = book.response(token, lease, method, status, std::time::Instant::now());
        drop(book);
        if matched {
            self.record_peer_response(method, status);
        }
    }

    pub(crate) fn remote_response_for_peer(&self, peer: &str, lease: &interconnect_core::sdk::ChannelLeaseId, method: u8, status: i32) {
        let Ok(book) = self.remote.lock() else {
            return;
        };
        let token = book.token_for_peer(peer);
        drop(book);
        if let Some(token) = token { self.remote_response(&token, Some(lease), method, status); }
    }

    pub(crate) fn remote_failure(&self, token: &RingToken, phase: RemoteRingPhase, message: impl Into<String>) {
        if self.remote_phase(token, phase) { self.record_local_failure(false, message); }
    }

    pub(crate) fn reconcile_remote(&self) -> (Vec<(RingToken, String, bool)>, bool) {
        self.remote
            .lock()
            .map(|mut book| book.reconcile(std::time::Instant::now()))
            .unwrap_or_else(|_| (Vec::new(), false))
    }

    pub(crate) fn remote_snapshots(&self) -> Vec<RemoteRingSnapshot> {
        self.remote
            .lock()
            .map(|book| book.snapshots())
            .unwrap_or_default()
    }

    pub(crate) fn has_remote_activity(&self) -> bool { self.remote_snapshots().iter().any(RemoteRingSnapshot::wants_ringing) }

    pub(crate) fn clear_remote(&self) {
        self.remote.teardown(|book| book.clear());
        self.changed();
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
        self.notify_log.lock().push(status);
        self.changed();
    }
    /// 只记录已关联的远端响应诊断，不修改本机音频状态。
    pub fn record_peer_response(&self, method: u8, status: i32) {

        if let Some(message) = ring_state::user_message(status) {
            let mut last = self.last_peer_status.lock();
            let sequence = self
                .peer_status_sequence
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1)
                .max(1);
            *last = Some((sequence, status));
            info!(method, status, message, "Remote RingFind status received");
        }
        self.changed();
    }

    /// 记录本地蓝牙/路由失败引发的状态提示，按需终止响铃并更新 UI 事件序号。
    pub fn record_local_failure(&self, stop_ringing: bool, message: impl Into<String>) {
        if stop_ringing {
            self.ringing.store(false, Ordering::SeqCst);
        }
        let message = message.into();
        let mut last = self.last_local_status.lock();
        let sequence = self
            .peer_status_sequence
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
            .max(1);
        *last = Some((sequence, message));
        drop(last);
        self.changed();
    }

    /// 返回最近一次终态/错误状态及其事件序号，供快照驱动的 UI 通知消费。
    pub fn latest_peer_status(&self) -> Option<(u64, i32)> {
        *self.last_peer_status.lock()
    }

    /// 返回最近一次向 UI 展示的状态事件（远端错误与本地失败按序号取最新者）。
    pub fn latest_status_event(&self) -> Option<(u64, String)> {
        let peer = (*self.last_peer_status.lock())
            .and_then(|(sequence, status)| {
                ring_state::user_message(status).map(|msg| (sequence, msg.to_string()))
            });
        let local = self.last_local_status.lock().clone();
        match (peer, local) {
            (Some(p), Some(l)) => Some(if l.0 > p.0 { l } else { p }),
            (Some(p), None) => Some(p),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        }
    }

    /// 获取已记录的状态通知码快照（用于测试与诊断）。
#[cfg(target_os = "linux")]
    pub fn notifications(&self) -> Vec<i32> {
        self.notify_log.lock().clone()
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
                // 缺少租约或操作身份的兼容响应不能推进远端业务状态。
                let _ = (method, status);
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
        self.handle_ringfind_leased(peer_id, None, data)
    }

    fn handle_ringfind_leased(&self, peer_id: &str, lease: Option<&interconnect_core::sdk::ChannelLeaseId>, data: &[u8]) -> Option<Vec<u8>> {
        match RingFindPacket::decode(data) {
            Ok(packet) => {
                if let RingFindPacket::Response { method, status } = packet {
                    if let Some(lease) = lease { self.impl_.remote_response_for_peer(peer_id, lease, method, status); }
                    return None;
                }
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

    fn handle_leased_data(&self, device_id: &str, _channel_id: i32, lease: Option<&interconnect_core::sdk::ChannelLeaseId>, data: &[u8]) -> Option<Vec<u8>> {
        self.handle_ringfind_leased(device_id, lease, data)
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
    fn poisoned_status_cache_drops_stale_toast_without_reusing_event_sequence() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.record_peer_response(method::START_RING, ring_state::NOT_SUPPORT);
        assert_eq!(service.latest_peer_status(), Some((1, ring_state::NOT_SUPPORT)));
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _guard = service.last_peer_status.lock();
            panic!("模拟提示状态更新中断");
        })).is_err());
        assert_eq!(service.latest_peer_status(), None);
        service.record_peer_response(method::START_RING, ring_state::ERROR);
        assert_eq!(service.latest_peer_status(), Some((2, ring_state::ERROR)));
    }

    #[test]
    fn shared_channel_ringfind_error_response_updates_peer_status() {
        use crate::services::shared_channel::{protocol, SharedChannelService};
        let service = Arc::new(RingFindService::default());
        let state = service.impl_handle();
        let mut channel = SharedChannelService::new();
        RingFindService::attach_to_shared_channel(&service, &mut channel);
        let routes = interconnect_core::sdk::protocol::session_registry::PluginRoutes::default();
        let route = routes.register("fixture-peer", "shared_channel");
        let token = state.begin_remote("fixture-peer", "fixture-peer", true);
        let sender = route.sender();
        assert!(state.queue_remote_delivery(&token, || Ok((sender.clone(), sender.send_tracked(vec![1])?))).unwrap());
        route.claim_pending().pop().unwrap().submit_with(|_| Ok::<_, anyhow::Error>(())).unwrap();
        assert!(!state.is_ringing());

        let response = RingFindPacket::Response {
            method: method::START_RING,
            status: ring_state::NOT_SUPPORT,
        }.encode();
        let wrapped = protocol::wrap_caller_payload(protocol::CALLER_RINGFIND_RESPONSE, &response);
        assert!(channel.handle_channel_data_leased("fixture-peer", 1, Some(&sender.lease_id()), &wrapped).is_none());
        assert_eq!(state.latest_peer_status(), Some((1, ring_state::NOT_SUPPORT)));
        assert!(!state.is_ringing());
    }

    #[test]
    fn remote_errors_clear_ring_state_and_publish_sequenced_messages() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        let token = service.begin_remote("fixture-peer", "fixture-peer", true);
        service.remote_phase(&token, super::RemoteRingPhase::Sending);

        service.remote_response(&token, None, method::START_RING, ring_state::NOT_SUPPORT);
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
        let token = service.begin_remote("fixture-peer", "fixture-peer", true);
        service.remote_phase(&token, super::RemoteRingPhase::Sending);

        service.remote_response(&token, None, method::START_RING, ring_state::STOP_SERVICE_STATUS);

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

    #[test]
    fn local_failure_stops_ringing_and_orders_with_peer_status() {
        let service = RingFindShareChannelImpl::new(Arc::new(|_| {}));
        service.start_ring("fixture-user", "fixture-device");
        assert!(service.is_ringing());

        service.record_local_failure(true, "蓝牙响铃失败：连接超时");
        assert!(!service.is_ringing());
        assert_eq!(
            service.latest_status_event(),
            Some((1, "蓝牙响铃失败：连接超时".to_string()))
        );

        service.record_peer_response(method::START_RING, ring_state::RING_TIMEOUT);
        assert_eq!(
            service.latest_status_event(),
            Some((2, "对方响铃查找超时".to_string()))
        );
    }
}
