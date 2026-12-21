//! 小米互联后台服务进程内强类型消息与命令总线。
//!
//! 入站 KCP 监听线程与出站连接管理器共享同一个 `XiaomiServiceCommandBus` 与
//! `XiaomiServiceConnectionTracker`，所有状态、诊断、路由与剪贴板事件直接以
//! 强类型 `XiaomiServiceMessage` 枚举投递至 `Runtime`，无文本前缀或 Base64/JSON 二次编解码开销。

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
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

static SERVICE_EVENT_SINK: Mutex<Option<std::sync::mpsc::Sender<XiaomiServiceMessage>>> =
    Mutex::new(None);
static SERVICE_COMMAND_BUS: Mutex<Option<Arc<XiaomiServiceCommandBus>>> = Mutex::new(None);
static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn install_service_event_sink(sender: std::sync::mpsc::Sender<XiaomiServiceMessage>) {
    if let Ok(mut slot) = SERVICE_EVENT_SINK.lock() {
        *slot = Some(sender);
    }
}

pub fn clear_service_event_sink() {
    if let Ok(mut slot) = SERVICE_EVENT_SINK.lock() {
        *slot = None;
    }
    if let Ok(mut cmd_slot) = SERVICE_COMMAND_BUS.lock() {
        *cmd_slot = None;
    }
}

fn emit_message(message: XiaomiServiceMessage) {
    if let Ok(slot) = SERVICE_EVENT_SINK.lock() {
        if let Some(sender) = slot.as_ref() {
            let _ = sender.send(message);
        }
    }
}

/// 向当前活跃的 `XiaomiServiceCommandBus` 投递一条强类型控制指令。
pub fn send_service_command(command: XiaomiClipboardCommand) -> bool {
    let Ok(slot) = SERVICE_COMMAND_BUS.lock() else {
        return false;
    };
    let Some(bus) = slot.as_ref() else {
        return false;
    };
    bus.publish_command(command);
    true
}

pub fn request_service_stop() {
    SERVICE_STOP_REQUESTED.store(true, Ordering::Release);
}

pub fn service_stop_requested() -> bool {
    SERVICE_STOP_REQUESTED.load(Ordering::Acquire)
}

pub fn reset_service_stop() {
    SERVICE_STOP_REQUESTED.store(false, Ordering::Release);
}
const MAX_BUFFERED_SERVICE_COMMANDS: usize = 256;
const REMOTE_CLIPBOARD_FETCH_DEDUP_WINDOW: Duration = Duration::from_secs(120);
const MAX_RECENT_REMOTE_CLIPBOARD_FETCHES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedXiaomiClipboardCommand {
    pub seq: u64,
    pub command: XiaomiClipboardCommand,
}

#[derive(Clone)]
struct BufferedServiceCommand {
    sequence: u64,
    command: XiaomiClipboardCommand,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XiaomiClipboardFileItem {
    pub path: String,
    pub file_name: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XiaomiClipboardCommand {
    Text(String),
    File {
        path: String,
        file_name: String,
        mime_type: String,
    },
    Files(Vec<XiaomiClipboardFileItem>),
    RingFind {
        target_device_id: String,
        start: bool,
    },
    MirrorCast {
        target_device_id: String,
        start: bool,
    },
    RemoteFileConnect {
        target_device_id: String,
    },
}


#[derive(Default)]
struct ServiceCommandBuffer {
    latest_sequence: u64,
    commands: VecDeque<BufferedServiceCommand>,
}

/// Broadcasts every Linux clipboard change to every authenticated Xiaomi
/// session. New subscribers begin at the current sequence and therefore never
/// replay clipboard text that predates their connection.
#[derive(Default)]
pub struct XiaomiServiceCommandBus {
    buffer: Mutex<ServiceCommandBuffer>,
}

impl XiaomiServiceCommandBus {
    pub fn publish(&self, text: String) {
        self.publish_command(XiaomiClipboardCommand::Text(text));
    }

    pub fn publish_file(&self, path: String, file_name: String, mime_type: String) {
        self.publish_command(XiaomiClipboardCommand::File {
            path,
            file_name,
            mime_type,
        });
    }

    pub fn publish_files(&self, files: Vec<XiaomiClipboardFileItem>) {
        self.publish_command(XiaomiClipboardCommand::Files(files));
    }

    pub fn publish_ringfind(&self, target_device_id: String, start: bool) {
        self.publish_command(XiaomiClipboardCommand::RingFind {
            target_device_id,
            start,
        });
    }

    pub fn publish_mirror_cast(&self, target_device_id: String, start: bool) {
        self.publish_command(XiaomiClipboardCommand::MirrorCast {
            target_device_id,
            start,
        });
    }
    pub fn publish_remote_file_connect(&self, target_device_id: String) {
        self.publish_command(XiaomiClipboardCommand::RemoteFileConnect { target_device_id });
    }
    fn publish_command(&self, command: XiaomiClipboardCommand) {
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

    pub fn queued_commands_after(&self, cursor: &mut u64) -> Vec<QueuedXiaomiClipboardCommand> {
        let Ok(buffer) = self.buffer.lock() else {
            return Vec::new();
        };
        let commands = buffer
            .commands
            .iter()
            .filter(|command| command.sequence > *cursor)
            .map(|command| QueuedXiaomiClipboardCommand {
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

/// Counts usable inbound and outbound MessageCenter routes together.
#[derive(Default)]
pub struct XiaomiServiceConnectionTracker {
    active_routes: AtomicUsize,
    active_devices: Mutex<HashMap<String, DeviceRouteCounts>>,
    delivered_commands: Mutex<VecDeque<(String, u64)>>,
}

impl XiaomiServiceConnectionTracker {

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
        let device_id = normalize_service_device_id(device_id);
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
                    emit_xiaomi_service_route(device_id, true);
                }
            }
        }
        if self.active_routes.fetch_add(1, Ordering::AcqRel) == 0 {
            emit_xiaomi_service_state("connected");
        }
        XiaomiServiceConnectionGuard {
            tracker: Arc::clone(self),
            device_id,
            direction,
        }
    }

    pub fn has_inbound_route(&self, device_id: &str) -> bool {
        let Some(device_id) = normalize_service_device_id(device_id) else {
            return false;
        };
        self.active_devices
            .lock()
            .ok()
            .and_then(|devices| devices.get(&device_id).copied())
            .is_some_and(|counts| counts.inbound > 0)
    }


    /// Ensures a queued clipboard command (`command_seq`) is only published
    /// once per peer device across concurrent inbound/outbound routes.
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
        if let Some(normalized) = normalize_service_device_id(device_id) {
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
        if delivered
            .iter()
            .any(|(recorded_key, seq)| *seq == command_seq && keys.iter().any(|k| k == recorded_key))
        {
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
                        emit_xiaomi_service_route(device_id, false);
                    }
                }
            }
        }
        if self.tracker.active_routes.fetch_sub(1, Ordering::AcqRel) == 1 {
            emit_xiaomi_service_state("disconnected");
        }
    }
}

struct RecentRemoteClipboardFetch {
    device_id: String,
    sequence_id: u8,
    claimed_at: Instant,
}

static RECENT_REMOTE_CLIPBOARD_FETCHES: Mutex<VecDeque<RecentRemoteClipboardFetch>> =
    Mutex::new(VecDeque::new());

/// Deduplicates reverse Channel SDK fetches across concurrent inbound and
/// outbound sessions for the same peer and 1-byte clipboard `sequence_id`
/// within Xiaomi's 120-second conflict window.
pub fn claim_remote_clipboard_fetch(device_id: &str, sequence_id: u8) -> bool {
    let device_id = device_id.trim();
    if device_id.is_empty() {
        return true;
    }
    let Ok(mut guard) = RECENT_REMOTE_CLIPBOARD_FETCHES.lock() else {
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

pub fn emit_xiaomi_service_state(state: &str) {
    if state.is_empty()
        || state.len() > 64
        || !state
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    {
        return;
    }
    emit_message(XiaomiServiceMessage::State(state.to_owned()));
}

/// 当反向文件通道打开后立即发送文件元数据事件（实际文件落盘在传输完成后触发）。
pub fn emit_xiaomi_clipboard_file_start_event(
    sequence_id: u8,
    file_name: &str,
    mime_type: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    emit_message(XiaomiServiceMessage::Clipboard(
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

fn normalize_service_device_id(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(value.to_ascii_uppercase());
    }
    if let Ok(bytes) = URL_SAFE_NO_PAD.decode(value) {
        if bytes.len() >= 4 {
            return Some(format!(
                "{:02X}{:02X}{:02X}{:02X}",
                bytes[0], bytes[1], bytes[2], bytes[3]
            ));
        }
    }
    None
}

/// 路由完成认证后发送规范化 8 位十六进制设备 ID 的连接状态变更。
fn emit_xiaomi_service_route(device_id: &str, connected: bool) {
    let Some(normalized) = normalize_service_device_id(device_id) else {
        return;
    };
    emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
        device_id: normalized,
        connected: Some(connected),
        ..Default::default()
    }));
}

/// Extracts human-readable Chinese capability labels from a peer's `business_services`.
/// 展示用能力标签的固定顺序（跨端剪贴板 → 小米互传 → 通知流转 → 响铃查找）。
///
/// 手机 `business_services` 的排列顺序因机型/系统版本而异，界面与持久化都必须按这个
/// 顺序输出，否则两台设备的徽章顺序会不一致（同一台设备重连后也可能变）。
pub const HUMAN_CAPABILITY_ORDER: [&str; 4] = ["跨端剪贴板", "小米互传", "通知流转", "响铃查找"];

pub fn extract_human_capabilities(
    services: &[crate::continuity::wire::sync_frame::BusinessServiceInfoFrame],
) -> Vec<String> {
    let mut present = [false; HUMAN_CAPABILITY_ORDER.len()];
    for s in services {
        let name = s.service_name.as_str();
        if name.eq_ignore_ascii_case("universalClipboard") {
            present[0] = true;
        } else if matches!(
            name,
            "miShareBasic" | "miLyraShare" | "miLyraShareTransfer" | "miOneHopShareBasic"
        ) {
            present[1] = true;
        } else if name == "NotificationTrans" || name == "notifi_trans" {
            present[2] = true;
        } else if name == "shared_channel" || name == "ringfind" {
            present[3] = true;
        }
    }
    HUMAN_CAPABILITY_ORDER
        .iter()
        .zip(present)
        .filter(|(_, present)| *present)
        .map(|(label, _)| (*label).to_string())
        .collect()
}

/// 发送设备屏幕亮灭状态的增量更新（不改变路由连接状态）。
pub fn emit_xiaomi_service_screen_state(device_id_or_did: &str, screen_state: i32) {
    let Some(device_id) = normalize_service_device_id(device_id_or_did) else {
        return;
    };
    emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
        device_id,
        screen_state: Some(screen_state),
        ..Default::default()
    }));
}

/// 发送 `TrustedDeviceInfoFrame` 交换所得的已认证对端机型、市场名与在线能力元数据。
pub fn emit_xiaomi_service_device_metadata(
    device_id_or_did: &str,
    device: &crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame,
) {
    let Some(device_id) = normalize_service_device_id(&device.device_id_short)
        .or_else(|| normalize_service_device_id(device_id_or_did))
    else {
        return;
    };
    let capabilities = extract_human_capabilities(&device.business_services);
    if !device.ip.trim().is_empty() && device.kcp_port > 0 {
        let endpoints_path = crate::paths::default_data_directory()
            .join("xiaomi")
            .join("ble-wlan-endpoints.json");
        let mut map = std::fs::read(&endpoints_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
            .unwrap_or_default();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let entry = map
            .entry(device_id.clone())
            .or_insert_with(|| serde_json::json!({ "device_id": device_id }));
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("device_id".to_string(), serde_json::Value::String(device_id.clone()));
            if !device.device_name.trim().is_empty() {
                obj.insert("device_name".to_string(), serde_json::Value::String(device.device_name.trim().to_string()));
            }
            obj.insert("ip".to_string(), serde_json::Value::String(device.ip.trim().to_string()));
            obj.insert("kcp_port".to_string(), serde_json::Value::from(device.kcp_port));
            obj.insert("updated_at_ms".to_string(), serde_json::Value::from(now_ms));
            if !device.ssid.trim().is_empty() {
                obj.insert("ssid".to_string(), serde_json::Value::String(device.ssid.trim().to_string()));
            }
        }
        if let Ok(out) = serde_json::to_vec(&map) {
            let _ = std::fs::write(&endpoints_path, out);
        }
    }
    emit_message(XiaomiServiceMessage::Route(XiaomiServiceRouteEvent {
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
pub fn emit_xiaomi_service_diagnostic(code: &str) {
    if !is_valid_xiaomi_service_diagnostic(code) {
        return;
    }
    emit_message(XiaomiServiceMessage::Diagnostic(code.to_owned()));
}

pub fn is_valid_xiaomi_service_diagnostic(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

/// 发送一条已认证的远端文本剪贴板事件。
pub fn emit_xiaomi_clipboard_event(
    text: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    emit_message(XiaomiServiceMessage::Clipboard(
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
    ));
    Ok(())
}

/// 发送已接收落盘的远端剪贴板文件事件。
pub fn emit_xiaomi_clipboard_file_event(
    path: &Path,
    file_name: &str,
    mime_type: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    emit_message(XiaomiServiceMessage::Clipboard(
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
    ));
    Ok(())
}

/// 初始化并注册进程内共享的 `XiaomiServiceCommandBus`。
pub fn start_xiaomi_service_command_reader() -> Option<Arc<XiaomiServiceCommandBus>> {
    let commands = Arc::new(XiaomiServiceCommandBus::default());
    if let Ok(mut slot) = SERVICE_COMMAND_BUS.lock() {
        *slot = Some(Arc::clone(&commands));
    }
    Some(commands)
}

#[cfg(test)]
mod capability_order_tests {
    use super::extract_human_capabilities;
    use crate::continuity::wire::sync_frame::BusinessServiceInfoFrame;

    fn service(name: &str) -> BusinessServiceInfoFrame {
        BusinessServiceInfoFrame {
            service_name: name.to_owned(),
            package_name: String::new(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        }
    }

    #[test]
    fn human_capabilities_follow_fixed_order() {
        let services = vec![
            service("ringfind"),
            service("universalClipboard"),
            service("notifi_trans"),
            service("miShareBasic"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传", "通知流转", "响铃查找"]
        );
    }

    #[test]
    fn human_capabilities_ignore_unknown_and_duplicates() {
        let services = vec![
            service("miShareBasic"),
            service("miShareBasic"),
            service("someUnknownService"),
            service("UniversalClipboard"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传"]
        );
    }
}
