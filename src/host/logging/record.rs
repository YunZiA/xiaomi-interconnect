//! 统一的落盘与分享边界。只保留静态调用点、类型化阶段及允许的数值，不格式化任意 Debug 字段。
use super::{trace::Step, Trace};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    hash::{BuildHasher, RandomState},
    sync::LazyLock,
};
use tracing::{
    field::{Field, Visit},
    Event,
};

mod kcp;

static SITES: &[(&str, u32, &str)] = include!(concat!(env!("OUT_DIR"), "/log_sites.rs"));
const OTHER: &str = "外部组件事件";
const PANIC: &str = "Rust panic";
const LOSS: &str = "日志写入丢失";
const STACK_LIMIT: usize = 32;

tokio::task_local! {
    static TRANSFER_LINK: u64;
}

fn business_link(value: &str) -> u64 {
    static RANDOM: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    RANDOM.hash_one(value)
}

/// 在拥有本次互传流的同步工作线程上关联业务记录。只传递进程内散列，不向 SDK 提供业务标识。
pub(crate) fn with_transfer_link<T>(id: &str, work: impl FnOnce() -> T) -> T {
    TRANSFER_LINK.sync_scope(business_link(id), work)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Role {
    App,
    Ui,
    Confirm,
    Mirror,
}

impl Role {
    pub(super) fn file(self) -> &'static str {
        match self {
            Self::App => "app.log",
            Self::Ui => "ui.log",
            Self::Confirm => "confirm.log",
            Self::Mirror => "mirror.log",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::App => crate::i18n::tr("后台", "Daemon"),
            Self::Ui => crate::i18n::tr("界面", "UI"),
            Self::Confirm => crate::i18n::tr("确认", "Confirm"),
            Self::Mirror => crate::i18n::tr("投屏", "Mirror"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Level {
    #[default]
    Auto,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub(crate) const ALL: [Self; 6] = [
        Self::Auto,
        Self::Error,
        Self::Warn,
        Self::Info,
        Self::Debug,
        Self::Trace,
    ];
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => crate::i18n::tr("自动", "Auto"),
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<super::Reason>,
    /// 纯整数协议状态码或屏幕配置码（不含任何字符串或设备标识）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) elapsed_ms: Option<u64>,
    /// 进程内随机化的业务关联号，不能跨重启跟踪设备。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) link: Option<u64>,
    /// 仅 KCP 性能事件占用这组计数器的存储，旧记录缺省时不补零。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kcp: Option<Box<kcp::KcpMetrics>>,
}

impl Visit for Metrics {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "code" {
            self.code = super::Reason::from_code(value);
        } else {
            self.record_debug(field, &value);
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "status" | "wire_status" | "result" | "result_code" | "configuration" => {
                self.status = i64::try_from(value).ok();
            }
            "count" | "attempt" | "attempts" | "retries" => self.count = Some(value),
            "bytes" | "size_bytes" => self.bytes = Some(value),
            "elapsed_ms" | "duration_ms" => self.elapsed_ms = Some(value),
            _ => self.record_kcp_counter(field, value),
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if value.is_finite() && value >= 0.0 {
            self.record_kcp_sample(field, value);
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        match field.name() {
            "status" | "wire_status" | "result" | "result_code" | "configuration" => {
                self.status = Some(value);
            }
            "count" | "attempt" | "attempts" | "retries" => {
                self.count = u64::try_from(value).ok();
            }
            "bytes" | "size_bytes" => {
                self.bytes = u64::try_from(value).ok();
            }
            "elapsed_ms" | "duration_ms" => {
                self.elapsed_ms = u64::try_from(value).ok();
            }
            _ => self.record_debug(field, &value),
        }
    }
    fn record_u128(&mut self, field: &Field, value: u128) {
        match field.name() {
            "status" | "wire_status" | "result" | "result_code" | "configuration" => {
                self.status = i64::try_from(value).ok();
            }
            "count" | "attempt" | "attempts" | "retries" => {
                self.count = Some(u64::try_from(value).unwrap_or(u64::MAX));
            }
            "bytes" | "size_bytes" => {
                self.bytes = Some(u64::try_from(value).unwrap_or(u64::MAX));
            }
            "elapsed_ms" | "duration_ms" => {
                self.elapsed_ms = Some(u64::try_from(value).unwrap_or(u64::MAX));
            }
            _ => self.record_debug(field, &value),
        }
    }
    fn record_i128(&mut self, field: &Field, value: i128) {
        match field.name() {
            "status" | "wire_status" | "result" | "result_code" | "configuration" => {
                self.status = i64::try_from(value).ok();
            }
            "count" | "attempt" | "attempts" | "retries" => {
                self.count = u64::try_from(value).ok();
            }
            "bytes" | "size_bytes" => {
                self.bytes = u64::try_from(value).ok();
            }
            "elapsed_ms" | "duration_ms" => {
                self.elapsed_ms = u64::try_from(value).ok();
            }
            _ => self.record_debug(field, &value),
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if matches!(
            field.name(),
            "tid" | "task_id" | "transfer_id" | "session_id" | "prompt_id"
        ) {
            self.link = Some(business_link(format!("{value:?}").trim_matches('"')));
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) time_ms: u64,
    pub(crate) role: Role,
    pub(crate) level: Level,
    pub(crate) file: String,
    pub(crate) line: u32,
    pub(crate) message: String,
    pub(crate) trace: Option<Trace>,
    pub(crate) step: Option<Step>,
    pub(crate) metrics: Metrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stack: Vec<String>,
}

fn location(file: &str) -> &str {
    if let Some((_, relative)) = file.rsplit_once("interconnect-sdk/crates/") {
        &file[file.len() - relative.len() - "interconnect-sdk/crates/".len()..]
    } else {
        file.strip_prefix(concat!(env!("CARGO_MANIFEST_DIR"), "/"))
            .unwrap_or(file)
    }
}

fn site(file: &str, line: u32) -> Option<&'static str> {
    SITES
        .binary_search_by(|(f, n, _)| (*f, *n).cmp(&(file, line)))
        .ok()
        .map(|i| SITES[i].2)
}

fn frame_allowed(frame: &str) -> bool {
    frame.len() <= 240
        && !frame.contains(['/', '\\', '@', '='])
        && [
            "xiaomi_interconnect::",
            "interconnect_",
            "std::",
            "core::",
            "tokio::",
            "gpui::",
            "alloc::",
            "rust_begin_unwind",
        ]
        .iter()
        .any(|prefix| frame.starts_with(prefix))
        && frame
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_:<> {}$.,-".contains(c))
}

impl Record {
    fn base(role: Role, level: Level, message: &str) -> Self {
        Self {
            time_ms: crate::host::clock::unix_ms(),
            role,
            level,
            message: message.into(),
            trace: Trace::current(),
            step: Step::current(),
            metrics: Metrics::default(),
            file: String::new(),
            line: 0,
            stack: Vec::new(),
        }
    }

    pub(super) fn event(role: Role, event: &Event<'_>) -> Self {
        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::TRACE => Level::Trace,
        };
        let mut row = Self::base(role, level, OTHER);
        let path = meta.file().unwrap_or_default().replace('\\', "/");
        let file = location(&path);
        let line = meta.line().unwrap_or_default();
        if let Some(message) = site(file, line) {
            row.file = file.to_owned();
            row.line = line;
            row.message = message.into();
            event.record(&mut row.metrics);
            if row.metrics.kcp.as_ref().is_some_and(|kcp| kcp.kcp_file_id.is_some()) {
                row.metrics.link = TRANSFER_LINK.try_with(|id| *id).ok().or(row.metrics.link);
            }
        }
        row
    }

    pub(super) fn panic(role: Role, line: u32, stack: &str) -> Self {
        let mut row = Self::base(role, Level::Error, PANIC);
        row.line = line;
        row.stack = stack
            .lines()
            .filter_map(|s| {
                let (number, symbol) = s.trim().split_once(": ")?;
                number.trim().parse::<usize>().ok()?;
                let name = symbol.trim().trim_start_matches('<');
                frame_allowed(name).then(|| name.to_owned())
            })
            .take(STACK_LIMIT)
            .collect();
        row
    }

    pub(super) fn loss(role: Role, count: u64) -> Self {
        let mut row = Self::base(role, Level::Warn, LOSS);
        row.metrics.count = Some(count);
        row
    }

    /// 旧版自由文本及损坏记录不能直接回显或转发。跨版本仅信任仍在当前静态目录中的文案。
    pub(super) fn checked(bytes: &[u8]) -> Option<Self> {
        let row: Self = serde_json::from_slice(bytes).ok()?;
        let valid = if row.file.is_empty() {
            matches!(row.message.as_str(), OTHER | PANIC | LOSS)
        } else {
            site(&row.file, row.line) == Some(&row.message)
                || SITES
                    .iter()
                    .any(|(file, _, msg)| *file == row.file && *msg == row.message)
        };
        (valid
            && row.level != Level::Auto
            && row.stack.len() <= STACK_LIMIT
            && row.stack.iter().all(|s| frame_allowed(s)))
        .then_some(row)
    }

    pub(crate) fn business(&self) -> &'static str {
        use super::Operation::*;
        if let Some(trace) = self.trace {
            match trace.operation {
                Account | Login | Logout => return "账号",
                Device | Discovery => return "设备",
                Clipboard => return "剪贴板",
                Transfer | SendFiles | Confirm => return "互传",
                Mirror | Cast => return "投屏",
                RemoteFile => return "文件",
                Notification => return "通知",
                Ring => return "响铃",
                Hotspot => return "热点",
                Cloud => return "云服务",
                Updater => return "更新",
                Settings | System => return "系统",
                ReadDomain => {}
            }
        }
        if self.metrics.link.is_some() && self.metrics.kcp.is_some() {
            return "互传";
        }
        for (part, label) in [
            ("updater", "更新"),
            ("mishare", "互传"),
            ("file_transfer", "互传"),
            ("clipboard", "剪贴板"),
            ("mirror", "投屏"),
            ("remote_file", "文件"),
            ("ringfind", "响铃"),
            ("hotspot", "热点"),
            ("notif", "通知"),
            ("micloud", "云服务"),
            ("account", "账号"),
            ("device", "设备"),
            ("discovery", "设备"),
            ("ble", "蓝牙"),
            ("p2p", "P2P"),
            ("interconnect-sdk", "SDK"),
        ] {
            if self.file.contains(part) {
                return label;
            }
        }
        "系统"
    }
}
