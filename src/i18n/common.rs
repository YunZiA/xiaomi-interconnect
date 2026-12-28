//! 通用应用品牌名、基础操作按钮与时间格式化文案。

use super::{current_locale, tr, Locale};

/// 应用显示名称。
pub fn app_name() -> &'static str {
    tr("小米互联", "Xiaomi Interconnect")
}

/// 开发挂载模式窗口标题。
pub fn app_name_dev() -> &'static str {
    tr("小米互联 [DEV]", "Xiaomi Interconnect [DEV]")
}

/// 剪贴板历史保留时长文案（按秒数映射）。
pub fn retention_label(seconds: i32) -> &'static str {
    match seconds {
        3600 => tr("1 小时", "1 Hour"),
        43200 => tr("12 小时", "12 Hours"),
        86400 => tr("24 小时", "24 Hours"),
        604800 => tr("7 天", "7 Days"),
        2592000 => tr("30 天", "30 Days"),
        _ => tr("12 小时", "12 Hours"),
    }
}

/// 剪贴板条目的相对时间文案。
pub fn relative_time(diff_secs: i64) -> String {
    match current_locale() {
        Locale::ZhCn => {
            if diff_secs < 60 {
                "刚刚".to_owned()
            } else if diff_secs < 3600 {
                format!("{} 分钟前", diff_secs / 60)
            } else if diff_secs < 86400 {
                format!("{} 小时前", diff_secs / 3600)
            } else {
                format!("{} 天前", diff_secs / 86400)
            }
        }
        Locale::EnUs => {
            if diff_secs < 60 {
                "Just now".to_owned()
            } else if diff_secs < 3600 {
                format!("{} min ago", diff_secs / 60)
            } else if diff_secs < 86400 {
                let hours = diff_secs / 3600;
                if hours == 1 {
                    "1 hr ago".to_owned()
                } else {
                    format!("{hours} hrs ago")
                }
            } else {
                let days = diff_secs / 86400;
                if days == 1 {
                    "1 day ago".to_owned()
                } else {
                    format!("{days} days ago")
                }
            }
        }
    }
}
