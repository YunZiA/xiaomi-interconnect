//! 已协商客户端数据通道的服务注册表。传输层完成线路握手后按服务选择业务处理器。

use crate::continuity::wire::kcp::XiaomiKcpSession;
use std::{net::IpAddr, sync::Arc};

/// 单次打开成功的数据通道；借用仅在该工作线程内有效。
pub(crate) struct ClientChannel<'a> {
    pub(crate) socket: &'a mut XiaomiKcpSession,
    pub(crate) transport_key: &'a [u8; 32],
    pub(crate) fallback_key: Option<&'a [u8; 32]>,
    pub(crate) peer_id: &'a str,
    pub(crate) peer_ip: IpAddr,
    pub(crate) service_name: &'a str,
    pub(crate) channel_id: u32,
    pub(crate) log_side: &'static str,
    pub(crate) stop: &'a interconnect_core::driver_api::StopToken,
    pub(crate) route_alive: &'a Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) trait ClientChannelHandler: Send + Sync {
    /// 优先级越小越先选择；用于兼容历史共享通道路由的业务载荷识别规则。
    fn priority(&self) -> u8;

    fn accepts(&self, service_name: &str, payload: &[u8], generic_sender: bool) -> bool;

    fn initial_payload(&self, _peer_id: &str, payload: Vec<u8>) -> Vec<u8> {
        payload
    }

    fn run(&self, channel: ClientChannel<'_>);

    fn report_open_error(&self, _service_name: &str, _peer_id: &str, _detail: &str) {}

    fn route_opening(&self, _service: &str, _peers: &[String]) {}
    fn route_open_failed(&self, _service: &str, _peers: &[String]) {}
    fn route_disconnected(&self, _service: &str, _peer: &str) {}

    /// 有需要持续使用升级链路的业务时保持物理会话存活。
    fn keeps_link_alive(&self) -> bool {
        false
    }
}

#[derive(Clone, Default)]
pub(crate) struct ClientChannelHandlers {
    handlers: Arc<Vec<Arc<dyn ClientChannelHandler>>>,
}

impl std::fmt::Debug for ClientChannelHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientChannelHandlers")
            .field("count", &self.handlers.len())
            .finish()
    }
}

impl ClientChannelHandlers {
    /// 装配期注册。共享后的副本持有各自稳定的处理器集合。
    pub(crate) fn register(&mut self, handler: impl ClientChannelHandler + 'static) {
        let handlers = Arc::make_mut(&mut self.handlers);
        handlers.push(Arc::new(handler));
        handlers.sort_by_key(|handler| handler.priority());
    }

    pub(crate) fn select(
        &self,
        service_name: &str,
        payload: &[u8],
        generic_sender: bool,
    ) -> Option<Arc<dyn ClientChannelHandler>> {
        self.handlers
            .iter()
            .find(|handler| handler.accepts(service_name, payload, generic_sender))
            .cloned()
    }

    pub(crate) fn report_open_error(&self, service_name: &str, peer_id: &str, detail: &str) {
        for handler in self.handlers.iter() {
            handler.report_open_error(service_name, peer_id, detail);
        }
    }

    /// 逻辑协商阶段的业务生命周期通知，不在协议层生成业务握手或清理业务状态。
    pub(crate) fn route_opening(&self, service: &str, peers: &[String]) {
        for handler in self.handlers.iter() { handler.route_opening(service, peers); }
    }
    pub(crate) fn route_open_failed(&self, service: &str, peers: &[String]) {
        for handler in self.handlers.iter() { handler.route_open_failed(service, peers); }
    }
    pub(crate) fn route_disconnected(&self, service: &str, peer: &str) {
        for handler in self.handlers.iter() { handler.route_disconnected(service, peer); }
    }

    pub(crate) fn keeps_link_alive(&self) -> bool {
        self.handlers
            .iter()
            .any(|handler| handler.keeps_link_alive())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MarkerHandler {
        priority: u8,
        marker: u8,
        service: Option<&'static str>,
        keep_alive: bool,
        errors: Arc<Mutex<Vec<(String, String, String)>>>,
    }

    impl ClientChannelHandler for MarkerHandler {
        fn priority(&self) -> u8 {
            self.priority
        }

        fn accepts(&self, service: &str, _payload: &[u8], generic_sender: bool) -> bool {
            self.service.map_or(!generic_sender, |name| name == service)
        }

        fn initial_payload(&self, _peer: &str, _payload: Vec<u8>) -> Vec<u8> {
            vec![self.marker]
        }

        fn run(&self, _channel: ClientChannel<'_>) {}

        fn report_open_error(&self, service: &str, peer: &str, detail: &str) {
            if self.service == Some(service) {
                self.errors
                    .lock()
                    .unwrap()
                    .push((service.into(), peer.into(), detail.into()));
            }
        }

        fn keeps_link_alive(&self) -> bool {
            self.keep_alive
        }
    }

    #[test]
    fn ordered_registration_preserves_existing_session_snapshot() {
        let mut future = ClientChannelHandlers::default();
        let errors = Arc::new(Mutex::new(Vec::new()));
        future.register(MarkerHandler {
            priority: 100,
            marker: 1,
            service: None,
            keep_alive: false,
            errors: errors.clone(),
        });
        let existing = future.clone();
        future.register(MarkerHandler {
            priority: 10,
            marker: 2,
            service: Some("fixture-channel"),
            keep_alive: true,
            errors: errors.clone(),
        });

        let marker = |registry: &ClientChannelHandlers, service, generic_sender| {
            registry
                .select(service, &[], generic_sender)
                .map(|h| h.initial_payload("fixture-peer", vec![]))
        };
        assert_eq!(marker(&existing, "fixture-channel", false), Some(vec![1]));
        assert_eq!(marker(&future, "fixture-channel", false), Some(vec![2]));
        assert_eq!(marker(&future, "fixture-channel", true), Some(vec![2]));
        assert_eq!(marker(&future, "unknown-channel", true), None);
        assert!(!existing.keeps_link_alive());
        assert!(future.keeps_link_alive());

        existing.report_open_error("fixture-channel", "fixture-peer", "before");
        future.report_open_error("fixture-channel", "fixture-peer", "after");
        assert_eq!(
            *errors.lock().unwrap(),
            vec![(
                "fixture-channel".to_string(),
                "fixture-peer".to_string(),
                "after".to_string()
            )]
        );
    }
}
