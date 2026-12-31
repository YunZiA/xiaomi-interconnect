//! 互传任务进度与本地文件路径。

use super::*;
use crate::application_api::AppError;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MiShareTransferView {
    pub transfer_id: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub is_complete: bool,
    pub phase: TransferPhase,
    /// 传输失败（记录保留，供用户查看原因或删除）。
    pub failed: bool,
    pub error: Option<AppError>,
    pub start_time_ms: i64,
    /// 当前传输速度（字节/秒）；0 表示暂无有效采样（未开始/已完成）。
    pub speed_bps: u64,
    pub is_inbound: bool,
    pub peer_device_name: String,
    pub transport_channel: String,
    pub time_label: String,
    pub file_path: Option<PathBuf>,
}

/// 互传与通知历史共用本地时间基准，兼容秒、毫秒、微秒和纳秒。无效时间不参与日期分组。
pub(crate) fn local_history_time(timestamp: i64) -> Option<chrono::DateTime<chrono::Local>> {
    let ms = crate::services::notify_trans::normalize_wire_timestamp_ms(timestamp)?;
    chrono::DateTime::from_timestamp_millis(ms).map(chrono::DateTime::from)
}

/// 将 Unix 时间戳格式化为本地时间文本，无效或非真实纪元值返回空串。
pub(crate) fn format_local_transfer_time(timestamp_ms: i64) -> String {
    use chrono::Datelike;
    let Some(local_dt) = local_history_time(timestamp_ms) else {
        return String::new();
    };
    let now: chrono::DateTime<chrono::Local> = chrono::Local::now();
    if local_dt.date_naive() == now.date_naive() {
        local_dt.format("%H:%M").to_string()
    } else if local_dt.year() == now.year() {
        local_dt.format("%m-%d %H:%M").to_string()
    } else {
        local_dt.format("%Y-%m-%d %H:%M").to_string()
    }
}

impl MiShareTransferView {
    #[allow(clippy::too_many_arguments)]
    fn build(
        transfer_id: String,
        raw_file_name: &str,
        explicit_local_path: Option<&str>,
        total_bytes: u64,
        transferred_bytes: u64,
        is_complete: bool,
        failed: bool,
        error: Option<AppError>,
        start_time_ms: i64,
        speed_bps: u64,
        is_inbound: bool,
        raw_peer_name: &str,
        transport_channel: String,
    ) -> Self {
        let file_name = if raw_file_name.is_empty() {
            "未命名文件".to_owned()
        } else {
            raw_file_name.to_owned()
        };
        // 本地路径由传输引擎提供，不通过同名文件猜测历史记录的指向。
        let file_path = explicit_local_path
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let peer_device_name = strip_owner_prefix(raw_peer_name.trim());
        let time_label = format_local_transfer_time(start_time_ms);
        Self {
            transfer_id,
            file_name,
            total_bytes,
            transferred_bytes,
            is_complete,
            phase: if is_complete {
                TransferPhase::Completed
            } else if failed {
                TransferPhase::Failed
            } else {
                TransferPhase::Connecting
            },
            failed,
            error,
            start_time_ms,
            speed_bps,
            is_inbound,
            peer_device_name,
            transport_channel: transport_channel.trim().to_owned(),
            time_label,
            file_path,
        }
    }

    /// 从强类型 [`TransferProgress`] 构造 MiShare 传输任务视图。
    pub fn from_transfer_progress(progress: &TransferProgress) -> Self {
        let is_inbound = progress.is_inbound.unwrap_or_else(|| {
            progress.transfer_id.starts_with("inbound") || progress.total_chunks == 100
        });
        let total_bytes = if progress.total_bytes >= 0 {
            progress.total_bytes as u64
        } else {
            1
        };
        let transferred_bytes = progress.transferred_bytes.max(0) as u64;
        let mut view = Self::build(
            progress.transfer_id.clone(),
            &progress.file_name,
            Some(progress.local_path.as_str()),
            total_bytes,
            transferred_bytes,
            progress.is_complete,
            progress.failed,
            if progress.rejected {
                Some(AppError::TransferRejected)
            } else if progress.phase
                == crate::services::file_transfer::engine::TransferPhase::Cancelled
            {
                Some(AppError::Cancelled)
            } else {
                progress
                    .failed
                    .then(|| AppError::Internal("transfer_failed".into()))
            },
            i64::try_from(progress.start_time_ms).unwrap_or(0),
            progress.speed_bps.max(0) as u64,
            is_inbound,
            &progress.peer_device_name,
            progress.transport_channel.clone(),
        );
        view.phase = progress.phase.into();
        view
    }

    #[cfg(test)]
    pub fn from_json(val: &Value) -> Self {
        let transfer_id = val
            .get("transfer_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let file_name = val
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or("未命名文件");
        let total_chunks = val.get("total_chunks").and_then(Value::as_i64).unwrap_or(0);
        let is_inbound = val
            .get("is_inbound")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| transfer_id.starts_with("inbound") || total_chunks == 100);
        Self::build(
            transfer_id,
            file_name,
            val.get("local_path").and_then(Value::as_str),
            val.get("total_bytes").and_then(Value::as_u64).unwrap_or(1),
            val.get("transferred_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            val.get("is_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            val.get("failed").and_then(Value::as_bool).unwrap_or(false),
            val.get("rejected")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .then_some(AppError::TransferRejected),
            val.get("start_time_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            val.get("speed_bps")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64,
            is_inbound,
            val.get("peer_device_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            val.get("transport_channel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    }

    pub fn pct(&self) -> u32 {
        if self.is_complete {
            100
        } else if self.total_bytes == 0 {
            0
        } else {
            ((self.transferred_bytes as f64 / self.total_bytes as f64) * 100.0)
                .round()
                .clamp(0.0, 99.0) as u32
        }
    }

    pub fn phase_label(&self) -> &'static str {
        match self.phase {
            TransferPhase::Connecting => crate::i18n::tr("正在连接", "Connecting"),
            TransferPhase::Preparing => crate::i18n::tr("正在校验文件", "Preparing file"),
            TransferPhase::AwaitingAcceptance => {
                crate::i18n::tr("等待接收确认", "Waiting for acceptance")
            }
            TransferPhase::Transferring => crate::i18n::tr("正在传输", "Transferring"),
            TransferPhase::AwaitingConfirmation => {
                crate::i18n::tr("等待完成确认", "Confirming completion")
            }
            TransferPhase::Completed => crate::i18n::tr("已完成", "Completed"),
            TransferPhase::Failed if self.error == Some(AppError::TransferRejected) => {
                crate::i18n::tr("对端已拒绝接收", "Declined by peer")
            }
            TransferPhase::Failed => crate::i18n::tr("传输失败", "Failed"),
            TransferPhase::Cancelled => crate::i18n::tr("已取消", "Cancelled"),
            TransferPhase::OutcomeUnknown => crate::i18n::tr("远端结果未知", "Status unknown"),
        }
    }

    /// 传输速度文案（如 `8.4 MB/s`）；没有有效采样时返回空串。
    pub fn format_speed(bytes_per_second: u64) -> String {
        if bytes_per_second == 0 {
            String::new()
        } else {
            format!("{}/s", format_bytes(bytes_per_second))
        }
    }

    pub fn format_bytes(bytes: u64) -> String {
        format_bytes(bytes)
    }
}

#[cfg(test)]
mod timestamp_format_tests {
    use super::format_local_transfer_time;
    use chrono::TimeZone;

    #[test]
    fn formats_millisecond_microsecond_and_cross_year_timestamps() {
        assert_eq!(format_local_transfer_time(0), "");
        assert_eq!(format_local_transfer_time(-5), "");
        assert_eq!(format_local_transfer_time(1_209_600_000), "");

        let old_dt = chrono::Local
            .with_ymd_and_hms(2024, 3, 15, 9, 5, 0)
            .single()
            .unwrap();
        let old_ms = old_dt.timestamp_millis();
        assert_eq!(format_local_transfer_time(old_ms), "2024-03-15 09:05");
        // 微秒输入应先归一化后再格式化为相同结果。
        assert_eq!(
            format_local_transfer_time(old_ms * 1_000),
            "2024-03-15 09:05"
        );
    }
}
