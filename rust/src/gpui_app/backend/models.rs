use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::client::is_autostart_enabled;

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
pub struct SyncDeviceView {
    pub id: String,
    pub name: String,
    pub device_type: String,
    pub model_name: String,
    pub market_name: String,
    pub image_url: Option<String>,
    pub image_path: Option<PathBuf>,
    pub ip_addresses: Vec<String>,
    pub discovery_port: u16,
    pub connection_state: String,
    pub sync_capable: bool,
    pub transport: String,
    pub medium_type: i64,
    pub screen_state: Option<i32>,
    pub lyra_version: String,
    pub ssid: String,
    pub capabilities: Vec<String>,
}

impl SyncDeviceView {
    pub fn from_json(val: &Value) -> Self {
        let mut ip_addresses = Vec::new();
        if let Some(arr) = val.get("ip_addresses").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    ip_addresses.push(s.to_owned());
                }
            }
        } else if let Some(ip) = val.get("ip").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            ip_addresses.push(ip.to_owned());
        }

        let name = val
            .get("device_name")
            .or_else(|| val.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("小米设备")
            .to_owned();
        let raw_model = val
            .get("model_name")
            .or_else(|| val.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let raw_market = val
            .get("market_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let daemon_img_path = val
            .get("image_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        let daemon_img_url = val
            .get("image_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let cached = if daemon_img_path.is_none() {
            crate::host::device_image_cache::resolve_or_fetch_device_model(
                &crate::daemon::default_data_directory(),
                raw_model,
                raw_market,
                &name,
                true,
            )
        } else {
            crate::host::device_image_cache::lookup_cached_device_model(
                &crate::daemon::default_data_directory(),
                raw_model,
                raw_market,
                &name,
            )
        };

        let model_name = if !raw_model.is_empty() {
            raw_model.to_owned()
        } else {
            cached
                .as_ref()
                .map(|c| c.model_code.clone())
                .unwrap_or_default()
        };
        let market_name = if !raw_market.is_empty() {
            raw_market.to_owned()
        } else {
            cached
                .as_ref()
                .map(|c| c.market_name.clone())
                .unwrap_or_default()
        };
        let image_path = daemon_img_path.or_else(|| {
            cached
                .as_ref()
                .map(|c| PathBuf::from(&c.local_image_path))
                .filter(|p| p.is_file())
        });
        let image_url = daemon_img_url.or_else(|| {
            cached
                .as_ref()
                .map(|c| c.list_image_url.clone())
                .filter(|s| !s.is_empty())
        });

        Self {
            id: val
                .get("device_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            name,
            device_type: val
                .get("device_type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            model_name,
            market_name,
            image_url,
            image_path,
            ip_addresses,
            discovery_port: val
                .get("discovery_port")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0),
            connection_state: val
                .get("connection_state")
                .and_then(Value::as_str)
                .unwrap_or("not_connected")
                .to_owned(),
            sync_capable: val
                .get("sync_capable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            transport: val
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            medium_type: val.get("medium_type").and_then(Value::as_i64).unwrap_or(0),
            screen_state: val
                .get("screen_state")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            lyra_version: val
                .get("lyra_version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            ssid: val
                .get("ssid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            capabilities: val
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    pub fn connected(&self) -> bool {
        self.sync_capable && self.connection_state == "connected"
    }

    pub fn has_wlan(&self) -> bool {
        self.transport.contains("wlan")
            || self.transport.contains("mdns")
            || (self.medium_type & 256) != 0
            || !self.ip_addresses.is_empty()
    }

    pub fn has_ble(&self) -> bool {
        self.transport.contains("ble") || (self.medium_type & 2) != 0
    }

    pub fn channel_label(&self) -> &'static str {
        if self.has_wlan() && self.has_ble() {
            "Wi-Fi + 蓝牙"
        } else if self.has_wlan() {
            "Wi-Fi"
        } else if self.has_ble() {
            "蓝牙"
        } else {
            "局域网"
        }
    }

    pub fn channel_detail_label(&self) -> &'static str {
        if self.has_wlan() && self.has_ble() {
            "Wi-Fi 局域网与蓝牙双通道"
        } else if self.has_wlan() {
            "Wi-Fi 局域网通道"
        } else if self.has_ble() {
            "低功耗蓝牙 (BLE) 通道"
        } else {
            "局域网发现"
        }
    }

    pub fn status_label(&self) -> String {
        if self.connected() {
            if self.has_wlan() && self.has_ble() {
                "Wi-Fi + 蓝牙通道已连接".to_owned()
            } else if self.has_wlan() {
                "Wi-Fi 通道已连接".to_owned()
            } else if self.has_ble() {
                "蓝牙通道已连接".to_owned()
            } else {
                "已连接".to_owned()
            }
        } else {
            format!("{}发现，正在连接", self.channel_label())
        }
    }

    pub fn category_label(&self) -> &'static str {
        let lower = self.device_type.to_ascii_lowercase();
        if lower.contains("pad") || lower == "tablet" {
            "小米平板"
        } else if lower.contains("phone") {
            "小米手机"
        } else if lower.contains("mac") || lower.contains("book") {
            "Mac 电脑"
        } else if lower.contains("pc") {
            "个人电脑"
        } else {
            "小米互联设备"
        }
    }

    pub fn model_display_label(&self) -> Option<String> {
        let mkt = self.market_name.trim();
        let code = self.model_name.trim();
        if !mkt.is_empty() && !code.is_empty() && !mkt.eq_ignore_ascii_case(code) {
            Some(format!("{mkt} ({code})"))
        } else if !mkt.is_empty() {
            Some(mkt.to_string())
        } else if !code.is_empty() {
            Some(code.to_string())
        } else {
            None
        }
    }

    pub fn screen_state_label(&self) -> Option<(&'static str, bool)> {
        match self.screen_state {
            Some(s) if s > 0 => Some(("屏幕已点亮", true)),
            Some(0) => Some(("已息屏", false)),
            _ => None,
        }
    }

    pub fn effective_capabilities(&self) -> Vec<String> {
        const SUPPORTED: &[&str] = &["跨端剪贴板", "小米互传", "通知流转", "响铃查找"];
        let filtered: Vec<String> = self
            .capabilities
            .iter()
            .filter(|c| SUPPORTED.contains(&c.as_str()))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            filtered
        } else if self.connected() {
            vec![
                "跨端剪贴板".to_string(),
                "小米互传".to_string(),
                "通知流转".to_string(),
                "响铃查找".to_string(),
            ]
        } else {
            Vec::new()
        }
    }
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
                .map(|s| s.strip_prefix("Demo的").unwrap_or(s).to_owned())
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
            id: val.get("id").and_then(Value::as_i64).unwrap_or(0),
            content,
            mime_type,
            is_across_devices,
            source_device_id,
            source_device_name,
            source_device_type,
            created_at_ms: val
                .get("created_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            is_favorite: val
                .get("is_favorite")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            single_line_preview,
            source_short,
            kind_label,
        }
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

    pub fn preview(&self) -> String {
        if self.is_file() {
            return self.file_name();
        }
        let mut chars = self.content.chars();
        let taken: String = chars.by_ref().take(180).collect();
        if chars.next().is_some() {
            format!("{taken}…")
        } else {
            taken
        }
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

    pub fn looks_monospace(&self) -> bool {
        let t = self.content.trim();
        t.starts_with("http://")
            || t.starts_with("https://")
            || t.starts_with('{')
            || t.starts_with('[')
            || t.starts_with("sudo ")
            || t.starts_with("git ")
            || t.starts_with("cargo ")
            || t.contains("\n  ")
            || t.contains("://")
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiShareTransferView {
    pub transfer_id: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub is_complete: bool,
    pub start_time_ms: i64,
    pub is_inbound: bool,
    pub peer_device_name: String,
    pub transport_channel: String,
    pub time_label: String,
    pub file_path: Option<PathBuf>,
    pub icon_path: PathBuf,
}

fn format_local_transfer_time(timestamp_ms: i64) -> String {
    if timestamp_ms <= 0 {
        return String::new();
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let secs = (timestamp_ms / 1000) as libc::time_t;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as libc::time_t;
        let mut tm_val: libc::tm = std::mem::zeroed();
        let mut tm_now: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm_val).is_null()
            || libc::localtime_r(&now_secs, &mut tm_now).is_null()
        {
            return String::new();
        }
        if tm_val.tm_year == tm_now.tm_year && tm_val.tm_yday == tm_now.tm_yday {
            format!("{:02}:{:02}", tm_val.tm_hour, tm_val.tm_min)
        } else {
            format!(
                "{:02}-{:02} {:02}:{:02}",
                tm_val.tm_mon + 1,
                tm_val.tm_mday,
                tm_val.tm_hour,
                tm_val.tm_min
            )
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        String::new()
    }
}

impl MiShareTransferView {
    pub fn from_json(val: &Value) -> Self {
        let transfer_id = val
            .get("transfer_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let file_name = val
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or("未命名文件")
            .to_string();
        let total_chunks = val.get("total_chunks").and_then(Value::as_i64).unwrap_or(0);
        let is_inbound = val
            .get("is_inbound")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| transfer_id.starts_with("inbound") || total_chunks == 100);
        let explicit_path = val
            .get("local_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        let file_path = explicit_path.or_else(|| {
            let dl_dir = crate::continuity::channel_rpc::resolve_download_dir();
            let c1 = dl_dir.join(&file_name);
            if c1.is_file() {
                return Some(c1);
            }
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                for sub in ["下载", "Downloads", "桌面", "Desktop", "文档", "Documents"] {
                    let cand = home.join(sub).join(&file_name);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
            None
        });
        let raw_peer = val
            .get("peer_device_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let peer_device_name = raw_peer
            .strip_prefix("Demo的")
            .unwrap_or(raw_peer)
            .to_string();
        let transport_channel = val
            .get("transport_channel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let start_time_ms = val
            .get("start_time_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let time_label = format_local_transfer_time(start_time_ms);
        let ext = std::path::Path::new(&file_name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let exact_icon = if !ext.is_empty() {
            let p = crate::gpui_app::workspace::file_type_icon_path(&format!("{ext}.png"));
            p.is_file().then_some(p)
        } else {
            None
        };
        let icon_path = exact_icon.unwrap_or_else(|| {
            let icon_file = match ext.as_str() {
                "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" | "heic"
                | "avif" => "image.png",
                "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" => "video.png",
                "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => "audio.png",
                "pdf" => "pdf.png",
                "apk" => "apk.png",
                "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "deb" | "rpm" => "archive.png",
                "doc" | "docx" | "rtf" => "word.png",
                "xls" | "xlsx" | "csv" => "excel.png",
                "ppt" | "pptx" => "ppt.png",
                "rdp" | "ini" | "conf" | "cfg" | "toml" | "yaml" | "yml" | "json" => "cfg.png",
                "txt" | "md" | "rs" | "py" | "js" | "ts" => "txt.png",
                _ => "default.png",
            };
            crate::gpui_app::workspace::file_type_icon_path(icon_file)
        });
        Self {
            transfer_id,
            file_name,
            total_bytes: val.get("total_bytes").and_then(Value::as_u64).unwrap_or(1),
            transferred_bytes: val
                .get("transferred_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            is_complete: val
                .get("is_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            start_time_ms,
            is_inbound,
            peer_device_name,
            transport_channel,
            time_label,
            file_path,
            icon_path,
        }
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

    pub fn format_bytes(bytes: u64) -> String {
        if bytes < 1024 {
            format!("{bytes} B")
        } else if bytes < 1024 * 1024 {
            format!("{:.1} KB", bytes as f64 / 1024.0)
        } else if bytes < 1024 * 1024 * 1024 {
            format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
        } else {
            format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationHistoryView {
    pub id: i64,
    pub package_name: String,
    pub app_label: String,
    pub category: String,
    pub title: String,
    pub content: String,
    pub verify_code: String,
    pub device_name: String,
    pub timestamp_ms: i64,
    pub time_label: String,
}

impl NotificationHistoryView {
    pub fn app_display_name(package_name: &str) -> String {
        match package_name {
            "com.android.mms" | "com.miui.mms" => "短信".to_string(),
            "com.tencent.mm" => "微信".to_string(),
            "com.tencent.mobileqq" => "QQ".to_string(),
            "com.alibaba.android.rimet" => "钉钉".to_string(),
            "com.ss.android.lark" => "飞书".to_string(),
            "com.xingin.xhs" => "小红书".to_string(),
            "com.Coolapk.market" => "酷安".to_string(),
            "com.eg.android.AlipayGphone" => "支付宝".to_string(),
            "com.sankuai.meituan" => "美团".to_string(),
            "com.jingdong.app.mall" => "京东".to_string(),
            "com.taobao.taobao" => "淘宝".to_string(),
            "tv.danmaku.bili" => "哔哩哔哩".to_string(),
            "" => "系统通知".to_string(),
            other => other.rsplit('.').next().unwrap_or(other).to_string(),
        }
    }

    pub fn from_json(val: &Value) -> Self {
        let id = val.get("id").and_then(Value::as_i64).unwrap_or(0);
        let package_name = val
            .get("package_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let app_label = Self::app_display_name(&package_name);
        let category = val
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let title = val
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let content = val
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let verify_code = val
            .get("verify_code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let raw_dev = val
            .get("device_name")
            .and_then(Value::as_str)
            .unwrap_or("小米手机")
            .trim();
        let device_name = raw_dev
            .strip_prefix("Demo的")
            .unwrap_or(raw_dev)
            .to_string();
        let timestamp_ms = val
            .get("timestamp_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let time_label = format_local_transfer_time(timestamp_ms);
        let resolved_title = if title.is_empty() {
            app_label.clone()
        } else {
            title
        };
        Self {
            id,
            package_name,
            app_label,
            category,
            title: resolved_title,
            content,
            verify_code,
            device_name,
            timestamp_ms,
            time_label,
        }
    }
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSnapshot {
    pub daemon_online: bool,
    pub logged_in: bool,
    pub service_running: bool,
    pub transport_ready: bool,
    pub local_monitor_running: bool,
    pub phase: String,
    pub connected_device_count: usize,
    pub device_name: String,
    pub device_id: String,
    pub app_version: String,
    pub build_id: String,
    pub helper_start_count: u64,
    pub pending_event_count: u64,
    pub diagnostic: Option<String>,
    pub last_error: Option<String>,
    pub devices: Vec<SyncDeviceView>,
    pub history: Vec<ClipboardItemView>,
    pub transfers: Vec<MiShareTransferView>,
    pub notifications: Vec<NotificationHistoryView>,
    pub notifications_enabled: bool,
    pub tray_flash_enabled: bool,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i32,
    pub autostart_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub account_user_id: String,
    pub account_nickname: String,
    pub account_avatar_path: Option<PathBuf>,
    pub ringfind_active: bool,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            daemon_online: false,
            logged_in: false,
            service_running: false,
            transport_ready: false,
            local_monitor_running: false,
            phase: "initializing".to_owned(),
            connected_device_count: 0,
            device_name: "Linux".to_owned(),
            device_id: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            build_id: crate::runtime::runtime_build_id().to_owned(),
            helper_start_count: 0,
            pending_event_count: 0,
            diagnostic: None,
            last_error: None,
            devices: Vec::new(),
            history: Vec::new(),
            transfers: Vec::new(),
            notifications: Vec::new(),
            notifications_enabled: true,
            tray_flash_enabled: true,
            history_persistence_enabled: true,
            history_ttl_seconds: 43200,
            autostart_enabled: is_autostart_enabled(),
            clipboard_sync_enabled:
                crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled(),
            mishare_save_dir: crate::continuity::channel_rpc::resolve_download_dir()
                .to_string_lossy()
                .into_owned(),
            account_user_id: String::new(),
            account_nickname: String::new(),
            account_avatar_path: None,
            ringfind_active: false,
        }
    }
}
