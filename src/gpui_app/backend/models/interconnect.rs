//! 热点与最近应用视图。

use super::*;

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
        Self {
            device_id: state.device_id.clone(),
            phase,
            ssid: state.ssid.clone(),
            password: state.password.clone(),
            battery: state.battery,
            frequency_band: state.frequency_band,
            error_status: state.error_status,
            linked_device_numbers: state.linked_device_numbers,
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
