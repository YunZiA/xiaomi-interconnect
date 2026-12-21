use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use gpui::SharedString;

use super::client::is_autostart_enabled;
use crate::gpui_app::assets::{file_type_icon, has_file_type_icon};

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
                &crate::paths::default_data_directory(),
                raw_model,
                raw_market,
                &name,
                true,
            )
        } else {
            crate::host::device_image_cache::lookup_cached_device_model(
                &crate::paths::default_data_directory(),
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
        if !self.connected() {
            return "未连接";
        }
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
        if !self.connected() {
            return "无在线认证通道";
        }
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
            "未连接".to_owned()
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
        use crate::continuity::netbus::options::screen_state;
        if !self.connected() {
            return None;
        }
        match self.screen_state {
            Some(screen_state::ON | screen_state::UNLOCK) => Some(("屏幕已点亮", true)),
            Some(screen_state::OFF) => Some(("已息屏", false)),
            _ => None,
        }
    }

    pub fn effective_capabilities(&self) -> Vec<String> {
        // 顺序固定为白名单顺序：手机上报的顺序因机型而异，不能直接透传，
        // 否则两台设备的徽章排列会不一致（也顺带去重旧数据里的重复项）。
        const SUPPORTED: &[&str] = &["跨端剪贴板", "小米互传", "通知流转", "响铃查找", "镜像投屏"];
        let filtered: Vec<String> = SUPPORTED
            .iter()
            .filter(|label| {
                self.capabilities
                    .iter()
                    .any(|reported| reported == **label)
            })
            .map(|label| (*label).to_string())
            .collect();
        if !filtered.is_empty() {
            filtered
        } else if self.connected() {
            SUPPORTED.iter().map(|label| (*label).to_string()).collect()
        } else {
            Vec::new()
        }
    }
}

/// 剥离设备显示名中的通用归属前缀（如 `XXX的Xiaomi 15` -> `Xiaomi 15`），不硬编码任何具体昵称。
fn strip_owner_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, suffix)) = trimmed.split_once('的') {
        let suffix = suffix.trim();
        if !suffix.is_empty() {
            return suffix.to_string();
        }
    }
    trimmed.to_string()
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiShareTransferView {
    pub transfer_id: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub is_complete: bool,
    /// 传输失败（记录保留，供用户查看原因或删除）。
    pub failed: bool,
    pub error_message: String,
    pub start_time_ms: i64,
    /// 当前传输速度（字节/秒）；0 表示暂无有效采样（未开始/已完成）。
    pub speed_bps: u64,
    pub is_inbound: bool,
    pub peer_device_name: String,
    pub transport_channel: String,
    pub time_label: String,
    pub file_path: Option<PathBuf>,
    pub icon_path: SharedString,
}

fn format_local_transfer_time(timestamp_ms: i64) -> String {
    if timestamp_ms <= 0 {
        return String::new();
    }
    let Some(dt) = chrono::DateTime::from_timestamp_millis(timestamp_ms) else {
        return String::new();
    };
    let local_dt: chrono::DateTime<chrono::Local> = chrono::DateTime::from(dt);
    let now: chrono::DateTime<chrono::Local> = chrono::Local::now();
    if local_dt.date_naive() == now.date_naive() {
        local_dt.format("%H:%M").to_string()
    } else {
        local_dt.format("%m-%d %H:%M").to_string()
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
            let dl_dir = crate::host::config::resolve_download_dir();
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
        let peer_device_name = strip_owner_prefix(raw_peer);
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
            let name = format!("{ext}.png");
            has_file_type_icon(&name).then(|| file_type_icon(&name))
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
            file_type_icon(icon_file)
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
            failed: val.get("failed").and_then(Value::as_bool).unwrap_or(false),
            error_message: val
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            start_time_ms,
            speed_bps: val
                .get("speed_bps")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64,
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

    /// 传输速度文案（如 `8.4 MB/s`）；没有有效采样时返回空串。
    pub fn format_speed(bytes_per_second: u64) -> String {
        if bytes_per_second == 0 {
            String::new()
        } else {
            format!("{}/s", Self::format_bytes(bytes_per_second))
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
    pub app_icon_path: Option<PathBuf>,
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
        crate::host::notify::app_display_name(package_name).to_owned()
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
        let app_icon_path = val.get("app_icon_path").and_then(Value::as_str)
            .filter(|path| !path.is_empty()).map(PathBuf::from).filter(|path| path.is_file());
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
        let device_name = strip_owner_prefix(raw_dev);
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
            app_icon_path,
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


/// 一个被 BLE 扫描观测到的设备（诊断页「绑定」用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BleObservedDevice {
    pub device_id: String,
    pub address: String,
}

/// 诊断页使用的 BLE 状态视图：由 `service.snapshot` 的 `ble` 对象与三个计数派生。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BleView {
    pub state: String,
    pub reason: String,
    pub adapter: Option<String>,
    /// 适配器 MAC（WinRT/BlueZ 读到的本机地址，读不到时为空）。
    pub adapter_address: String,
    /// 蓝牙无线电是否打开；`None` 表示平台没有上报适配器信息（真未知）。
    pub radio_on: Option<bool>,
    pub discoverable: bool,
    pub pairable: bool,
    pub observe: bool,
    pub connect: bool,
    pub serve: bool,
    pub advertise_manufacturer: bool,
    pub advertise_connectable: bool,
    pub extended_advertising: bool,
    pub mtu_hint: Option<u16>,
    pub observed_devices: usize,
    pub authenticated_peers: usize,
    pub clipboard_ready: bool,
    /// BLE GATT pulls that returned no text after two attempts for an advertised sequence.
    pub long_text_refusals: u64,
    /// 通过 WLAN/MessageCenter 成功投递的剪贴板次数。
    pub wlan_deliveries: u64,
    /// 扫描到的 BLE 设备（device_id + 当前地址）。
    pub observed: Vec<BleObservedDevice>,
}

impl BleView {
    pub fn from_snapshot(snapshot: &Value) -> Self {
        let ble = snapshot.get("ble");
        let capabilities = ble.and_then(|value| value.get("capabilities"));
        let flag = |key: &str| {
            capabilities
                .and_then(|caps| caps.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let adapter_info = snapshot.get("ble_adapter_info");
        let info_str = |key: &str| {
            adapter_info
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let info_flag = |key: &str| {
            adapter_info
                .and_then(|value| value.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            state: ble
                .and_then(|value| value.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            reason: ble
                .and_then(|value| {
                    value
                        .get("reason")
                        .or_else(|| value.get("error"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned(),
            adapter: ble
                .and_then(|value| value.get("adapter"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let name = info_str("name");
                    (!name.is_empty()).then_some(name)
                }),
            adapter_address: info_str("address"),
            radio_on: adapter_info
                .and_then(|value| value.get("powered"))
                .and_then(Value::as_bool),
            discoverable: info_flag("discoverable"),
            pairable: info_flag("pairable"),
            observe: flag("observe"),
            connect: flag("connect"),
            serve: flag("serve"),
            advertise_manufacturer: flag("advertise_manufacturer"),
            advertise_connectable: flag("advertise_connectable"),
            extended_advertising: flag("extended_advertising"),
            mtu_hint: capabilities
                .and_then(|caps| caps.get("mtu_hint"))
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok()),
            observed_devices: snapshot
                .get("ble_observed_devices")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            authenticated_peers: snapshot
                .get("ble_authenticated_peers")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            clipboard_ready: snapshot
                .get("ble_clipboard_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            long_text_refusals: snapshot
                .get("ble_long_text_refusals")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            wlan_deliveries: snapshot
                .get("wlan_clipboard_deliveries")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            observed: snapshot
                .get("ble_observed")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let device_id = row.get("device_id")?.as_str()?.to_owned();
                            let address = row.get("address")?.as_str()?.to_owned();
                            Some(BleObservedDevice { device_id, address })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// 状态的中文标签（未知状态原样返回）。
    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "running" => "运行中",
            "not_started" => "未启动",
            "unsupported" => "平台/硬件不支持",
            "failed" => "启动失败",
            other => other,
        }
    }

    /// 供「复制诊断」使用的机器可读摘要。
    pub fn diagnostic_line(&self) -> String {
        format!(
            "ble.state={} ble.reason={} ble.adapter={} ble.adapter_address={} ble.radio_on={} \
             ble.observe={} ble.connect={} ble.serve={} \
             ble.advertise_manufacturer={} ble.advertise_connectable={} ble.extended_advertising={} \
             ble.mtu_hint={:?} ble.observed={} ble.authenticated={} ble.clipboard_ready={} \
             ble.long_text_refusals={} ble.wlan_clipboard_deliveries={}",
            self.state,
            if self.reason.is_empty() { "-" } else { &self.reason },
            self.adapter.as_deref().unwrap_or("-"),
            if self.adapter_address.is_empty() {
                "-"
            } else {
                &self.adapter_address
            },
            match self.radio_on {
                Some(true) => "on",
                Some(false) => "off",
                None => "-",
            },
            self.observe,
            self.connect,
            self.serve,
            self.advertise_manufacturer,
            self.advertise_connectable,
            self.extended_advertising,
            self.mtu_hint,
            self.observed_devices,
            self.authenticated_peers,
            self.clipboard_ready,
            self.long_text_refusals,
            self.wlan_deliveries,
        )
    }
}

/// 最近一次 P2P 加入尝试（诊断页「上次加入」行）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct P2pJoinView {
    pub ssid: String,
    /// `ok` / `scan_miss` / `auth_failed` / `connect_timeout` / `no_dhcp_lease` / `aborted`
    pub result: String,
    pub elapsed_ms: u64,
    pub error: String,
}

impl P2pJoinView {
    pub fn from_json(value: &Value) -> Option<Self> {
        let value = value.as_object()?;
        Some(Self {
            ssid: value.get("ssid").and_then(Value::as_str)?.to_owned(),
            result: value
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("aborted")
                .to_owned(),
            elapsed_ms: value.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0),
            error: value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    pub fn succeeded(&self) -> bool {
        self.result == "ok"
    }

    /// 结果为中文短语；`ok` 返回「成功」。
    pub fn result_label(&self) -> &'static str {
        match self.result.as_str() {
            "ok" => "成功",
            "scan_miss" => "未发现网络",
            "auth_failed" => "密钥错误",
            "connect_timeout" => "连接超时",
            "no_dhcp_lease" => "未获取地址",
            _ => "已中止",
        }
    }
}

/// Wi-Fi Direct 能力与运行时状态（诊断页与复制诊断使用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct P2pView {
    pub state: String,
    pub reason: String,
    pub backend: String,
    pub interface: String,
    pub advertised_medium: bool,
    /// `auto` / `always` / `never`
    pub preference: String,
    pub wifi_mac: String,
    pub wifi_frequency: u32,
    pub winrt_p2p: bool,
    /// 最近确认过有小米设备与本机在同一局域网（决定是否声明 medium 32）。
    pub lan_peer: bool,
    pub joins: u64,
    pub failures: u64,
    pub last_join: Option<P2pJoinView>,
}

impl Default for P2pView {
    fn default() -> Self {
        Self {
            state: "unknown".to_owned(),
            reason: String::new(),
            backend: String::new(),
            interface: String::new(),
            advertised_medium: false,
            preference: "auto".to_owned(),
            wifi_mac: String::new(),
            wifi_frequency: 0,
            winrt_p2p: false,
            lan_peer: false,
            joins: 0,
            failures: 0,
            last_join: None,
        }
    }
}

impl P2pView {
    pub fn from_snapshot(snapshot: &Value) -> Self {
        let Some(p2p) = snapshot.get("p2p").filter(|value| value.is_object()) else {
            // 老快照没有这一段：保持 unknown，不能显示成「不支持」。
            return Self::default();
        };
        let string = |key: &str| {
            p2p.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        Self {
            state: p2p
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            reason: string("reason"),
            backend: string("backend"),
            interface: string("interface"),
            advertised_medium: p2p
                .get("advertised_medium")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            preference: p2p
                .get("preference")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_owned(),
            wifi_mac: string("wifi_mac"),
            wifi_frequency: p2p
                .get("wifi_frequency")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0),
            winrt_p2p: p2p.get("winrt_p2p").and_then(Value::as_bool).unwrap_or(false),
            lan_peer: p2p.get("lan_peer").and_then(Value::as_bool).unwrap_or(false),
            joins: p2p.get("joins").and_then(Value::as_u64).unwrap_or(0),
            failures: p2p.get("failures").and_then(Value::as_u64).unwrap_or(0),
            last_join: p2p.get("last_join").and_then(P2pJoinView::from_json),
        }
    }

    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "ready" => "后端可用",
            "unsupported" => "平台/硬件不支持",
            "failed" => "探测失败",
            _ => "未探测",
        }
    }

    pub fn is_ready(&self) -> bool {
        self.state == "ready"
    }

    pub fn backend_label(&self) -> String {
        match self.backend.as_str() {
            "wlanapi" => "wlanapi (Windows)".to_owned(),
            "nmcli" => "nmcli (NetworkManager)".to_owned(),
            _ => "—".to_owned(),
        }
    }

    pub fn preference_label(&self) -> &'static str {
        match self.preference.as_str() {
            "always" => "始终",
            "never" => "从不",
            _ => "自动（同网不升级）",
        }
    }

    /// 「声明 P2P 介质」行的取值，附带不声明的原因。
    pub fn advertised_medium_label(&self) -> String {
        if self.advertised_medium {
            return "是".to_owned();
        }
        match self.state.as_str() {
            _ if self.preference == "never" => "否（策略 MISHARE_P2P=never）".to_owned(),
            "unsupported" => "否（平台不支持）".to_owned(),
            "failed" => "否（探测失败）".to_owned(),
            "ready" if self.preference == "auto" && self.lan_peer => {
                "否（对端在同一局域网：直传）".to_owned()
            }
            "ready" if self.preference == "auto" => "否".to_owned(),
            "ready" => "否".to_owned(),
            _ => "否（未探测）".to_owned(),
        }
    }

    /// `5 GHz · 149 · 5745 MHz`；未知时 `—`。
    pub fn channel_label(&self) -> String {
        let mhz = self.wifi_frequency;
        if mhz < 2400 {
            return "—".to_owned();
        }
        if mhz == 2484 {
            return "2.4 GHz · 14 · 2484 MHz".to_owned();
        }
        if (2412..2500).contains(&mhz) {
            let channel = (mhz - 2412) / 5 + 1;
            return format!("2.4 GHz · {channel} · {mhz} MHz");
        }
        if (2400..2412).contains(&mhz) {
            return format!("2.4 GHz · ? · {mhz} MHz");
        }
        if (5950..7125).contains(&mhz) {
            let channel = (mhz - 5950) / 5;
            return format!("6 GHz · {channel} · {mhz} MHz");
        }
        if (5000..5900).contains(&mhz) {
            let channel = (mhz - 5000) / 5;
            return format!("5 GHz · {channel} · {mhz} MHz");
        }
        format!("{mhz} MHz")
    }

    /// 「上次加入」行的取值。
    pub fn last_join_label(&self) -> String {
        let Some(join) = self.last_join.as_ref() else {
            return "未发生".to_owned();
        };
        let ssid = truncate_chars(&join.ssid, 24);
        let seconds = join.elapsed_ms as f64 / 1000.0;
        if join.succeeded() {
            format!("{ssid} · 成功 · {seconds:.1} s")
        } else {
            format!("{ssid} · 失败（{}）· {seconds:.1} s", join.result_label())
        }
    }

    /// 「加入统计」行的取值。
    pub fn join_stats_label(&self) -> String {
        // 计数在“开始”和“结束”各写一次，正在进行的尝试不能算成功，因此报
        // 尝试/失败而不是成功/失败。
        format!("尝试 {} / 失败 {}", self.joins, self.failures)
    }

    /// 供「复制诊断」使用的机器可读摘要（单行，缺值 `-`）。
    pub fn diagnostic_line(&self) -> String {
        let last_join = match self.last_join.as_ref() {
            Some(join) => format!("{}/{}ms", join.result, join.elapsed_ms),
            None => "-".to_owned(),
        };
        let last_ssid = self
            .last_join
            .as_ref()
            .map(|join| join.ssid.as_str())
            .unwrap_or("-");
        let last_error = self
            .last_join
            .as_ref()
            .map(|join| join.error.as_str())
            .unwrap_or("")
            .trim();
        format!(
            "p2p.state={} p2p.reason=\"{}\" p2p.backend={} p2p.interface=\"{}\" p2p.advertised_medium={} \
             p2p.preference={} p2p.lan_peer={} p2p.wifi_mac={} p2p.freq={} p2p.winrt_p2p={} \
             p2p.joins={} p2p.failures={} p2p.last_join={} p2p.last_ssid=\"{}\" p2p.error=\"{}\"",
            self.state,
            if self.reason.is_empty() {
                "-"
            } else {
                &self.reason
            },
            if self.backend.is_empty() {
                "-"
            } else {
                &self.backend
            },
            if self.interface.is_empty() {
                "-"
            } else {
                &self.interface
            },
            self.advertised_medium,
            self.preference,
            self.lan_peer,
            if self.wifi_mac.is_empty() {
                "-"
            } else {
                &self.wifi_mac
            },
            if self.wifi_frequency == 0 {
                "-".to_owned()
            } else {
                self.wifi_frequency.to_string()
            },
            self.winrt_p2p,
            self.joins,
            self.failures,
            last_join,
            if last_ssid.is_empty() { "-" } else { last_ssid },
            if last_error.is_empty() { "-" } else { last_error },
        )
    }
}

/// 按字符（而非字节）截断，避免切坏多字节字符。
fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

/// 手机个人热点（`LyraAccountApService`）在桌面端 UI 的状态视图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotspotDeviceView {
    pub device_id: String,
    pub phase: String,
    pub ssid: String,
    pub password: String,
    pub battery: Option<u8>,
    pub frequency_band: Option<u8>,
    pub error_status: Option<u8>,
    pub linked_device_numbers: Option<u8>,
}

impl HotspotDeviceView {
    pub fn from_json(val: &Value) -> Self {
        Self {
            device_id: val
                .get("device_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            phase: val
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("Idle")
                .to_owned(),
            ssid: val
                .get("ssid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            password: val
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            battery: val
                .get("battery")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok()),
            frequency_band: val
                .get("frequency_band")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok()),
            error_status: val
                .get("error_status")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok()),
            linked_device_numbers: val
                .get("linked_device_numbers")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok()),
        }
    }

    pub fn is_active(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Active")
    }

    pub fn is_opening(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Opening")
    }

    pub fn is_failed(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Failed")
    }

    pub fn is_active_or_opening(&self) -> bool {
        self.is_active() || self.is_opening()
    }

    pub fn band_label(&self) -> Option<&'static str> {
        match self.frequency_band {
            Some(1) => Some("2.4 GHz"),
            Some(2) => Some("5 GHz"),
            _ => None,
        }
    }
}

/// 手机最近任务应用（`ProtoRecentApps`）在桌面端 UI 的展示视图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentAppView {
    pub device_id: String,
    pub package_name: String,
    pub app_name: String,
    pub sub_screen_enabled: bool,
    pub support_out_screen: bool,
    pub app_icon_path: Option<PathBuf>,
}

impl RecentAppView {
    pub fn from_json(val: &Value) -> Self {
        let app_icon_path = val
            .get("app_icon_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        Self {
            device_id: val
                .get("device_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            package_name: val
                .get("package_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            app_name: val
                .get("app_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            sub_screen_enabled: val
                .get("sub_screen_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            support_out_screen: val
                .get("support_out_screen")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            app_icon_path,
        }
    }

    pub fn display_name(&self) -> &str {
        let trimmed = self.app_name.trim();
        if !trimmed.is_empty() {
            trimmed
        } else {
            &self.package_name
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSnapshot {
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
    pub service_start_count: u64,
    pub pending_event_count: u64,
    pub diagnostic: Option<String>,
    pub last_error: Option<String>,
    pub devices: Vec<SyncDeviceView>,
    pub history: Vec<ClipboardItemView>,
    pub transfers: Vec<MiShareTransferView>,
    pub notifications: Vec<NotificationHistoryView>,
    pub notification_relay: Vec<crate::services::notify_trans::ClientStatus>,
    pub notifications_enabled: bool,
    pub tray_flash_enabled: bool,
    /// 跨设备流转总开关。
    pub cross_device_flow_enabled: bool,
    /// 跨设备通知流转分项开关。
    pub notification_relay_enabled: bool,
    /// 投屏与应用流转分项开关。
    pub mirror_relay_enabled: bool,
    pub spoof_as_pad: bool,
    pub history_persistence_enabled: bool,
    pub history_ttl_seconds: i32,
    pub autostart_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub mishare_save_dir: String,
    pub account_user_id: String,
    pub account_nickname: String,
    pub account_avatar_path: Option<PathBuf>,
    pub ringfind_active: bool,
    pub ringfind_status_event_id: u64,
    pub ringfind_status_message: Option<String>,
    pub mirror_active: bool,
    pub mirror_device: Option<String>,
    /// 当前所有处于活跃投屏状态的设备标识（含 `device_id`、IP 及 `ip:port`）。
    pub mirror_devices: Vec<String>,
    pub mirror_video_frames: u64,
    /// 按设备标识或 IP 统计的投屏接收帧数。
    pub mirror_device_frames: std::collections::HashMap<String, u64>,
    /// 主投屏流当前是否在电脑端播放音频。
    pub mirror_audio_enabled: bool,
    /// 按设备标识或 IP 记录的电脑端投屏音频播放状态。
    pub mirror_device_audio: std::collections::HashMap<String, bool>,
    pub hotspot_devices: Vec<HotspotDeviceView>,
    pub recent_apps: Vec<RecentAppView>,
    /// BLE 能力与运行时状态（诊断页与复制诊断使用）。
    pub ble: BleView,
    /// Wi-Fi Direct 能力与运行时状态（诊断页与复制诊断使用）。
    pub p2p: P2pView,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            logged_in: false,
            service_running: false,
            transport_ready: false,
            local_monitor_running: false,
            phase: "initializing".to_owned(),
            connected_device_count: 0,
            device_name: crate::paths::platform_name().to_owned(),
            device_id: String::new(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            build_id: crate::runtime::runtime_build_id().to_owned(),
            service_start_count: 0,
            pending_event_count: 0,
            diagnostic: None,
            last_error: None,
            devices: Vec::new(),
            history: Vec::new(),
            transfers: Vec::new(),
            notifications: Vec::new(),
            notification_relay: Vec::new(),
            notifications_enabled: true,
            tray_flash_enabled: true,
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            history_persistence_enabled: true,
            spoof_as_pad: false,
            history_ttl_seconds: 43200,
            autostart_enabled: is_autostart_enabled(),
            clipboard_sync_enabled: crate::host::config::is_cross_device_clipboard_sync_enabled(),
            mishare_save_dir: crate::host::config::resolve_download_dir()
                .to_string_lossy()
                .into_owned(),
            account_user_id: String::new(),
            account_nickname: String::new(),
            account_avatar_path: None,
            ringfind_active: false,
            ringfind_status_event_id: 0,
            ringfind_status_message: None,
            mirror_active: false,
            mirror_device: None,
            mirror_devices: Vec::new(),
            mirror_video_frames: 0,
            mirror_device_frames: std::collections::HashMap::new(),
            mirror_audio_enabled: true,
            mirror_device_audio: std::collections::HashMap::new(),
            hotspot_devices: Vec::new(),
            recent_apps: Vec::new(),
            ble: BleView::default(),
            p2p: P2pView::default(),
        }
    }
}

impl AppSnapshot {
    /// 判断指定设备当前是否处于投屏状态（支持按 `device_id` 或设备局域网 IP 匹配）。
    pub fn is_device_mirroring(&self, device_id: &str, ip_addresses: &[String]) -> bool {
        fn strip_port(s: &str) -> &str {
            let t = s.trim();
            if let Some((h, p)) = t.rsplit_once(':') {
                if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                    return h;
                }
            }
            t
        }
        let matches_candidate = |cand: &str| -> bool {
            let bare = strip_port(cand);
            if !device_id.is_empty()
                && (cand.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id))
            {
                return true;
            }
            ip_addresses.iter().any(|ip| {
                let ip_bare = strip_port(ip);
                !ip_bare.is_empty()
                    && (cand.eq_ignore_ascii_case(ip_bare) || bare.eq_ignore_ascii_case(ip_bare))
            })
        };
        if self.mirror_devices.iter().any(|id| matches_candidate(id)) {
            return true;
        }
        if let Some(dev) = &self.mirror_device {
            if matches_candidate(dev) {
                return true;
            }
        }
        false
    }

    /// 获取指定设备当前的投屏已接收视频帧数。
    pub fn mirror_frames_for_device(&self, device_id: &str, ip_addresses: &[String]) -> u64 {
        for (k, &frames) in &self.mirror_device_frames {
            let bare = k
                .rsplit_once(':')
                .and_then(|(h, p)| {
                    if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                        Some(h)
                    } else {
                        None
                    }
                })
                .unwrap_or(k.as_str());
            if (!device_id.is_empty()
                && (k.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id)))
                || ip_addresses
                    .iter()
                    .any(|ip| !ip.is_empty() && (k.eq_ignore_ascii_case(ip) || bare.eq_ignore_ascii_case(ip)))
            {
                return frames;
            }
        }
        if self.mirror_devices.len() <= 1 {
            return self.mirror_video_frames;
        }
        0
    }

    /// 获取指定设备当前是否将镜像声音路由到电脑端播放（默认 `true`）。
    pub fn mirror_audio_for_device(&self, device_id: &str, ip_addresses: &[String]) -> bool {
        for (k, &enabled) in &self.mirror_device_audio {
            let bare = k
                .rsplit_once(':')
                .and_then(|(h, p)| {
                    if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) {
                        Some(h)
                    } else {
                        None
                    }
                })
                .unwrap_or(k.as_str());
            if (!device_id.is_empty()
                && (k.eq_ignore_ascii_case(device_id) || bare.eq_ignore_ascii_case(device_id)))
                || ip_addresses.iter().any(|ip| {
                    !ip.is_empty() && (k.eq_ignore_ascii_case(ip) || bare.eq_ignore_ascii_case(ip))
                })
            {
                return enabled;
            }
        }
        self.mirror_audio_enabled
    }

    /// 查找指定设备的个人热点状态；忽略大小写匹配，若未命中且仅有一条热点记录则回退至该记录。
    pub fn hotspot_for_device(&self, device_id: &str) -> Option<&HotspotDeviceView> {
        if let Some(found) = self
            .hotspot_devices
            .iter()
            .find(|h| !device_id.is_empty() && h.device_id.eq_ignore_ascii_case(device_id))
        {
            return Some(found);
        }
        if self.devices.len() <= 1 {
            return self.hotspot_devices.first();
        }
        self.hotspot_devices
            .iter()
            .find(|h| h.device_id == "default")
    }

    /// 查找指定设备的手机最近任务应用列表；忽略大小写匹配，若对端会话未携带设备 ID 则回退返回全部缓存应用。
    pub fn recent_apps_for_device(&self, device_id: &str) -> Vec<RecentAppView> {
        let matched: Vec<RecentAppView> = self
            .recent_apps
            .iter()
            .filter(|a| !device_id.is_empty() && a.device_id.eq_ignore_ascii_case(device_id))
            .cloned()
            .collect();
        if !matched.is_empty() {
            return matched;
        }
        if self.devices.len() <= 1
            || self
                .recent_apps
                .iter()
                .all(|a| a.device_id.is_empty() || a.device_id == "default")
        {
            return self.recent_apps.clone();
        }
        Vec::new()
    }
}


#[cfg(test)]
mod mishare_transfer_tests {
    use super::MiShareTransferView;

    #[test]
    fn parses_speed_and_progress() {
        let view = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "inbound-test",
            "file_name": "movie.mp4",
            "total_bytes": 4_000_000u64,
            "transferred_bytes": 1_000_000u64,
            "is_complete": false,
            "failed": false,
            "start_time_ms": 0,
            "speed_bps": 1_048_576,
        }));
        assert_eq!(view.pct(), 25);
        assert_eq!(view.speed_bps, 1_048_576);
        assert_eq!(MiShareTransferView::format_speed(view.speed_bps), "1.0 MB/s");
        assert_eq!(MiShareTransferView::format_speed(0), "");
    }

    #[test]
    fn completed_transfer_has_no_speed_label() {
        let view = MiShareTransferView::from_json(&serde_json::json!({
            "transfer_id": "inbound-test",
            "file_name": "movie.mp4",
            "total_bytes": 4_000_000u64,
            "transferred_bytes": 4_000_000u64,
            "is_complete": true,
            "failed": false,
            "start_time_ms": 0,
        }));
        assert_eq!(view.pct(), 100);
        assert_eq!(view.speed_bps, 0);
        assert_eq!(MiShareTransferView::format_speed(view.speed_bps), "");
    }
}

#[cfg(test)]
mod ble_view_tests {
    use super::BleView;
    use serde_json::json;

    #[test]
    fn parses_running_snapshot_with_adapter_info() {
        let snapshot = json!({
            "ble": {
                "state": "running",
                "capabilities": {
                    "observe": true, "connect": true, "serve": true,
                    "advertise_manufacturer": true, "advertise_connectable": false,
                    "extended_advertising": true, "mtu_hint": 247
                }
            },
            "ble_adapter_info": {
                "name": "蓝牙", "address": "AA:BB:CC:DD:EE:FF",
                "powered": true, "discoverable": false, "pairable": false
            },
            "ble_observed_devices": 3,
            "ble_authenticated_peers": 1,
            "ble_clipboard_ready": true,
            "ble_observed": [
                { "device_id": "A1B2C3D4", "address": "AA:BB:CC:DD:EE:FF" }
            ]
        });
        let view = BleView::from_snapshot(&snapshot);
        assert_eq!(view.state, "running");
        assert_eq!(view.state_label(), "运行中");
        assert_eq!(view.adapter.as_deref(), Some("蓝牙"));
        assert_eq!(view.adapter_address, "AA:BB:CC:DD:EE:FF");
        assert_eq!(view.radio_on, Some(true));
        assert!(view.observe && view.serve && view.extended_advertising);
        assert!(!view.advertise_connectable);
        assert_eq!(view.mtu_hint, Some(247));
        assert_eq!(view.observed_devices, 3);
        assert_eq!(view.authenticated_peers, 1);
        assert!(view.clipboard_ready);
        assert_eq!(view.observed.len(), 1);
        assert_eq!(view.observed[0].device_id, "A1B2C3D4");
        assert_eq!(view.observed[0].address, "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn parses_unsupported_snapshot_reason() {
        let snapshot = json!({
            "ble": { "state": "unsupported", "reason": "蓝牙无线电已关闭" }
        });
        let view = BleView::from_snapshot(&snapshot);
        assert_eq!(view.state_label(), "平台/硬件不支持");
        assert_eq!(view.reason, "蓝牙无线电已关闭");
        assert!(view.adapter.is_none());
        assert_eq!(view.adapter_address, "");
        assert_eq!(view.radio_on, None);
    }

    #[test]
    fn missing_snapshot_fields_default_cleanly() {
        let view = BleView::from_snapshot(&json!({}));
        assert_eq!(view.state, "unknown");
        assert_eq!(view.state_label(), "unknown");
        assert_eq!(view.observed_devices, 0);
        assert!(!view.clipboard_ready);
    }
}

#[cfg(test)]
mod p2p_view_tests {
    use super::P2pView;
    use serde_json::json;

    #[test]
    fn missing_section_is_unknown_not_unsupported() {
        let view = P2pView::from_snapshot(&json!({}));
        assert_eq!(view.state, "unknown");
        assert_eq!(view.state_label(), "未探测");
        assert!(!view.is_ready());
        assert_eq!(view.last_join, None);
        assert_eq!(view.last_join_label(), "未发生");
        assert!(view.diagnostic_line().contains("p2p.state=unknown"));
    }

    #[test]
    fn unsupported_snapshot_shows_reason() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "unsupported",
                "reason": "未找到无线网卡（或 WLAN 服务未运行）",
                "preference": "auto",
                "advertised_medium": false
            }
        }));
        assert_eq!(view.state_label(), "平台/硬件不支持");
        assert_eq!(view.reason, "未找到无线网卡（或 WLAN 服务未运行）");
        let line = view.diagnostic_line();
        assert!(
            line.contains("p2p.reason=\"未找到无线网卡（或 WLAN 服务未运行）\""),
            "{line}"
        );
        assert_eq!(view.advertised_medium_label(), "否（平台不支持）");
        assert_eq!(view.backend_label(), "—");
    }

    #[test]
    fn ready_without_join_records() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "ready",
                "backend": "wlanapi",
                "interface": "WLAN",
                "advertised_medium": true,
                "preference": "auto",
                "wifi_mac": "AA:BB:CC:DD:EE:FF",
                "wifi_frequency": 5745,
                "joins": 0,
                "failures": 0,
                "last_join": null
            }
        }));
        assert!(view.is_ready());
        assert_eq!(view.backend_label(), "wlanapi (Windows)");
        assert_eq!(view.channel_label(), "5 GHz · 149 · 5745 MHz");
        assert_eq!(view.preference_label(), "自动（同网不升级）");
        assert_eq!(view.advertised_medium_label(), "是");
        assert_eq!(view.join_stats_label(), "尝试 0 / 失败 0");
    }

    #[test]
    fn failed_join_is_summarised_with_reason() {
        let view = P2pView::from_snapshot(&json!({
            "p2p": {
                "state": "ready",
                "backend": "wlanapi",
                "advertised_medium": true,
                "preference": "always",
                "wifi_frequency": 2437,
                "joins": 3,
                "failures": 1,
                "last_join": {
                    "ssid": "DIRECT-ab-AndroidShare_1234",
                    "result": "auth_failed",
                    "elapsed_ms": 5900,
                    "error": "WlanConnect code 5",
                    "at_ms": 1762400000000u64
                }
            }
        }));
        assert_eq!(
            view.last_join_label(),
            "DIRECT-ab-AndroidShare_… · 失败（密钥错误）· 5.9 s"
        );
        assert_eq!(view.join_stats_label(), "尝试 3 / 失败 1");
        assert_eq!(view.channel_label(), "2.4 GHz · 6 · 2437 MHz");
        let line = view.diagnostic_line();
        assert!(line.contains("p2p.last_join=auth_failed/5900ms"), "{line}");
        assert!(line.contains("p2p.error=\"WlanConnect code 5\""), "{line}");
    }
}

#[cfg(test)]
mod connection_tests;

#[cfg(test)]
mod device_capability_tests {
    use super::SyncDeviceView;

    fn device(capabilities: serde_json::Value) -> SyncDeviceView {
        SyncDeviceView::from_json(&serde_json::json!({
            "device_id": "A1B2C3D4",
            "device_name": "Xiaomi 15S Pro",
            "connection_state": "connected",
            "capabilities": capabilities,
        }))
    }

    #[test]
    fn capabilities_render_in_fixed_order() {
        // 手机上报顺序因机型而异，界面必须固定为白名单顺序。
        let view = device(serde_json::json!([
            "响铃查找",
            "跨端剪贴板",
            "通知流转",
            "小米互传"
        ]));
        assert_eq!(
            view.effective_capabilities(),
            vec!["跨端剪贴板", "小米互传", "通知流转", "响铃查找"]
        );
    }

    #[test]
    fn unknown_and_duplicate_capabilities_are_dropped() {
        let view = device(serde_json::json!([
            "小米互传",
            "小米互传",
            "某个未知能力",
            "跨端剪贴板"
        ]));
        assert_eq!(
            view.effective_capabilities(),
            vec!["跨端剪贴板", "小米互传"]
        );
    }
}

#[cfg(test)]
mod hotspot_and_recent_apps_view_tests {
    use super::{AppSnapshot, HotspotDeviceView, RecentAppView, SyncDeviceView};
    use serde_json::json;

    #[test]
    fn parses_hotspot_device_view_and_matches_case_insensitively() {
        let hs = HotspotDeviceView::from_json(&json!({
            "device_id": "a1b2c3d4",
            "phase": "Active",
            "ssid": "Xiaomi_Test_AP",
            "password": "secret_password",
            "battery": 86,
            "frequency_band": 2,
            "linked_device_numbers": 1,
        }));
        assert!(hs.is_active());
        assert!(hs.is_active_or_opening());
        assert_eq!(hs.band_label(), Some("5 GHz"));

        let mut snap = AppSnapshot::default();
        snap.devices.push(SyncDeviceView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "device_name": "Xiaomi 15",
        })));
        snap.hotspot_devices.push(hs);

        let found = snap.hotspot_for_device("A1B2C3D4").expect("hotspot state");
        assert_eq!(found.ssid, "Xiaomi_Test_AP");
        assert_eq!(found.password, "secret_password");
    }

    #[test]
    fn parses_recent_apps_and_falls_back_to_package_name() {
        let app1 = RecentAppView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "package_name": "com.tencent.mm",
            "app_name": "微信",
            "sub_screen_enabled": true,
            "support_out_screen": true,
        }));
        let app2 = RecentAppView::from_json(&json!({
            "device_id": "A1B2C3D4",
            "package_name": "com.xiaomi.notes",
            "app_name": "",
        }));
        assert_eq!(app1.display_name(), "微信");
        assert_eq!(app2.display_name(), "com.xiaomi.notes");

        let mut snap = AppSnapshot::default();
        snap.recent_apps = vec![app1, app2];
        assert_eq!(snap.recent_apps_for_device("a1b2c3d4").len(), 2);
    }
}
