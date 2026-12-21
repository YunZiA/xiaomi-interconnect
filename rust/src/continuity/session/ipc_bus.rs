//! Shared process-local plumbing for the long-lived Xiaomi clipboard service.
//!
//! The inbound KCP listener and the outbound authenticated connection manager
//! run in the same helper process. They share one command bus so every local
//! clipboard change is broadcast to every connected phone, and one connection
//! tracker so the Flutter side only sees `disconnected` after the last usable
//! MessageCenter route closes.

use anyhow::Context;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, Write},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const XIAOMI_SERVICE_MODE_ENV: &str = "XIAOMI_INBOUND_SERVICE_MODE";
pub const XIAOMI_SERVICE_EVENT_PREFIX: &str = "@clipboard-sync:event:";
pub const XIAOMI_SERVICE_STATE_PREFIX: &str = "@clipboard-sync:state:";
pub const XIAOMI_SERVICE_DIAGNOSTIC_PREFIX: &str = "@clipboard-sync:diagnostic:";
pub const XIAOMI_SERVICE_ROUTE_PREFIX: &str = "@clipboard-sync:route:";
pub const XIAOMI_SERVICE_COMMAND_PREFIX: &str = "@clipboard-sync:send:";
pub const XIAOMI_SERVICE_FILE_COMMAND_PREFIX: &str = "@clipboard-sync:send-file:";
pub const XIAOMI_SERVICE_FILES_COMMAND_PREFIX: &str = "@clipboard-sync:send-files:";
pub const XIAOMI_SERVICE_RING_COMMAND_PREFIX: &str = "@clipboard-sync:ring:";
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
}

#[derive(serde::Deserialize)]
struct XiaomiFileCommandWire {
    path: String,
    file_name: String,
    mime_type: String,
}
#[derive(serde::Deserialize)]
struct XiaomiRingCommandWire {
    #[serde(default)]
    target_device_id: String,
    #[serde(default)]
    start: bool,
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

    pub fn commands_after(&self, cursor: &mut u64) -> Vec<XiaomiClipboardCommand> {
        self.queued_commands_after(cursor)
            .into_iter()
            .map(|item| item.command)
            .collect()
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
    pub fn register_device(self: &Arc<Self>, device_id: &str) -> XiaomiServiceConnectionGuard {
        self.register_device_with_direction(device_id, ServiceRouteDirection::Inbound)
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

    pub fn has_outbound_route(&self, device_id: &str) -> bool {
        let Some(device_id) = normalize_service_device_id(device_id) else {
            return false;
        };
        self.active_devices
            .lock()
            .ok()
            .and_then(|devices| devices.get(&device_id).copied())
            .is_some_and(|counts| counts.outbound > 0)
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

    pub fn active_routes(&self) -> usize {
        self.active_routes.load(Ordering::Acquire)
    }

    pub fn active_devices(&self) -> usize {
        self.active_devices
            .lock()
            .map(|devices| devices.len())
            .unwrap_or_default()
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

pub fn xiaomi_service_mode() -> bool {
    std::env::var_os(XIAOMI_SERVICE_MODE_ENV).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn emit_xiaomi_service_state(state: &str) {
    if !xiaomi_service_mode() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{XIAOMI_SERVICE_STATE_PREFIX}{state}");
    let _ = stdout.flush();
}


/// Emits file metadata as soon as the authenticated reverse file channel is
/// opened. The actual file bytes are still sent only by the completion event.
pub fn emit_xiaomi_clipboard_file_start_event(
    sequence_id: u8,
    file_name: &str,
    mime_type: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    if !xiaomi_service_mode() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "kind": "file_start",
        "sequence_id": sequence_id,
        "file_name": file_name,
        "mime_type": mime_type,
        "source_device_id": source_device_id,
        "source_device_name": source_device_name,
        "source_device_type": source_device_type,
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{XIAOMI_SERVICE_EVENT_PREFIX}{encoded}")?;
    stdout.flush()?;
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

/// Emits only the canonical eight-character Lyra discovery identifier after
/// the route has completed authentication. The helper pipe is private, and
/// the same identifier is already visible in the mDNS device list.
fn emit_xiaomi_service_route(device_id: &str, connected: bool) {
    if !xiaomi_service_mode() {
        return;
    }
    let payload = serde_json::json!({
        "device_id": device_id,
        "connected": connected,
    });
    let Ok(encoded) = serde_json::to_vec(&payload).map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
    else {
        return;
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{XIAOMI_SERVICE_ROUTE_PREFIX}{encoded}");
    let _ = stdout.flush();
}

/// Extracts human-readable Chinese capability labels from a peer's `business_services`.
pub fn extract_human_capabilities(
    services: &[crate::continuity::wire::sync_frame::BusinessServiceInfoFrame],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |label: &str| {
        if !out.iter().any(|existing| existing == label) {
            out.push(label.to_string());
        }
    };
    for s in services {
        let name = s.service_name.as_str();
        if name.eq_ignore_ascii_case("universalClipboard") {
            push_unique("跨端剪贴板");
        } else if matches!(
            name,
            "miShareBasic" | "miLyraShare" | "miLyraShareTransfer" | "miOneHopShareBasic"
        ) {
            push_unique("小米互传");
        } else if name == "NotificationTrans" || name == "notifi_trans" {
            push_unique("通知流转");
        } else if name == "shared_channel" || name == "ringfind" {
            push_unique("响铃查找");
        }
    }
    out
}

/// Emits authenticated peer model/market/live-capability metadata learned during a
/// `TrustedDeviceInfoFrame` exchange over the helper pipe.
pub fn emit_xiaomi_service_device_metadata(
    device_id_or_did: &str,
    device: &crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame,
) {
    if !xiaomi_service_mode() {
        return;
    }
    let Some(device_id) = normalize_service_device_id(&device.device_id_short)
        .or_else(|| normalize_service_device_id(device_id_or_did))
    else {
        return;
    };
    let capabilities = extract_human_capabilities(&device.business_services);
    let payload = serde_json::json!({
        "device_id": device_id,
        "connected": true,
        "device_name": device.device_name.trim(),
        "model_name": device.model_name.trim(),
        "market_name": device.market_name.trim(),
        "screen_state": device.screen_state,
        "lyra_version": device.lyra_version.trim(),
        "ssid": device.ssid.trim(),
        "capabilities": capabilities,
    });
    let Ok(encoded) = serde_json::to_vec(&payload).map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
    else {
        return;
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{XIAOMI_SERVICE_ROUTE_PREFIX}{encoded}");
    let _ = stdout.flush();
    if !device.ip.trim().is_empty() && device.kcp_port > 0 {
        let endpoints_path = crate::daemon::default_data_directory()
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
            obj.insert("device_id".to_string(), serde_json::Value::String(device_id));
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
}

/// Emits an intentionally data-free connection-progress code to the frontend.
/// The code is validated both here and by the parent process; raw identifiers,
/// addresses, protocol frames, certificates, and clipboard contents cannot
/// enter this channel.
pub fn emit_xiaomi_service_diagnostic(code: &str) {
    if !xiaomi_service_mode() || !is_valid_xiaomi_service_diagnostic(code) {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{XIAOMI_SERVICE_DIAGNOSTIC_PREFIX}{code}");
    let _ = stdout.flush();
}

pub fn is_valid_xiaomi_service_diagnostic(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

/// Emits one authenticated remote clipboard event. Clipboard text is carried
/// only through the private helper pipe and is never written to diagnostics.
pub fn emit_xiaomi_clipboard_event(
    text: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    if !xiaomi_service_mode() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "kind": "text",
        "text": text,
        "source_device_id": source_device_id,
        "source_device_name": source_device_name,
        "source_device_type": source_device_type,
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{XIAOMI_SERVICE_EVENT_PREFIX}{encoded}")?;
    stdout.flush()?;
    Ok(())
}

/// Emits metadata for a file already received into the helper's private data
/// directory. File bytes never traverse stdout, which keeps the service line
/// protocol bounded even for the 64 MiB clipboard limit.
pub fn emit_xiaomi_clipboard_file_event(
    path: &Path,
    file_name: &str,
    mime_type: &str,
    source_device_id: &str,
    source_device_name: &str,
    source_device_type: &str,
) -> anyhow::Result<()> {
    if !xiaomi_service_mode() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "kind": "file",
        "path": path.to_string_lossy(),
        "file_name": file_name,
        "mime_type": mime_type,
        "source_device_id": source_device_id,
        "source_device_name": source_device_name,
        "source_device_type": source_device_type,
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{XIAOMI_SERVICE_EVENT_PREFIX}{encoded}")?;
    stdout.flush()?;
    Ok(())
}

/// Starts the helper's single stdin reader. The returned bus must be shared by
/// both inbound and outbound routes; multiple stdin readers would race and
/// steal commands from one another.
pub fn start_xiaomi_service_command_reader() -> Option<Arc<XiaomiServiceCommandBus>> {
    if !xiaomi_service_mode() {
        return None;
    }
    let commands = Arc::new(XiaomiServiceCommandBus::default());
    let publisher = Arc::clone(&commands);
    thread::Builder::new()
        .name("xiaomi-service-commands".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines().map_while(Result::ok) {
                if let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_COMMAND_PREFIX) {
                    let Ok(bytes) = URL_SAFE_NO_PAD.decode(encoded.as_bytes()) else {
                        continue;
                    };
                    let Ok(text) = String::from_utf8(bytes) else {
                        continue;
                    };
                    if !text.is_empty() {
                        publisher.publish(text);
                    }
                    continue;
                }
                if let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_FILE_COMMAND_PREFIX) {
                    let Ok(bytes) = URL_SAFE_NO_PAD.decode(encoded.as_bytes()) else {
                        continue;
                    };
                    let Ok(command) = serde_json::from_slice::<XiaomiFileCommandWire>(&bytes)
                    else {
                        continue;
                    };
                    if !command.path.is_empty()
                        && !command.file_name.is_empty()
                        && !command.mime_type.is_empty()
                    {
                        publisher.publish_file(command.path, command.file_name, command.mime_type);
                    }
                    continue;
                }
                if let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_FILES_COMMAND_PREFIX) {
                    let Ok(bytes) = URL_SAFE_NO_PAD.decode(encoded.as_bytes()) else {
                        continue;
                    };
                    let Ok(items) =
                        serde_json::from_slice::<Vec<XiaomiFileCommandWire>>(&bytes)
                    else {
                        continue;
                    };
                    let files: Vec<XiaomiClipboardFileItem> = items
                        .into_iter()
                        .filter(|command| {
                            !command.path.is_empty()
                                && !command.file_name.is_empty()
                                && !command.mime_type.is_empty()
                        })
                        .map(|command| XiaomiClipboardFileItem {
                            path: command.path,
                            file_name: command.file_name,
                            mime_type: command.mime_type,
                        })
                        .collect();
                    if !files.is_empty() {
                        publisher.publish_files(files);
                    }
                }
                if let Some(encoded) = line.strip_prefix(XIAOMI_SERVICE_RING_COMMAND_PREFIX) {
                    let Ok(bytes) = URL_SAFE_NO_PAD.decode(encoded.as_bytes()) else {
                        continue;
                    };
                    let Ok(cmd) = serde_json::from_slice::<XiaomiRingCommandWire>(&bytes) else {
                        continue;
                    };
                    publisher.publish_ringfind(cmd.target_device_id, cmd.start);
                }
            }
        })
        .context("start Xiaomi service command reader")
        .ok()?;
    Some(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_broadcast_and_late_subscribers_skip_stale_text() {
        let commands = XiaomiServiceCommandBus::default();
        let mut first = commands.subscribe();
        let mut second = commands.subscribe();
        commands.publish("one".to_owned());
        commands.publish("two".to_owned());
        assert_eq!(
            commands.commands_after(&mut first),
            vec![
                XiaomiClipboardCommand::Text("one".into()),
                XiaomiClipboardCommand::Text("two".into())
            ]
        );
        assert_eq!(
            commands.commands_after(&mut second),
            vec![
                XiaomiClipboardCommand::Text("one".into()),
                XiaomiClipboardCommand::Text("two".into())
            ]
        );

        commands.publish("stale".to_owned());
        let mut late = commands.subscribe();
        assert!(commands.commands_after(&mut late).is_empty());
        commands.publish("fresh".to_owned());
        assert_eq!(
            commands.commands_after(&mut late),
            vec![XiaomiClipboardCommand::Text("fresh".into())]
        );
    }

    #[test]
    fn tracker_remains_active_until_last_route_drops() {
        let tracker = Arc::new(XiaomiServiceConnectionTracker::default());
        let first = tracker.register_device("1234abcd");
        let second = tracker.register_device("1234ABCD");
        assert_eq!(tracker.active_routes(), 2);
        assert_eq!(tracker.active_devices(), 1);
        drop(first);
        assert_eq!(tracker.active_routes(), 1);
        assert_eq!(tracker.active_devices(), 1);
        drop(second);
        assert_eq!(tracker.active_routes(), 0);
        assert_eq!(tracker.active_devices(), 0);
    }

    #[test]
    fn tracker_rejects_noncanonical_discovery_identifiers() {
        let tracker = Arc::new(XiaomiServiceConnectionTracker::default());
        let route = tracker.register_device("private-long-device-id");
        assert_eq!(tracker.active_routes(), 1);
        assert_eq!(tracker.active_devices(), 0);
        drop(route);
    }

    #[test]
    fn tracker_distinguishes_inbound_and_outbound_routes_and_deduplicates_commands() {
        let tracker = Arc::new(XiaomiServiceConnectionTracker::default());
        let outbound = tracker.register_outbound_device("1234abcd");
        assert!(!tracker.has_inbound_route("1234ABCD"));
        assert!(tracker.has_outbound_route("1234ABCD"));

        let inbound = tracker.register_inbound_device("1234ABCD");
        assert!(tracker.has_inbound_route("1234abcd"));
        assert!(tracker.has_outbound_route("1234abcd"));
        assert_eq!(tracker.active_devices(), 1);
        assert_eq!(tracker.active_routes(), 2);

        assert!(tracker.claim_command_delivery("1234abcd", Some("peer-did-1"), 7));
        assert!(!tracker.claim_command_delivery("1234ABCD", Some("peer-did-2"), 7));
        assert!(!tracker.claim_command_delivery("87654321", Some("peer-did-1"), 7));
        assert!(tracker.claim_command_delivery("87654321", Some("peer-did-2"), 7));

        drop(inbound);
        assert!(!tracker.has_inbound_route("1234ABCD"));
        assert!(tracker.has_outbound_route("1234ABCD"));
        drop(outbound);
        assert!(!tracker.has_outbound_route("1234ABCD"));
    }

    #[test]
    fn remote_clipboard_fetch_guard_deduplicates_same_device_and_sequence() {
        let device_id = format!("test-peer-{}", uuid::Uuid::new_v4());
        assert!(claim_remote_clipboard_fetch(&device_id, 42));
        assert!(!claim_remote_clipboard_fetch(&device_id, 42));
        assert!(claim_remote_clipboard_fetch(&device_id, 43));
    }
}
