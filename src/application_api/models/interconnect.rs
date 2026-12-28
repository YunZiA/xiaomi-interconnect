//! 热点与最近应用视图。

use super::*;

/// 手机个人热点（`LyraAccountApService`）在桌面端 UI 的状态视图。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HotspotDeviceView {
    pub device_id: String,
    pub phase: String,
    pub ssid: String,
    pub password: String,
    pub battery: Option<u8>,
    pub frequency_band: Option<u8>,
    pub error_status: Option<u8>,
    pub linked_device_numbers: Option<u8>,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub route_status: Option<u32>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub wifi_state: String,
    #[serde(default)]
    pub wifi_error: Option<String>,
    #[serde(default)]
    pub status_event_id: u64,
    #[serde(default)]
    pub status_message: Option<String>,
}

impl HotspotDeviceView {
    /// 从强类型 [`HotspotDeviceState`] 构造热点设备视图。
    pub fn from_device_state(state: &HotspotDeviceState) -> Self {
        let phase = match state.phase {
            HotspotPhase::Idle => "Idle",
            HotspotPhase::Opening => "Opening",
            HotspotPhase::Active => "Active",
            HotspotPhase::Closing => "Closing",
            HotspotPhase::Failed => "Failed",
        }
        .to_owned();
        let wifi_state = match state.wifi_state {
            crate::services::hotspot::HotspotWifiState::Idle => "Idle",
            crate::services::hotspot::HotspotWifiState::Connecting => "Connecting",
            crate::services::hotspot::HotspotWifiState::Connected => "Connected",
            crate::services::hotspot::HotspotWifiState::Failed => "Failed",
        }
        .to_owned();
        Self {
            device_id: state.device_id.clone(),
            phase,
            ssid: state.ssid.clone(),
            password: state.password.clone(),
            battery: state.battery,
            frequency_band: state.frequency_band,
            error_status: state.error_status,
            linked_device_numbers: state.linked_device_numbers,
            error_message: state.error_message.clone(),
            route_status: state.route_status,
            transport: state.transport.clone(),
            wifi_state,
            wifi_error: state.wifi_error.clone(),
            status_event_id: state.status_event_id,
            status_message: state.status_message.clone(),
        }
    }

    #[cfg(test)]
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
            error_message: val
                .get("error_message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            route_status: val
                .get("route_status")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            transport: val
                .get("transport")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            wifi_state: val
                .get("wifi_state")
                .and_then(Value::as_str)
                .unwrap_or("Idle")
                .to_owned(),
            wifi_error: val
                .get("wifi_error")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            status_event_id: val
                .get("status_event_id")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            status_message: val
                .get("status_message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        }
    }

    pub fn is_active(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Active")
    }

    pub fn is_opening(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Opening")
    }

    pub fn is_closing(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Closing")
    }

    pub fn is_failed(&self) -> bool {
        self.phase.eq_ignore_ascii_case("Failed")
    }

    pub fn is_active_or_opening(&self) -> bool {
        self.is_active() || self.is_opening()
    }

    pub fn is_wifi_connecting(&self) -> bool {
        self.wifi_state.eq_ignore_ascii_case("Connecting")
    }

    pub fn is_wifi_connected(&self) -> bool {
        self.wifi_state.eq_ignore_ascii_case("Connected")
    }

    pub fn is_wifi_failed(&self) -> bool {
        self.wifi_state.eq_ignore_ascii_case("Failed")
    }

    /// 仅在非 `Idle` 状态下展示热点卡片，避免关闭后仍残留“开启中”误导提示。
    pub fn should_show_card(&self) -> bool {
        self.is_active() || self.is_opening() || self.is_closing() || self.is_failed()
    }

    /// 返回面向用户的失败原因文案。
    pub fn display_error(&self) -> String {
        if let Some(msg) = self.error_message.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return msg.to_owned();
        }
        if let Some(status) = self.route_status {
            return crate::i18n::device::hotspot_route_rejected(status);
        }
        if let Some(code) = self.error_status.filter(|&c| c != 0) {
            return crate::i18n::device::hotspot_open_failed_code(code);
        }
        crate::i18n::device::hotspot_open_failed_generic().to_owned()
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
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecentAppView {
    pub device_id: String,
    pub package_name: String,
    pub app_name: String,
    pub sub_screen_enabled: bool,
    pub support_out_screen: bool,
    pub app_icon_path: Option<PathBuf>,
}

impl RecentAppView {
    /// 从强类型 [`UiRecentAppSnapshot`] 构造最近应用视图。
    pub(crate) fn from_snapshot_item(app: &UiRecentAppSnapshot) -> Self {
        let app_icon_path = app
            .app_icon_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self {
            device_id: app.device_id.clone(),
            package_name: app.package_name.clone(),
            app_name: app.app_name.clone(),
            sub_screen_enabled: app.sub_screen_enabled,
            support_out_screen: app.support_out_screen,
            app_icon_path,
        }
    }

    #[cfg(test)]
    pub fn from_json(val: &Value) -> Self {
        let app_icon_path = val
            .get("app_icon_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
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
