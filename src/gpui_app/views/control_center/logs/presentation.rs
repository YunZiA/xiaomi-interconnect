//! 展示和搜索使用同一份脱敏文本。聚合只统计当前筛选范围内已经结束的阶段。
use super::{layout::business_label, LogPanel};
use crate::application_api::{LogLevel, LogRecord, LogRole, LogStage};
use crate::i18n::{current_locale, tr, Locale};
use std::fmt::Write;

pub(super) struct Line {
    pub(super) business: &'static str,
    pub(super) role: LogRole,
    pub(super) level: LogLevel,
    pub(super) title: String,
    pub(super) detail: String,
    pub(super) full: String,
    pub(super) trace_id: Option<u128>,
    search: String,
    duration: Option<u64>,
    fallback: bool,
    failed: bool,
}

impl Line {
    pub(super) fn new(row: LogRecord) -> Self {
        let timestamp = chrono::DateTime::from_timestamp_millis(row.time_ms as i64)
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M:%S%.3f")
                    .to_string()
            })
            .unwrap_or_default();
        let mut title = row.message.clone();
        let mut detail = format!(
            "{timestamp}  {}  {}",
            row.role.label(),
            business_label(row.business())
        );
        if let Some(trace) = row.trace {
            let _ = write!(detail, "  #{:08x}", trace.trace_id >> 96);
            if row.step.is_some() {
                let command = trace
                    .command
                    .map(|c| format!("{c:?}"))
                    .unwrap_or_else(|| format!("{:?}", trace.operation));
                title = format!("{command}  {title}");
            }
        }
        if let Some(step) = row.step {
            let label = match step.stage {
                LogStage::Client => tr("客户端", "Client"),
                LogStage::Server => tr("服务端", "Server"),
                LogStage::BatchItem => tr("单文件", "File"),
                LogStage::Wlan => "WLAN",
                LogStage::Express => "Express",
                LogStage::Ble => tr("蓝牙", "BLE"),
                LogStage::P2p => "P2P",
                LogStage::Connect => tr("连接", "Connect"),
                LogStage::Fallback => tr("回退", "Fallback"),
                LogStage::Publish => tr("发布入队", "Publish"),
            };
            let _ = write!(title, "  {label}");
            if let Some(route) = step.route {
                let _ = write!(title, "  {}", route.label());
            }
            if let Some(ms) = step.elapsed_ms {
                let _ = write!(title, "  {ms} ms");
            }
            if let Some(reason) = step.reason {
                let _ = write!(title, "  {reason:?}");
            }
        }
        if row.step.and_then(|s| s.elapsed_ms).is_none() {
            if let Some(ms) = row.metrics.elapsed_ms {
                let _ = write!(title, "  {ms} ms");
            }
        }
        if let Some(count) = row.metrics.count {
            let _ = write!(title, "  {count}");
        }
        if let Some(code) = row.metrics.code {
            let _ = write!(title, "  {code:?}");
        }
        if let Some(status) = row.metrics.status {
            let _ = write!(title, "  status={status}");
        }
        if let Some(kcp) = row.metrics.kcp.as_deref() {
            if let Some(file_id) = kcp.kcp_file_id {
                let _ = write!(detail, "  {} {file_id}", tr("文件", "File"));
            }
            if let Some(ms) = kcp.stream_elapsed_ms {
                let _ = write!(title, "  +{:.1} s", ms as f64 / 1_000.0);
            }
            if let Some(rate) = kcp.throughput_mb_s {
                let _ = write!(title, "  {rate:.2} MiB/s");
            }
            if let Some(pct) = kcp.quota_pct {
                let _ = write!(title, "  {} {pct}%", tr("配额", "Quota"));
            }
            if let Some(retransmits) = kcp.retransmits {
                let _ = match current_locale() {
                    Locale::ZhCn => write!(title, "  重传 {retransmits} 段"),
                    Locale::EnUs => write!(title, "  Retransmissions: {retransmits}"),
                };
            }
        }
        let mut full = format!("{} {detail}\n{title}", row.level.label());
        if !row.file.is_empty() || row.line != 0 {
            let _ = write!(full, "\n{}:{}", row.file, row.line);
        }
        if let Some(trace) = row.trace {
            if let Some(command) = trace.command {
                let _ = write!(full, "\ncommand={command:?}");
            }
            let _ = write!(
                full,
                "\noperation={:?} trace_id={:032x} session_id={:032x}",
                trace.operation, trace.trace_id, trace.session_id
            );
        }
        if let Some(bytes) = row.metrics.bytes {
            let _ = write!(full, " bytes={bytes}");
        }
        if let Some(ms) = row.metrics.elapsed_ms {
            let _ = write!(full, " elapsed_ms={ms}");
        }
        if let Some(link) = row.metrics.link {
            let _ = write!(full, " link={link:016x}");
        }
        if let Some(kcp) = row.metrics.kcp.as_deref() {
            for (name, value) in kcp.samples() {
                let _ = write!(full, " {name}={value:.3}");
            }
            for (name, value) in kcp.counters() {
                let _ = write!(full, " {name}={value}");
            }
        }
        for frame in &row.stack {
            let _ = write!(full, "\n{frame}");
        }
        Self {
            business: row.business(),
            role: row.role,
            level: row.level,
            title,
            detail,
            search: full.to_lowercase(),
            full,
            trace_id: row.trace.map(|t| t.trace_id),
            duration: row
                .step
                .and_then(|step| step.elapsed_ms)
                .or(row.metrics.elapsed_ms),
            fallback: row.step.is_some_and(|s| s.stage == LogStage::Fallback),
            failed: row
                .step
                .is_some_and(|s| s.elapsed_ms.is_some() && s.reason.is_some()),
        }
    }
}

impl LogPanel {
    pub(super) fn matching(&self, query: &str) -> Vec<&Line> {
        let query = query.trim().trim_start_matches('#').to_lowercase();
        self.lines
            .iter()
            .filter(|line| {
                self.business.is_none_or(|b| b == line.business)
                    && self.role.is_none_or(|r| r == line.role)
                    && (self.severity == LogLevel::Auto || self.severity == line.level)
                    && (query.is_empty() || line.search.contains(&query))
            })
            .collect()
    }

    pub(super) fn stats(&self, lines: &[&Line]) -> String {
        if self.failed {
            return tr(
                "读取日志失败，请检查数据目录权限",
                "Failed to read logs; check data directory permissions",
            )
            .into();
        }
        if self.loading {
            return tr("正在读取日志…", "Loading logs…").into();
        }
        let errors = lines
            .iter()
            .filter(|line| line.level == LogLevel::Error)
            .count();
        let fallback = lines.iter().filter(|line| line.fallback).count();
        let failed = lines.iter().filter(|line| line.failed).count();
        let mut summary = match current_locale() {
            Locale::ZhCn => format!(
                "近期 {} 条   错误 {errors}   阶段失败 {failed}   回退 {fallback}",
                lines.len()
            ),
            Locale::EnUs => format!(
                "Recent {}   Errors {errors}   Failed steps {failed}   Fallbacks {fallback}",
                lines.len()
            ),
        };
        let durations: Vec<_> = lines.iter().filter_map(|l| l.duration).collect();
        if !durations.is_empty() {
            let mean = durations.iter().map(|v| *v as u128).sum::<u128>() / durations.len() as u128;
            match current_locale() {
                Locale::ZhCn => {
                    let _ = write!(summary, "   平均 {mean} ms");
                }
                Locale::EnUs => {
                    let _ = write!(summary, "   Avg {mean} ms");
                }
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_title_renders_metrics_elapsed_ms_without_duplicating_step_elapsed_ms() {
        let row_without_step: LogRecord = serde_json::from_str(
            r#"{
                "time_ms": 1700000000000,
                "role": "App",
                "level": "INFO",
                "file": "src/daemon/supervisor.rs",
                "line": 108,
                "message": "超时回收测试",
                "trace": null,
                "step": null,
                "metrics": { "elapsed_ms": 135 }
            }"#,
        )
        .unwrap();
        let line = Line::new(row_without_step);
        assert!(
            line.title.contains("  135 ms"),
            "标题应包含 metrics.elapsed_ms: {}",
            line.title
        );
        assert_eq!(line.duration, Some(135));

        let row_with_step_elapsed: LogRecord = serde_json::from_str(
            r#"{
                "time_ms": 1700000000000,
                "role": "App",
                "level": "INFO",
                "file": "src/daemon/supervisor.rs",
                "line": 108,
                "message": "阶段耗时测试",
                "trace": null,
                "step": { "stage": "Wlan", "elapsed_ms": 42, "reason": null },
                "metrics": { "elapsed_ms": 135 }
            }"#,
        )
        .unwrap();
        let line_with_step = Line::new(row_with_step_elapsed);
        assert!(
            line_with_step.title.contains("  42 ms"),
            "标题应包含 step.elapsed_ms: {}",
            line_with_step.title
        );
        assert!(
            !line_with_step.title.contains("135 ms"),
            "存在 step.elapsed_ms 时标题不应重复拼接 metrics.elapsed_ms: {}",
            line_with_step.title
        );
        assert_eq!(line_with_step.duration, Some(42));
    }
}
