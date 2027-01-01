//! 通用应用品牌名、基础操作按钮与时间格式化文案。

/// 应用显示名称。
pub fn app_name() -> &'static str {
    tr!(brand::app)
}

/// 开发挂载模式窗口标题。
pub fn app_name_dev() -> &'static str {
    tr!(common::xiaomi_interconnect_dev)
}

/// 剪贴板历史保留时长文案（按秒数映射）。
pub fn retention_label(seconds: i32) -> &'static str {
    match seconds {
        3600 => tr!(common::retention_1_hour),
        43200 => tr!(common::retention_12_hours),
        86400 => tr!(common::retention_24_hours),
        604800 => tr!(common::retention_7_days),
        2592000 => tr!(common::retention_30_days),
        _ => tr!(common::retention_12_hours),
    }
}

/// 剪贴板条目的相对时间文案。
pub fn relative_time(diff_secs: i64) -> String {
    match diff_secs {
        ..60 => tr!(time::just_now).to_owned(),
        60..3600 => tr!(time::minutes_ago, diff_secs / 60),
        3600..7200 => tr!(time::one_hour_ago).to_owned(),
        7200..86400 => tr!(time::hours_ago, diff_secs / 3600),
        86400..172800 => tr!(time::one_day_ago).to_owned(),
        _ => tr!(time::days_ago, diff_secs / 86400),
    }
}
