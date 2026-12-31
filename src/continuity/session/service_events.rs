//! 会话实例的事件与有界命令总线，不访问全局 Runtime。

use interconnect_core::sdk::util::lock_policy::LatchMutex;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

/// 后台服务向 `Runtime` 投递的强类型事件消息。
#[derive(Clone, Debug)]
pub enum XiaomiServiceMessage {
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
    /// 序号为 0 也可能是合法发布；无公告序号的历史拉取明确设为 false。
    pub sequence_known: bool,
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
/// 运行代次内待执行的业务路由计划，Topic 和 RPC 消息使用 SDK 会话邮箱。
pub enum XiaomiServiceCommand {
    StartRoutePlan {
        target_device_id: String,
        plan_id: String,
    },
}

/// 当前代次的有界业务指令队列，唯一消费者按入队顺序取出。满载时拒绝新命令。
#[derive(Default)]
pub struct XiaomiServiceCommandBus {
    buffer: LatchMutex<VecDeque<XiaomiServiceCommand>>,
    stop: ServiceStopToken,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl XiaomiServiceCommandBus {
    pub fn new(stop: ServiceStopToken) -> Self {
        Self::new_with_wake(stop, None)
    }

    pub fn new_with_wake(
        stop: ServiceStopToken,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            buffer: LatchMutex::new(VecDeque::new()),
            stop,
            wake,
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    pub fn has_pending(&self) -> bool {
        self.buffer.with(|buffer| !buffer.is_empty())
    }

    pub fn publish_command(&self, command: XiaomiServiceCommand) -> bool {
        let accepted = self.buffer.with(|buffer| {
            if self.is_stopped() || buffer.len() >= MAX_BUFFERED_SERVICE_COMMANDS {
                return false;
            }
            buffer.push_back(command);
            true
        });
        if accepted {
            if let Some(wake) = &self.wake {
                wake();
            }
        }
        accepted
    }

    pub fn take_commands(&self) -> Vec<XiaomiServiceCommand> {
        self.buffer.with(|buffer| buffer.drain(..).collect())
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
#[derive(Default)]
struct EventSinkInner {
    sender: LatchMutex<Option<std::sync::mpsc::SyncSender<XiaomiServiceMessage>>>,
    recent_fetches: LatchMutex<VecDeque<RecentRemoteClipboardFetch>>,
    wlan_count: Arc<std::sync::atomic::AtomicU64>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl ServiceEventSink {
    pub(crate) fn new(
        sender: std::sync::mpsc::SyncSender<XiaomiServiceMessage>,
        wlan_count: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self::new_with_wake(sender, wlan_count, None)
    }
    pub(crate) fn new_with_wake(
        sender: std::sync::mpsc::SyncSender<XiaomiServiceMessage>,
        wlan_count: Arc<std::sync::atomic::AtomicU64>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            inner: Arc::new(EventSinkInner {
                sender: LatchMutex::new(Some(sender)),
                recent_fetches: LatchMutex::new(VecDeque::new()),
                wlan_count,
                wake,
            }),
        }
    }
    pub(crate) fn close(&self) {
        self.inner.sender.with(|slot| {
            slot.take();
        });
        if let Some(wake) = &self.inner.wake {
            wake();
        }
    }
    fn emit_message(&self, message: XiaomiServiceMessage) -> anyhow::Result<()> {
        use std::sync::mpsc::TrySendError;
        let result = self.inner.sender.with(|slot| {
            let sender = slot.as_ref().ok_or_else(|| anyhow::anyhow!("业务事件代次已结束"))?;
            sender.try_send(message).map_err(|error| match error {
                TrySendError::Full(_) => anyhow::anyhow!("业务事件队列已满"),
                TrySendError::Disconnected(_) => anyhow::anyhow!("业务事件接收端已关闭"),
            })
        });
        if result.is_ok() {
            if let Some(wake) = &self.inner.wake {
                wake();
            }
        }
        result
    }
    pub(crate) fn mark_wlan_clipboard_delivery(&self) {
        if self.inner.sender.with(|slot| slot.is_some()) {
            self.inner.wlan_count.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// 在小米 120 秒冲突窗口内，对同一对端设备与 1 字节剪贴板 `sequence_id` 的并发入站/出站反向 Channel SDK 拉取做去重。
    pub fn claim_remote_clipboard_fetch(&self, device_id: &str, sequence_id: u8) -> bool {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return true;
        }
        self.inner.recent_fetches.with(|guard| {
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
        })
    }

    /// 协商或拉取失败后释放同代次去重记录，允许对端再次发布同一条目。
    pub(crate) fn release_remote_clipboard_fetch(&self, device_id: &str, sequence_id: u8) {
        self.inner.recent_fetches.with(|guard| {
            guard.retain(|entry| entry.device_id != device_id || entry.sequence_id != sequence_id);
        });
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
                sequence_known: true,
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        ))
    }

    /// 发送不含敏感数据的连接进度诊断码。
    pub fn emit_xiaomi_service_diagnostic(&self, code: &str) {
        if !is_valid_xiaomi_service_diagnostic(code) {
            return;
        }
        let _ = self.emit_message(XiaomiServiceMessage::Diagnostic(code.to_owned()));
    }

    /// 发送一条已认证的远端文本剪贴板事件。
    pub fn emit_sequenced_clipboard_event(&self, text: &str, source_device_id: &str,
        source_device_name: &str, source_device_type: &str, sequence: Option<u8>) -> anyhow::Result<()> {
        self.emit_message(XiaomiServiceMessage::Clipboard(
            XiaomiInboundClipboardEvent {
                kind: "text".to_owned(),
                text: text.to_owned(),
                path: String::new(),
                file_name: String::new(),
                mime_type: String::new(),
                sequence_id: sequence.unwrap_or(0),
                sequence_known: sequence.is_some(),
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        ))
    }

    /// 发送已接收落盘的远端剪贴板文件事件。
    pub fn emit_sequenced_clipboard_file_event(&self, path: &Path, file_name: &str, mime_type: &str,
        source_device_id: &str, source_device_name: &str, source_device_type: &str, sequence: Option<u8>) -> anyhow::Result<()> {
        // 文件已经落盘。调用方必须得知事件端口关闭，才能清理尚未移交的旧代次文件。
        self.emit_message(XiaomiServiceMessage::Clipboard(
            XiaomiInboundClipboardEvent {
                kind: "file".to_owned(),
                text: String::new(),
                path: path.to_string_lossy().into_owned(),
                file_name: file_name.to_owned(),
                mime_type: mime_type.to_owned(),
                sequence_id: sequence.unwrap_or(0),
                sequence_known: sequence.is_some(),
                source_device_id: source_device_id.to_owned(),
                source_device_name: source_device_name.to_owned(),
                source_device_type: source_device_type.to_owned(),
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            },
        ))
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
    fn saturated_service_ports_report_rejection_and_preserve_accepted_items() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let sink = ServiceEventSink::new(tx, Default::default());
        sink.emit_sequenced_clipboard_event("fixture first", "TEST", "", "", Some(1)).unwrap();
        assert!(sink.emit_sequenced_clipboard_event("fixture next", "TEST", "", "", Some(2)).is_err());
        assert!(matches!(rx.try_recv(), Ok(XiaomiServiceMessage::Clipboard(event)) if event.sequence_id == 1));
        sink.emit_sequenced_clipboard_event("fixture next", "TEST", "", "", Some(2)).unwrap();

        let stop = ServiceStopToken::default();
        let bus = XiaomiServiceCommandBus::new(stop.clone());
        let command = XiaomiServiceCommand::StartRoutePlan { target_device_id: "TEST".into(), plan_id: "fixture".into() };
        for _ in 0..MAX_BUFFERED_SERVICE_COMMANDS {
            assert!(bus.publish_command(command.clone()));
        }
        assert!(!bus.publish_command(command.clone()));
        assert_eq!(bus.take_commands(), vec![command.clone(); MAX_BUFFERED_SERVICE_COMMANDS]);
        stop.request_stop();
        assert!(!bus.publish_command(command));
    }

    #[test]
    fn closed_event_port_cannot_deliver_into_replacement_session() {
        let (tx_a, rx_a) = std::sync::mpsc::sync_channel(1);
        let (tx_b, rx_b) = std::sync::mpsc::sync_channel(1);
        let a = ServiceEventSink::new(
            tx_a,
            Default::default(),
        );
        let b = ServiceEventSink::new(
            tx_b,
            Default::default(),
        );
        let old = a.clone();
        a.close();
        old.emit_xiaomi_service_diagnostic("fixture_diagnostic");
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());
        b.emit_xiaomi_service_diagnostic("fixture_diagnostic");
        assert!(matches!(
            rx_b.try_recv(),
            Ok(XiaomiServiceMessage::Diagnostic(ref code)) if code == "fixture_diagnostic"
        ));
        assert!(old.claim_remote_clipboard_fetch("fixture", 1));
        assert!(!old.claim_remote_clipboard_fetch("fixture", 1));
        assert!(b.claim_remote_clipboard_fetch("fixture", 1));
    }

    #[test]
    fn service_ports_with_wake_notify_on_accept_and_close_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sink_wakes = Arc::new(AtomicUsize::new(0));
        let sw = Arc::clone(&sink_wakes);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let sink = ServiceEventSink::new_with_wake(
            tx,
            Default::default(),
            Some(Arc::new(move || {
                sw.fetch_add(1, Ordering::SeqCst);
            })),
        );
        sink.emit_sequenced_clipboard_event("fixture", "FEED0001", "", "", Some(1)).unwrap();
        assert_eq!(sink_wakes.load(Ordering::SeqCst), 1);
        // 满载拒收不应触发多余唤醒。
        assert!(sink.emit_sequenced_clipboard_event("fixture2", "FEED0001", "", "", Some(2)).is_err());
        assert_eq!(sink_wakes.load(Ordering::SeqCst), 1);
        let _ = rx.try_recv();
        sink.emit_sequenced_clipboard_event("fixture2", "FEED0001", "", "", Some(2)).unwrap();
        assert_eq!(sink_wakes.load(Ordering::SeqCst), 2);
        sink.close();
        assert_eq!(sink_wakes.load(Ordering::SeqCst), 3);

        let cmd_wakes = Arc::new(AtomicUsize::new(0));
        let cw = Arc::clone(&cmd_wakes);
        let stop = ServiceStopToken::default();
        let bus = XiaomiServiceCommandBus::new_with_wake(
            stop.clone(),
            Some(Arc::new(move || {
                cw.fetch_add(1, Ordering::SeqCst);
            })),
        );
        let command = XiaomiServiceCommand::StartRoutePlan {
            target_device_id: "FEED0001".into(),
            plan_id: "fixture".into(),
        };
        for _ in 0..MAX_BUFFERED_SERVICE_COMMANDS {
            assert!(bus.publish_command(command.clone()));
        }
        assert_eq!(cmd_wakes.load(Ordering::SeqCst), MAX_BUFFERED_SERVICE_COMMANDS);
        assert!(!bus.publish_command(command.clone()));
        assert_eq!(cmd_wakes.load(Ordering::SeqCst), MAX_BUFFERED_SERVICE_COMMANDS);
        assert!(bus.has_pending());
        assert_eq!(bus.take_commands().len(), MAX_BUFFERED_SERVICE_COMMANDS);
        assert!(!bus.has_pending());
        assert!(bus.publish_command(command));
        assert_eq!(cmd_wakes.load(Ordering::SeqCst), MAX_BUFFERED_SERVICE_COMMANDS + 1);
    }
}
