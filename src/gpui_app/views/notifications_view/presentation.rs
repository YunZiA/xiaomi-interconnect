//! 通知历史只在展示时拆分标题、归并日期，搜索和复制始终使用原文。

use crate::application_api::{local_history_time, NotificationHistoryView};
use crate::i18n::{current_locale, tr, Locale};
use chrono::{Datelike, NaiveDate};

/// 每条历史仍占一个虚拟列表项。日期标题属于组内第一项，续页不会改变之前各项的索引。
pub(super) struct NotificationRow<'a> {
    pub item: &'a NotificationHistoryView,
    /// 无有效时间戳时为 `None`，不展示推测的日历日期。
    pub day: Option<NaiveDate>,
    pub day_heading: Option<String>,
    pub last_in_day: bool,
    pub title: &'a str,
    pub message_count: Option<String>,
    pub app_tag: Option<&'a str>,
    pub device_label: Option<&'a str>,
    pub time_label: String,
    pub badge_char: char,
}

impl<'a> NotificationRow<'a> {
    /// 只检查可见记录及其相邻项。时间缺失的旧记录保留原标签，不推断日期。
    pub(super) fn new(
        items: &'a [NotificationHistoryView],
        idx: usize,
        today: NaiveDate,
        show_device_name: bool,
    ) -> Self {
        let item = &items[idx];
        let local = local_history_time(item.timestamp_ms);
        let day = local.map(|dt| dt.date_naive());
        let same_day = |other: &NotificationHistoryView| {
            local_history_time(other.timestamp_ms).map(|dt| dt.date_naive()) == day
        };
        let first = idx == 0 || !same_day(&items[idx - 1]);
        let last_in_day = !items.get(idx + 1).is_some_and(same_day);
        let time_label = match local {
            Some(dt) => dt.format("%H:%M").to_string(),
            None if item.time_label.trim().is_empty() => tr("刚刚", "Just now").into(),
            None => item.time_label.trim().into(),
        };
        let raw = item.title.trim();
        let (title, message_count) =
            split_message_count(raw).map_or((raw, None), |(title, count)| (title, Some(count)));
        let app = if !item.package_name.is_empty() && !item.app_label.trim().is_empty() {
            crate::host::notify::app_display_name(&item.package_name)
        } else {
            item.app_label.trim()
        };
        let device = if item.device_name.trim().is_empty() {
            ""
        } else {
            item.localized_device_name()
        };
        Self {
            item,
            day,
            day_heading: first.then(|| day_label(day, today)),
            last_in_day,
            title,
            message_count,
            app_tag: (item.app_icon_path.is_none()
                && !app.is_empty()
                && !app.eq_ignore_ascii_case(title))
            .then_some(app),
            device_label: (show_device_name && !device.is_empty()).then_some(device),
            time_label,
            badge_char: app.chars().chain(title.chars()).next().unwrap_or(
                match current_locale() {
                    Locale::ZhCn => '通',
                    Locale::EnUs => 'N',
                },
            ),
        }
    }

    pub(super) fn copy_text(&self) -> &str {
        if self.item.content.is_empty() {
            &self.item.title
        } else {
            &self.item.content
        }
    }
}

fn day_label(day: Option<NaiveDate>, today: NaiveDate) -> String {
    match day {
        None => tr("其他通知", "Other").into(),
        Some(day) if day == today => tr("今天", "Today").into(),
        Some(day) if Some(day) == today.pred_opt() => tr("昨天", "Yesterday").into(),
        Some(day) if day.year() == today.year() => match current_locale() {
            Locale::ZhCn => day.format("%-m月%-d日").to_string(),
            Locale::EnUs => day.format("%b %-d").to_string(),
        },
        Some(day) => match current_locale() {
            Locale::ZhCn => day.format("%Y年%-m月%-d日").to_string(),
            Locale::EnUs => day.format("%b %-d, %Y").to_string(),
        },
    }
}

/// 仅提取末尾成对括号中的明确计数，保留会话名里的括号、数字和其他说明。
fn split_message_count(raw: &str) -> Option<(&str, String)> {
    let (title, suffix) = raw
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once('('))
        .or_else(|| raw.strip_suffix('）')?.rsplit_once('（'))?;
    let title = title.trim_end();
    let (digits, more) = suffix.trim().split_once('条')?;
    let digits = digits.trim();
    if title.is_empty()
        || !(1..=9).contains(&digits.len())
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let count = match more.trim() {
        "新消息" => digits.to_string(),
        "以上新消息" => format!("{digits}+"),
        _ => return None,
    };
    Some((title, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn example() -> NotificationHistoryView {
        let mut item = NotificationHistoryView::from_json(&serde_json::json!({
            "title": "示例群聊(3条新消息)", "content": "示例消息", "device_name": "示例设备",
        }));
        item.app_label = "示例聊天".into();
        item.time_label = "20:22".into();
        item
    }

    fn row(item: &NotificationHistoryView) -> NotificationRow<'_> {
        NotificationRow::new(std::slice::from_ref(item), 0, NaiveDate::default(), true)
    }

    #[test]
    fn preserves_distinct_app_and_device_but_omits_redundant_labels() {
        let mut item = example();
        let meta = row(&item);
        assert_eq!(meta.title, "示例群聊");
        assert_eq!(meta.message_count.as_deref(), Some("3"));
        assert_eq!(meta.app_tag, Some("示例聊天"));
        assert_eq!(meta.device_label, Some("示例设备"));
        assert_eq!(meta.time_label, "20:22");
        assert_eq!(meta.badge_char, '示');
        assert_eq!(meta.copy_text(), "示例消息");
        item.app_icon_path = Some("example-icon.png".into());
        assert_eq!(row(&item).app_tag, None);
        assert_eq!(row(&item).copy_text(), "示例消息");
        item.app_icon_path = None;
        item.app_label = " ExampleApp ".into();
        item.title = "exampleapp".into();
        assert_eq!(row(&item).app_tag, None);
    }

    #[test]
    fn missing_content_copies_original_title_including_count() {
        let mut item = example();
        item.title = "项目组（第 2 组） （100 条以上新消息）".into();
        item.content.clear();
        item.time_label.clear();
        item.device_name = "  ".into();
        item.app_label.clear();
        let meta = row(&item);
        assert_eq!(meta.title, "项目组（第 2 组）");
        assert_eq!(meta.message_count.as_deref(), Some("100+"));
        assert_eq!(meta.copy_text(), item.title);
        assert_eq!(meta.badge_char, '项');
        assert_eq!(meta.app_tag, None);
        assert_eq!(meta.device_label, None);
        assert_eq!(meta.time_label, "刚刚");
        assert_eq!(meta.day_heading.as_deref(), Some("其他通知"));
    }

    #[test]
    fn leaves_ambiguous_or_incomplete_titles_intact() {
        for title in [
            "(2条新消息)",
            "群聊 (2条新消息) 通知",
            "群聊 (2条新消息）",
            "提醒（两条新消息）",
            "提醒（2025）",
            "提醒（条新消息）",
        ] {
            assert_eq!(split_message_count(title), None);
        }
    }

    #[test]
    fn local_day_boundaries_follow_filtered_order_and_extend_across_pages() {
        let today = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let items = [
            (2025, 1, 1, 9),
            (2025, 1, 1, 8),
            (2024, 12, 31, 23),
            (2024, 12, 29, 8),
        ]
        .map(|(y, m, d, h)| {
            let mut item = example();
            item.time_label.clear();
            item.timestamp_ms = Local
                .with_ymd_and_hms(y, m, d, h, 5, 0)
                .unwrap()
                .timestamp_millis();
            item
        });
        assert!(NotificationRow::new(&items[..1], 0, today, false).last_in_day);
        let at = |idx| NotificationRow::new(&items, idx, today, false);
        assert_eq!(at(0).day_heading.as_deref(), Some("今天"));
        assert_eq!(at(0).time_label, "09:05");
        assert_eq!(at(0).device_label, None);
        assert!(!at(0).last_in_day);
        assert!(at(1).day_heading.is_none());
        assert!(at(1).last_in_day);
        assert_eq!(at(2).day_heading.as_deref(), Some("昨天"));
        assert_eq!(at(3).day_heading.as_deref(), Some("2024年12月29日"));
        assert!(at(3).last_in_day);
    }
}
