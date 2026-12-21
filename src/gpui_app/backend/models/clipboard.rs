//! 剪贴板历史与筛选。

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryFilter {
    All,
    Text,
    Image,
    File,
    Favorites,
}

impl HistoryFilter {
    pub const ALL: [HistoryFilter; 5] = [
        Self::All,
        Self::Text,
        Self::Image,
        Self::File,
        Self::Favorites,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Text => "文字",
            Self::Image => "图片",
            Self::File => "文件",
            Self::Favorites => "收藏",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    Text,
    Image,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardItemView {
    pub id: i64,
    pub content: String,
    pub mime_type: String,
    pub is_across_devices: bool,
    pub source_device_id: Option<String>,
    pub source_device_name: Option<String>,
    pub source_device_type: Option<String>,
    pub created_at_ms: i64,
    pub is_favorite: bool,
    pub single_line_preview: String,
    pub source_short: String,
    pub kind_label: &'static str,
}

impl ClipboardItemView {
    #[allow(clippy::too_many_arguments)]
    fn build(
        id: i64,
        content: String,
        mime_type: String,
        is_across_devices: bool,
        source_device_id: Option<String>,
        source_device_name: Option<String>,
        source_device_type: Option<String>,
        created_at_ms: i64,
        is_favorite: bool,
    ) -> Self {
        let lower_mime = mime_type.to_ascii_lowercase();
        let kind = if lower_mime.starts_with("text/") {
            ContentKind::Text
        } else if lower_mime.starts_with("image/") {
            ContentKind::Image
        } else {
            ContentKind::File
        };
        let kind_label = match kind {
            ContentKind::Image => "图片",
            ContentKind::File => "文件",
            ContentKind::Text => {
                if is_across_devices {
                    "跨端文本"
                } else {
                    "文本"
                }
            }
        };
        let source_short = if !is_across_devices {
            "本机".to_owned()
        } else {
            source_device_name
                .as_deref()
                .map(strip_owner_prefix)
                .unwrap_or_else(|| "小米手机".to_owned())
        };
        let raw_preview = if kind != ContentKind::Text {
            Path::new(&content)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("文件")
                .to_owned()
        } else {
            let mut chars = content.chars();
            let taken: String = chars.by_ref().take(180).collect();
            if chars.next().is_some() {
                format!("{taken}…")
            } else {
                taken
            }
        };
        let single_line_preview = raw_preview.split_whitespace().collect::<Vec<_>>().join(" ");

        Self {
            id,
            content,
            mime_type,
            is_across_devices,
            source_device_id,
            source_device_name,
            source_device_type,
            created_at_ms,
            is_favorite,
            single_line_preview,
            source_short,
            kind_label,
        }
    }

    /// 从强类型 [`ClipboardRecord`] 构造剪贴板条目视图。
    pub fn from_record(record: &ClipboardRecord) -> Self {
        let mime_type = if record.mime_type.is_empty() {
            "text/plain".to_owned()
        } else {
            record.mime_type.clone()
        };
        Self::build(
            record.id,
            record.content.clone(),
            mime_type,
            record.is_across_devices,
            record.source_device_id.clone().filter(|s| !s.is_empty()),
            record.source_device_name.clone().filter(|s| !s.is_empty()),
            record.source_device_type.clone().filter(|s| !s.is_empty()),
            record.created_at_ms,
            record.is_favorite,
        )
    }

    #[cfg(test)]
    pub fn from_json(val: &Value) -> Self {
        let content = val
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mime_type = val
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("text/plain")
            .to_owned();
        let is_across_devices = val
            .get("is_across_devices")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_device_id = val
            .get("source_device_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_device_name = val
            .get("source_device_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_device_type = val
            .get("source_device_type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        Self::build(
            val.get("id").and_then(Value::as_i64).unwrap_or(0),
            content,
            mime_type,
            is_across_devices,
            source_device_id,
            source_device_name,
            source_device_type,
            val.get("created_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            val.get("is_favorite")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    }

    pub fn kind(&self) -> ContentKind {
        let lower = self.mime_type.to_ascii_lowercase();
        if lower.starts_with("text/") {
            ContentKind::Text
        } else if lower.starts_with("image/") {
            ContentKind::Image
        } else {
            ContentKind::File
        }
    }

    pub fn is_image(&self) -> bool {
        self.kind() == ContentKind::Image
    }

    pub fn is_file(&self) -> bool {
        self.kind() != ContentKind::Text
    }

    pub fn file_exists(&self) -> bool {
        if !self.is_file() {
            return true;
        }
        Path::new(&self.content).exists()
    }

    pub fn file_name(&self) -> String {
        Path::new(&self.content)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("文件")
            .to_owned()
    }

    pub fn source_label(&self) -> String {
        if !self.is_across_devices {
            return "本机".to_owned();
        }
        if let Some(name) = self.source_device_name.as_deref().filter(|s| !s.is_empty()) {
            return format!("来自 {name}");
        }
        match self.source_device_type.as_deref() {
            Some("phone") => "来自手机".to_owned(),
            Some("pad") => "来自平板".to_owned(),
            Some("pc") => "来自电脑".to_owned(),
            _ => "来自其他设备".to_owned(),
        }
    }

    pub fn relative_time(&self) -> String {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let diff_secs = ((now_ms - self.created_at_ms).max(0)) / 1000;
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

    pub fn matches_filter(&self, filter: HistoryFilter, query: &str) -> bool {
        let filter_ok = match filter {
            HistoryFilter::All => true,
            HistoryFilter::Text => self.kind() == ContentKind::Text,
            HistoryFilter::Image => self.kind() == ContentKind::Image,
            HistoryFilter::File => self.kind() == ContentKind::File,
            HistoryFilter::Favorites => self.is_favorite,
        };
        if !filter_ok {
            return false;
        }
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.content.to_lowercase().contains(&q)
            || self.source_label().to_lowercase().contains(&q)
            || self.file_name().to_lowercase().contains(&q)
    }
}
