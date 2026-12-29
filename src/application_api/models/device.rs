//! 设备快照与显示元数据。

use super::*;
pub use crate::continuity::device_type::{DeviceCapabilities, DeviceKind};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    /// 最近一次设备档案上报的百分比，缺失或超出 0–100 时为 None。
    pub battery: Option<u8>,
    pub battery_charging: Option<bool>,
    /// 毫秒时间戳。云端缺失上报时间时保持未知。
    pub battery_updated_ms: Option<u64>,
    pub battery_from_cloud: bool,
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

impl DeviceInfo {
    #[allow(clippy::too_many_arguments)]
    fn build(
        id: String,
        name: String,
        device_type: String,
        raw_model: &str,
        raw_market: &str,
        daemon_img_path: Option<PathBuf>,
        daemon_img_url: Option<String>,
        ip_addresses: Vec<String>,
        discovery_port: u16,
        connection_state: String,
        sync_capable: bool,
        transport: String,
        medium_type: i64,
        screen_state: Option<i32>,
        lyra_version: String,
        ssid: String,
        capabilities: Vec<String>,
    ) -> Self {
        // 设备元数据已由运行时后台缓存服务补齐；转换过程不读盘、不发起网络请求。
        let model_name = raw_model.to_string();
        let market_name = raw_market.to_string();
        let image_path = daemon_img_path;
        let image_url = daemon_img_url;

        Self {
            id,
            name,
            battery: None,
            battery_charging: None,
            battery_updated_ms: None,
            battery_from_cloud: false,
            device_type,
            model_name,
            market_name,
            image_url,
            image_path,
            ip_addresses,
            discovery_port,
            connection_state,
            sync_capable,
            transport,
            medium_type,
            screen_state,
            lyra_version,
            ssid,
            capabilities,
        }
    }

    /// 从强类型 [`DiscoveredDeviceSnapshot`] 构造设备视图。
    pub(crate) fn from_snapshot_item(dev: &DiscoveredDeviceSnapshot) -> Self {
        let name = if dev.device_name.is_empty() {
            "小米设备".to_owned()
        } else {
            dev.device_name.clone()
        };
        let daemon_img_path =
            (!dev.image_path.trim().is_empty()).then(|| PathBuf::from(dev.image_path.trim()));
        let daemon_img_url =
            (!dev.image_url.trim().is_empty()).then(|| dev.image_url.trim().to_owned());
        let connection_state = match dev.connection_state {
            crate::continuity::discovery::mdns::ConnectionState::Connected => "connected",
            crate::continuity::discovery::mdns::ConnectionState::NotConnected => "not_connected",
        }
        .to_owned();
        let capabilities = dev
            .capabilities
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        Self::build(
            dev.device_id.clone(),
            name,
            if dev.device_type.is_empty() {
                "unknown".to_owned()
            } else {
                dev.device_type.clone()
            },
            dev.model_name.trim(),
            dev.market_name.trim(),
            daemon_img_path,
            daemon_img_url,
            dev.ip_addresses.clone(),
            dev.discovery_port,
            connection_state,
            dev.sync_capable,
            dev.transport.clone(),
            dev.medium_type.map(i64::from).unwrap_or(0),
            dev.screen_state,
            dev.lyra_version.trim().to_owned(),
            dev.ssid.trim().to_owned(),
            capabilities,
        )
    }

    #[cfg(test)]
    pub fn from_json(val: &Value) -> Self {
        let mut ip_addresses = Vec::new();
        if let Some(arr) = val.get("ip_addresses").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    ip_addresses.push(s.to_owned());
                }
            }
        } else if let Some(ip) = val
            .get("ip")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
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
            .map(PathBuf::from);
        let daemon_img_url = val
            .get("image_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        Self::build(
            val.get("device_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            name,
            val.get("device_type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            raw_model,
            raw_market,
            daemon_img_path,
            daemon_img_url,
            ip_addresses,
            val.get("discovery_port")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0),
            val.get("connection_state")
                .and_then(Value::as_str)
                .unwrap_or("not_connected")
                .to_owned(),
            val.get("sync_capable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            val.get("transport")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            val.get("medium_type").and_then(Value::as_i64).unwrap_or(0),
            val.get("screen_state")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            val.get("lyra_version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            val.get("ssid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            val.get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        )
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
        crate::i18n::device::channel_label(self.connected(), self.has_wlan(), self.has_ble())
    }

    pub fn channel_detail_label(&self) -> &'static str {
        crate::i18n::device::channel_detail_label(
            self.connected(),
            self.has_wlan(),
            self.has_ble(),
        )
    }

    /// 首页只说明当前连接。离线时快照中可能仍有上次连接的地址和通道。
    pub fn status_label(&self) -> &'static str {
        crate::i18n::device::connection_status_label(
            self.connected(),
            self.has_wlan(),
            self.has_ble(),
        )
    }

    /// 返回该设备的规范类型分类（全仓单一事实源）。
    pub fn kind(&self) -> DeviceKind {
        DeviceKind::from_label(&self.device_type)
    }

    /// 返回桌面端面向该设备类型开放的业务能力集合。
    pub fn device_capabilities(&self) -> DeviceCapabilities {
        self.kind().capabilities()
    }

    pub fn is_tablet(&self) -> bool {
        self.kind().is_tablet()
    }

    pub fn is_pc(&self) -> bool {
        self.kind().is_pc()
    }

    pub fn category_label(&self) -> &'static str {
        crate::i18n::device::device_category_label(self.kind())
    }

    /// 面向界面展示的设备名称（空值或默认占位符按当前语言投影）。
    pub fn display_name(&self) -> &str {
        let trimmed = self.name.trim();
        if trimmed.is_empty() || trimmed == "小米设备" {
            crate::i18n::device::default_device_name()
        } else {
            trimmed
        }
    }

    pub fn supports_mirror(&self) -> bool {
        self.device_capabilities().screen_mirror
    }

    /// 仅小米手机和平板开放电脑端解锁入口，避免把普通投屏能力误当成系统解锁能力。
    pub fn supports_phone_unlock(&self) -> bool {
        matches!(self.kind(), DeviceKind::XiaomiPhone | DeviceKind::XiaomiPad)
    }

    pub fn supports_hotspot(&self) -> bool {
        self.device_capabilities().hotspot
    }

    pub fn supports_remote_files(&self) -> bool {
        self.device_capabilities().remote_files
    }

    pub fn supports_ringfind(&self) -> bool {
        self.device_capabilities().ringfind
    }

    pub fn supports_notification_relay(&self) -> bool {
        self.device_capabilities().notification_relay
    }

    pub fn supports_file_transfer(&self) -> bool {
        self.device_capabilities().file_transfer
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

    /// 返回详情文案和亮屏标志。离线或尚未上报有效状态时返回 `None`。
    pub fn screen_state_label(&self) -> Option<(&'static str, bool)> {
        use crate::continuity::netbus::options::screen_state;
        if !self.connected() {
            return None;
        }
        match self.screen_state {
            Some(screen_state::ON | screen_state::UNLOCK) => {
                Some((crate::i18n::device::screen_state_label(true), true))
            }
            Some(screen_state::OFF) => {
                Some((crate::i18n::device::screen_state_label(false), false))
            }
            _ => None,
        }
    }

    pub fn effective_capabilities(&self) -> Vec<String> {
        let kind = self.kind();
        let caps = kind.capabilities();
        let is_allowed = |label: &str| match label {
            "跨端剪贴板" => caps.clipboard_sync,
            "小米互传" => caps.file_transfer,
            "通知流转" => caps.notification_relay,
            "响铃查找" => caps.ringfind,
            "镜像投屏" => caps.screen_mirror,
            _ => false,
        };
        let all_known = || {
            crate::runtime::service_bus::HUMAN_CAPABILITY_ORDER
                .iter()
                .copied()
                .chain(std::iter::once("镜像投屏"))
        };
        let supported = || all_known().filter(|label| is_allowed(label));
        // 顺序固定为白名单顺序（复用 `HUMAN_CAPABILITY_ORDER` 并追加桌面端镜像能力），
        // 防止手机侧因机型不同返回乱序列表导致徽章排列抖动。
        let filtered: Vec<&str> = if kind == DeviceKind::Unknown && !self.capabilities.is_empty() {
            all_known()
                .filter(|label| self.capabilities.iter().any(|reported| reported == label))
                .collect()
        } else {
            supported()
                .filter(|label| self.capabilities.iter().any(|reported| reported == label))
                .collect()
        };
        let canonical = if !filtered.is_empty() {
            filtered
        } else if self.connected() {
            supported().collect()
        } else {
            Vec::new()
        };
        canonical
            .into_iter()
            .map(|label| crate::i18n::device::capability_label(label).to_owned())
            .collect()
    }
}

/// 剥离设备显示名中的通用归属前缀（如 `XXX的Xiaomi 15` -> `Xiaomi 15`），不硬编码任何具体昵称。
pub(crate) fn strip_owner_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, suffix)) = trimmed.split_once('的') {
        let suffix = suffix.trim();
        if !suffix.is_empty() {
            return suffix.to_string();
        }
    }
    trimmed.to_string()
}
