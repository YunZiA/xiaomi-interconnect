//! WLAN 与 BLE 共用的逻辑路由判定。只描述寻址，不代替握手与认证。

use crate::wire::netbus_frame::LogiConnFrame;
use std::time::Duration;

/// 成功确认的逻辑通道响应；后续介质升级仍由业务附加对应 upgrade 帧。
pub fn accepted_response_ack() -> crate::wire::netbus_frame::LogiConnInnerFrame {
    use crate::wire::netbus_frame::{
        response_ack_inner_frame, LogiConnResponseAckFrame,
    };
    response_ack_inner_frame(LogiConnResponseAckFrame {
        status: 0,
        private_data: Vec::new(),
        first_sequence: 0,
        options: None,
    })
}

/// 物理同步与逻辑握手之间的会话边界。BLE 复用已经建立的物理连接时，允许一次超时回退。
#[derive(Default)]
pub struct NetBusSessionEngine {
    phase: PhysicalPhase,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PhysicalPhase {
    #[default]
    AwaitingSync,
    Reused,
    Confirmed,
}

impl NetBusSessionEngine {
    pub const BLE_PHYSICAL_SYNC_TIMEOUT: Duration = Duration::from_millis(450);

    pub fn awaiting_physical_sync(&self) -> bool {
        self.phase == PhysicalPhase::AwaitingSync
    }

    /// 物理同步阶段统一使用一次短等待；进入逻辑连接后才应用业务自己的静默窗口。
    pub fn wait_duration(&self, business_wait: impl FnOnce() -> Duration) -> Duration {
        if self.awaiting_physical_sync() {
            Self::BLE_PHYSICAL_SYNC_TIMEOUT
        } else {
            business_wait()
        }
    }

    /// 已连接的 BLE 物理通道可能忽略新的 SyncDeviceInfoRequest。只允许一次逻辑握手回退。
    pub fn on_physical_sync_timeout(&mut self) -> bool {
        if !self.awaiting_physical_sync() {
            return false;
        }
        self.phase = PhysicalPhase::Reused;
        true
    }

    /// 处理实际物理响应；返回值表示是否需要首次启动逻辑握手，迟到的响应不重复启动。
    pub fn on_physical_sync_response(&mut self) -> bool {
        let first = self.awaiting_physical_sync();
        self.phase = PhysicalPhase::Confirmed;
        first
    }

    /// 每次 BLE 会话生成新的逻辑连接 ID，避免对端缓存中残留的历史通道冲突。
    pub fn new_ble_connection_id() -> u32 {
        use rand::Rng;
        loop {
            let candidate = rand::rng().next_u32() & 0x7fff_ffff;
            if candidate > 100 {
                return candidate;
            }
        }
    }

}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientRoutePhase {
    SyncSent,
    AwaitingResponse,
    AwaitingChannelOpen,
    ChannelOpenConsumed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRoutePhase {
    AwaitingResponseAck,
    Connected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicalRouteMatch {
    /// 已绑定双方 ID 的通道。
    Connected,
    /// 客户端等待对端分配 ID，允许初始帧的 remote_id 为零。
    Opening,
    /// 对端主动创建子通道，按连接 ID 与任一已知通道 ID 选择处理器。
    PeerInitiated,
    /// 已发请求的 MessageCenter 通道。
    MessageCenter,
}

pub fn matches_logical_route(
    frame: &LogiConnFrame,
    local_id: u8,
    peer_id: Option<u8>,
    connection_id: u32,
    mode: LogicalRouteMatch,
) -> bool {
    if frame.logi_conn_id != connection_id {
        return false;
    }
    let local_matches = frame.remote_id == u32::from(local_id);
    let peer_matches = peer_id.is_none_or(|id| frame.local_id == u32::from(id));
    match mode {
        LogicalRouteMatch::Connected | LogicalRouteMatch::MessageCenter => {
            local_matches && peer_matches
        }
        LogicalRouteMatch::Opening => (local_matches || frame.remote_id == 0) && peer_matches,
        LogicalRouteMatch::PeerInitiated => local_matches || peer_matches,
    }
}

/// BLE 双通道初始 SyncInfo 的 remote_id 可能为零，连接 ID 优先区分主通道。
pub fn is_ble_message_center_frame(
    frame: &LogiConnFrame,
    open_mc_first: bool,
    message_center_connection_id: u32,
    secondary_requested: bool,
) -> bool {
    open_mc_first
        && (frame.remote_id == 1
            || frame.logi_conn_id == message_center_connection_id
            || (frame.remote_id == 0 && !secondary_requested))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_physical_link_starts_logical_handshake_only_once() {
        let mut engine = NetBusSessionEngine::default();
        assert!(engine.awaiting_physical_sync());
        assert_eq!(engine.wait_duration(|| panic!("物理同步期间不应计算业务等待")), NetBusSessionEngine::BLE_PHYSICAL_SYNC_TIMEOUT);
        assert!(engine.on_physical_sync_timeout());
        assert_eq!(engine.wait_duration(|| Duration::from_secs(1)), Duration::from_secs(1));
        assert!(!engine.on_physical_sync_timeout());
        assert!(!engine.on_physical_sync_response());
        assert!(!engine.awaiting_physical_sync());
        let mut fresh = NetBusSessionEngine::default();
        assert!(fresh.on_physical_sync_response());
        assert!(!fresh.on_physical_sync_timeout());
    }

    #[test]
    fn opening_accepts_unassigned_destination_but_connected_does_not() {
        let frame = LogiConnFrame {
            local_id: 2,
            remote_id: 0,
            logi_conn_id: 123,
            ..Default::default()
        };
        assert!(matches_logical_route(
            &frame,
            1,
            Some(2),
            123,
            LogicalRouteMatch::Opening
        ));
        assert!(!matches_logical_route(
            &frame,
            1,
            Some(2),
            123,
            LogicalRouteMatch::Connected
        ));
        assert!(!matches_logical_route(
            &frame,
            1,
            Some(2),
            124,
            LogicalRouteMatch::Opening
        ));
    }

    #[test]
    fn ble_initial_frame_selects_message_center_only_before_secondary_request() {
        let mut frame = LogiConnFrame {
            local_id: 2,
            remote_id: 0,
            logi_conn_id: 123,
            ..Default::default()
        };
        assert!(is_ble_message_center_frame(&frame, true, 124, false));
        assert!(!is_ble_message_center_frame(&frame, true, 124, true));
        frame.logi_conn_id = 124;
        assert!(is_ble_message_center_frame(&frame, true, 124, true));
        assert!(!is_ble_message_center_frame(&frame, false, 124, false));
    }
}
