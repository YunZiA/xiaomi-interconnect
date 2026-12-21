//! 会话实例的事件与有界命令总线，不访问全局 Runtime。

use crate::continuity::netbus::peer::short_peer_key;
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// 后台服务向 `Runtime` 投递的强类型事件消息。
#[derive(Clone, Debug)]
pub enum XiaomiServiceMessage {
    State(String),
    Diagnostic(String),
    Route(XiaomiServiceRouteEvent),
    Clipboard(XiaomiInboundClipboardEvent),
}

/// 入站或出站通道收到的远端剪贴板事件。
#[derive(Clone, Debug, Default)]
pub struct XiaomiInboundClipboardEvent {
    pub kind: String,
    pub text: String,
    pub path: String,
    pub file_name: String,
    pub mime_type: String,
    pub sequence_id: u8,
    pub source_device_id: String,
    pub source_device_name: String,
    pub source_device_type: String,
    pub created_at_ms: i64,
}

/// 设备路由连接状态或设备元数据增量更新事件。
#[derive(Clone, Debug, Default)]
pub struct XiaomiServiceRouteEvent {
    pub device_id: String,
    /// 元数据增量更新时为 `None`，仅路由连接/断开生命周期事件携带 `Some(bool)`。
    pub connected: Option<bool>,
    pub device_name: String,
    pub model_name: String,
    pub market_name: String,
    pub screen_state: Option<i32>,
    pub lyra_version: String,
    pub ssid: String,
    pub ip: String,
    pub kcp_port: u32,
    pub capabilities: Vec<String>,
}

pub use crate::continuity::netbus::lifecycle::ServiceStopToken;

const MAX_BUFFERED_SERVICE_COMMANDS: usize = 256;
const REMOTE_CLIPBOARD_FETCH_DEDUP_WINDOW: Duration = Duration::from_secs(120);
const MAX_RECENT_REMOTE_CLIPBOARD_FETCHES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedXiaomiServiceCommand {
    pub seq: u64,
    pub command: XiaomiServiceCommand,
}

#[derive(Clone)]
struct BufferedServiceCommand {
    sequence: u64,
    command: XiaomiServiceCommand,
}
#[derive(Clone, Debug, PartialEq, Eq)]
/// 过渡物理会话的通用逻辑通道开通指令；Topic 和 RPC 消息使用 SDK 会话邮箱。
pub enum XiaomiServiceCommand {
    OpenLogicalChannel {
        target_device_id: String,
        service_name: String,
        trust_level: u32,
        payload: Vec<u8>,
    },
    StartRoutePlan {
        target_device_id: String,
        plan_id: String,
    },
}

#[derive(Default)]
struct ServiceCommandBuffer {
    latest_sequence: u64,
    commands: VecDeque<BufferedServiceCommand>,
}

/// 物理连接订阅开通指令；新订阅者从当前序号起步，不重放已失效业务命令。
#[derive(Default)]
pub struct XiaomiServiceCommandBus {
    buffer: Mutex<ServiceCommandBuffer>,
    stop: ServiceStopToken,
}

impl XiaomiServiceCommandBus {
    pub fn new(stop: ServiceStopToken) -> Self {
        Self {
            stop,
            ..Default::default()
        }
    }
    pub fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    pub fn publish_route_plan(&self, target_device_id: String, plan_id: String) {
        self.publish_command(XiaomiServiceCommand::StartRoutePlan { target_device_id, plan_id });
    }
    pub fn publish_command(&self, command: XiaomiServiceCommand) {
        let Ok(mut buffer) = self.buffer.lock() else {
            return;
        };
        buffer.latest_sequence = buffer.latest_sequence.saturating_add(1);
        let sequence = buffer.latest_sequence;
        buffer
            .commands
            .push_back(BufferedServiceCommand { sequence, command });
        while buffer.commands.len() > MAX_BUFFERED_SERVICE_COMMANDS {
            buffer.commands.pop_front();
        }
    }

    pub fn subscribe(&self) -> u64 {
        self.buffer
            .lock()
            .map(|buffer| buffer.latest_sequence)
            .unwrap_or_default()
    }

    pub fn queued_commands_after(&self, cursor: &mut u64) -> Vec<QueuedXiaomiServiceCommand> {
        let Ok(buffer) = self.buffer.lock() else {
            return Vec::new();
        };
        let commands = buffer
            .commands
            .iter()
            .filter(|command| command.sequence > *cursor)
            .map(|command| QueuedXiaomiServiceCommand {
                seq: command.sequence,
                command: command.command.clone(),
            })
            .collect();
        *cursor = buffer.latest_sequence;
        commands
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceRouteDirection {
    Inbound,
    Outbound,
}

#[derive(Default, Clone, Copy)]
struct DeviceRouteCounts {
    inbound: usize,
    outbound: usize,
}

impl DeviceRouteCounts {
    fn total(self) -> usize {
        self.inbound.saturating_add(self.outbound)
    }
}

/// 汇总统计当前可用的入站与出站 MessageCenter 路由总数。
#[derive(Default)]
pub struct XiaomiServiceConnectionTracker {
    events: ServiceEventSink,
    active_routes: AtomicUsize,
    active_devices: Mutex<HashMap<String, DeviceRouteCounts>>,
    delivered_commands: Mutex<VecDeque<(String, u64)>>,
}

impl XiaomiServiceConnectionTracker {
    pub fn with_events(events: ServiceEventSink) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }

    pub fn register_inbound_device(
        self: &Arc<Self>,
        device_id: &str,
    ) -> XiaomiServiceConnectionGuard {
        self.register_device_with_direction(device_id, ServiceRouteDirection::Inbound)
    }

    pub fn register_outbound_device(
        self: &Arc<Self>,
        device_id: &str,
    ) -> XiaomiServiceConnectionGuard {
        self.register_device_with_direction(device_id, ServiceRouteDirection::Outbound)
    }

    fn register_device_with_direction(
        self: &Arc<Self>,
        device_id: &str,
        direction: ServiceRouteDirection,
    ) -> XiaomiServiceConnectionGuard {
        let device_id = short_peer_key(device_id);
        if let Some(device_id) = &device_id {
            if let Ok(mut devices) = self.active_devices.lock() {
                let counts = devices.entry(device_id.clone()).or_default();
                let was_empty = counts.total() == 0;
                match direction {
                    ServiceRouteDirection::Inbound => {
                        counts.inbound = counts.inbound.saturating_add(1);
                    }
                    ServiceRouteDirection::Outbound => {
                        counts.outbound = counts.outbound.saturating_add(1);
                    }
                }
                if was_empty {
                    self.events.emit_xiaomi_service_route(device_id, true);
                }
            }
        }
        if self.active_routes.fetch_add(1, Ordering::AcqRel) == 0 {
            self.events.emit_xiaomi_service_state("connected");
        }
        XiaomiServiceConnectionGuard {
            tracker: Arc::clone(self),
            device_id,
            direction,
        }
    }

    pub fn has_inbound_route(&self, device_id: &str) -> bool {
        let Some(device_id) = short_peer_key(device_id) else {
            return false;
        };
        self.active_devices
            .lock()
            .ok()
            .and_then(|devices| devices.get(&device_id).copied())
            .is_some_and(|counts| counts.inbound > 0)
    }

    /// 确保同一条入队剪贴板指令（`command_seq`）在并发的入站/出站路由间对每个对端设备仅发布一次。
    pub fn claim_command_delivery(
        &self,
        device_id: &str,
        peer_did: Option<&str>,
        command_seq: u64,
    ) -> bool {
        if command_seq == 0 {
            return true;
        }
        let mut keys = Vec::with_capacity(2);
        if let Some(normalized) = short_peer_key(device_id) {
            keys.push(format!("id:{normalized}"));
        }
        if let Some(did) = peer_did.map(str::trim).filter(|value| !value.is_empty()) {
            keys.push(format!("did:{did}"));
        }
        if keys.is_empty() {
            return true;
        }
        let Ok(mut delivered) = self.delivered_commands.lock() else {
            return true;
        };
        if delivered.iter().any(|(recorded_key, seq)| {
            *seq == command_seq && keys.iter().any(|k| k == recorded_key)
        }) {
            return false;
        }
        for key in keys {
            while delivered.len() >= MAX_BUFFERED_SERVICE_COMMANDS {
                delivered.pop_front();
            }
            delivered.push_back((key, command_seq));
        }
        true
    }
}

pub struct XiaomiServiceConnectionGuard {
    tracker: Arc<XiaomiServiceConnectionTracker>,
    device_id: Option<String>,
    direction: ServiceRouteDirection,
}

impl Drop for XiaomiServiceConnectionGuard {
    fn drop(&mut self) {
        if let Some(device_id) = &self.device_id {
            if let Ok(mut devices) = self.tracker.active_devices.lock() {
                if let Some(counts) = devices.get_mut(device_id) {
                    match self.direction {
                        ServiceRouteDirection::Inbound => {
                            counts.inbound = counts.inbound.saturating_sub(1);
                        }
                        ServiceRouteDirection::Outbound => {
                            counts.outbound = counts.outbound.saturating_sub(1);
                        }
                    }
                    if counts.total() == 0 {
                        devices.remove(device_id);
                        self.tracker
                            .events
                            .emit_xiaomi_service_route(device_id, false);
                    }
                }
            }
        }
        if self.tracker.active_routes.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.tracker
                .events
                .emit_xiaomi_service_state("disconnected");
        }
    }
}

struct RecentRemoteClipboardFetch {
    device_id: String,
    sequence_id: u8,
    claimed_at: Instant,
}

/// 单次运行代次的事件端口。关闭端口使旧线程持有的所有副本同时失效。
#[derive(Clone, Default)]
pub struct ServiceEventSink {
    inner: Arc<EventSinkInner>,
}
type CapabilityMapper = dyn Fn(&[crate::continuity::wire::sync_frame::BusinessServiceInfoFrame]) -> Vec<String>
    + Send
    + Sync;
#[derive(Default)]
struct EventSinkInner {
    sender: Mutex<Option<std::sync::mpsc::Sender<XiaomiServiceMessage>>>,
    data_dir: Option<std::path::PathBuf>,
    account_uid: Option<String>,
    capability_mapper: Option<Arc<CapabilityMapper>>,
    recent_fetches: Mutex<VecDeque<RecentRemoteClipboardFetch>>,
    wlan_count: Arc<std::sync::atomic::AtomicU64>,
}
impl ServiceEventSink {
    pub(crate) fn new(
        sender: std::sync::mpsc::Sender<XiaomiServiceMessage>,
        data_dir: std::path::PathBuf,
        account_uid: Option<String>,
        capability_mapper: Arc<CapabilityMapper>,
        wlan_count: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            inner: Arc::new(EventSinkInner {
                sender: Mutex::new(Some(sender)),
                data_dir: Some(data_dir),
                account_uid,
                capability_mapper: Some(capability_mapper),
                recent_fetches: Mutex::new(VecDeque::new()),
                wlan_count,
            }),
        }
    }
    pub(crate) fn close(&self) {
        self.inner
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
    fn emit_message(&self, message: XiaomiServiceMessage) {
        if let Some(sender) = self
            .inner
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = sender.send(message);
        }
    }
    pub(crate) fn mark_wlan_clipboard_delivery(&self) {
        if self
            .inner
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            self.inner.wlan_count.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// 在小米 120 秒冲突窗口内，对同一对端设备与 1 字节剪贴板 `sequence_id` 的并发入站/出站反向 Channel SDK 拉取做去重。
    pub fn claim_remote_clipboard_fetch(&self, device_id: &str, sequence_id: u8) -> bool {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return true;
        }
        let Ok(mut guard) = self.inner.recent_fetches.lock() else {
            return true;
        };
        let now = Instant::now();
        guard.retain(|entry| {
            now.saturating_duration_since(entry.claimed_at) < REMOTE_CLIPBOARD_FETCH_DEDUP_WINDOW
        });
        if guard
            .iter()
            .any(|entry| entry.sequence_id == sequence_id && entry.device_id == device_id)
        {
            return false;
        }
        while guard.len() >= MAX_RECENT_REMOTE_CLIPBOARD_FETCHES {
            guard.pop_front();
        }
        guard.push_back(RecentRemoteClipboardFetch {
            device_id: device_id.to_owned(),
            sequence_id,
            claimed_at: now,
        });
        true
    }

    /// 协商或拉取失败后释放同代次去重记录，允许对端再次发布同一条目。
    pub(crate) fn release_remote_clipboard_fetch(&self, device_id: &str, sequence_id: u8) {
        if let Ok(mut guard) = self.inner.recent_fetches.lock() {
            guard.retain(|entry| entry.device_id != device_id || entry.sequence_id != sequence_id);
        }
    }

    pub fn emit_xiaomi_service_state(&self, state: &str) {
        if state.is_empty()
            || state.len() > 64
            || !state
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
            return;
        }
        self.emit_message(XiaomiServiceMessage::State(state.to_owned()));
    }

    /// 当反向文件通道打开后立即发送文件元数据事件（实际文件落盘在传输完成后触发）。
    pub fn emit_xiaomi_clipboard_file_start_event(
        &self,
        sequence_id: u8,
        file_name: &str,
        mime_type: &str,
        source_device_id: &str,
        source_device_name: &str,
        source_device_type: &str,
    ) -> anyhow::Result<()> {
        self.emit_message(XiaomiServiceMessage::Clipboard(
            XiaomiInboundClipboardEvent {
                kind: "file_start".to_owned(),
                text: String::new(),
                path: String::new(),
                file_name: file_name.to_owned(),
                mime_type: mime_type.to_owned(),
                sequence_id,
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        ));
        Ok(())
    }

    /// 路由完成认证后发送规范化 8 位十六进制设备 ID 的连接状态变更。
    fn emit_xiaomi_service_route(&self, device_id: &str, connected: bool) {
        let Some(normalized) = short_peer_key(device_id) else {
            return;
        };
        self.emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
            device_id: normalized,
            connected: Some(connected),
            ..Default::default()
        }));
    }

    /// 发送设备屏幕亮灭状态的增量更新（不改变路由连接状态）。
    pub fn emit_xiaomi_service_screen_state(&self, device_id_or_did: &str, screen_state: i32) {
        let Some(device_id) = short_peer_key(device_id_or_did) else {
            return;
        };
        self.emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
            device_id,
            screen_state: Some(screen_state),
            ..Default::default()
        }));
    }

    /// 发送 `TrustedDeviceInfoFrame` 交换所得的已认证对端机型、市场名与在线能力元数据。
    pub fn emit_xiaomi_service_device_metadata(
        &self,
        device_id_or_did: &str,
        device: &crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame,
    ) {
        let Some(device_id) =
            short_peer_key(&device.device_id_short).or_else(|| short_peer_key(device_id_or_did))
        else {
            return;
        };
        let capabilities = self
            .inner
            .capability_mapper
            .as_ref()
            .map_or_else(Vec::new, |map| map(&device.business_services));
        if !device.ip.trim().is_empty() && device.kcp_port > 0 {
            if let (Some(data_dir), Some(account_uid)) =
                (&self.inner.data_dir, &self.inner.account_uid)
            {
                let active = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
                if active.is_some() {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as i64;
                    let _ = crate::continuity::discovery::endpoint_cache::upsert_endpoint_entry(
                        data_dir,
                        Some(account_uid.as_str()),
                        &device_id,
                        |obj| {
                            obj.insert(
                                "device_type".to_string(),
                                serde_json::Value::from(device.device_type),
                            );
                            if !device.device_name.trim().is_empty() {
                                obj.insert(
                                    "device_name".to_string(),
                                    serde_json::Value::String(
                                        device.device_name.trim().to_string(),
                                    ),
                                );
                            }
                            obj.insert(
                                "ip".to_string(),
                                serde_json::Value::String(device.ip.trim().to_string()),
                            );
                            obj.insert(
                                "kcp_port".to_string(),
                                serde_json::Value::from(device.kcp_port),
                            );
                            obj.insert(
                                "updated_at_ms".to_string(),
                                serde_json::Value::from(now_ms),
                            );
                            if !device.ssid.trim().is_empty() {
                                obj.insert(
                                    "ssid".to_string(),
                                    serde_json::Value::String(device.ssid.trim().to_string()),
                                );
                            }
                        },
                    );
                }
            }
        }
        self.emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
            device_id,
            connected: None,
            device_name: device.device_name.trim().to_owned(),
            model_name: device.model_name.trim().to_owned(),
            market_name: device.market_name.trim().to_owned(),
            screen_state: Some(device.screen_state),
            lyra_version: device.lyra_version.trim().to_owned(),
            ssid: device.ssid.trim().to_owned(),
            ip: device.ip.trim().to_owned(),
            kcp_port: device.kcp_port,
            capabilities,
        }));
    }

    /// 发送不含敏感数据的连接进度诊断码。
    pub fn emit_xiaomi_service_diagnostic(&self, code: &str) {
        if !is_valid_xiaomi_service_diagnostic(code) {
            return;
        }
        self.emit_message(XiaomiServiceMessage::Diagnostic(code.to_owned()));
    }

    /// 发送一条已认证的远端文本剪贴板事件。
    pub fn emit_xiaomi_clipboard_event(
        &self,
        text: &str,
        source_device_id: &str,
        source_device_name: &str,
        source_device_type: &str,
    ) -> anyhow::Result<()> {
        let sender = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
        let sender = sender.as_ref().ok_or_else(|| anyhow::anyhow!("剪贴板事件代次已结束"))?;
        sender.send(XiaomiServiceMessage::Clipboard(
            XiaomiInboundClipboardEvent {
                kind: "text".to_owned(),
                text: text.to_owned(),
                path: String::new(),
                file_name: String::new(),
                mime_type: String::new(),
                sequence_id: 0,
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        )).map_err(|_| anyhow::anyhow!("剪贴板事件接收端已关闭"))
    }

    /// 发送已接收落盘的远端剪贴板文件事件。
    pub fn emit_xiaomi_clipboard_file_event(
        &self,
        path: &Path,
        file_name: &str,
        mime_type: &str,
        source_device_id: &str,
        source_device_name: &str,
        source_device_type: &str,
    ) -> anyhow::Result<()> {
        // 文件已经落盘。调用方必须得知事件端口关闭，才能清理尚未移交的旧代次文件。
        let sender = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
        let sender = sender.as_ref().ok_or_else(|| anyhow::anyhow!("剪贴板事件代次已结束"))?;
        sender.send(XiaomiServiceMessage::Clipboard(
            XiaomiInboundClipboardEvent {
                kind: "file".to_owned(),
                text: String::new(),
                path: path.to_string_lossy().into_owned(),
                file_name: file_name.to_owned(),
                mime_type: mime_type.to_owned(),
                sequence_id: 0,
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        )).map_err(|_| anyhow::anyhow!("剪贴板事件接收端已关闭"))
    }
}

pub fn is_valid_xiaomi_service_diagnostic(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

#[cfg(test)]
mod instance_tests {
    use super::*;

    #[test]
    fn closed_event_port_cannot_deliver_into_replacement_session() {
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        let (tx_b, rx_b) = std::sync::mpsc::channel();
        let a = ServiceEventSink::new(
            tx_a,
            std::path::PathBuf::new(),
            None,
            Arc::new(|_| Vec::new()),
            Default::default(),
        );
        let b = ServiceEventSink::new(
            tx_b,
            std::path::PathBuf::new(),
            None,
            Arc::new(|_| Vec::new()),
            Default::default(),
        );
        let old = a.clone();
        a.close();
        old.emit_xiaomi_service_state("connected");
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());
        b.emit_xiaomi_service_state("connected");
        assert!(matches!(
            rx_b.try_recv(),
            Ok(XiaomiServiceMessage::State(_))
        ));
        assert!(old.claim_remote_clipboard_fetch("fixture", 1));
        assert!(!old.claim_remote_clipboard_fetch("fixture", 1));
        assert!(b.claim_remote_clipboard_fetch("fixture", 1));
    }
}
