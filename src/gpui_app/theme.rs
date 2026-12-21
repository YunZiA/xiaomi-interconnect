//! 界面主题模式（跟随系统 / 浅色 / 深色）、持久化读写与语义化色板定义。

#[cfg(not(test))]
use std::fs;
#[cfg(not(test))]
use std::path::PathBuf;
#[cfg(not(test))]
use std::sync::Once;
use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{Hsla, WindowAppearance, rgb, rgba};
#[cfg(not(test))]
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }

    fn as_key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn from_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }
}

#[cfg(not(test))]
#[derive(Default, Serialize, Deserialize)]
struct UiPrefsFile {
    #[serde(default)]
    theme_mode: String,
}

static CURRENT_THEME_MODE: AtomicU8 = AtomicU8::new(0);
#[cfg(not(test))]
static THEME_PREFS_INIT: Once = Once::new();

#[cfg(not(test))]
fn ui_prefs_path() -> PathBuf {
    crate::paths::default_data_directory().join("ui_prefs.json")
}

/// 读取用户已保存的主题模式并同步到进程内全局原子状态。
pub fn load_saved_theme_mode() -> ThemeMode {
    #[cfg(test)]
    {
        return ThemeMode::from_u8(CURRENT_THEME_MODE.load(Ordering::Acquire));
    }
    #[cfg(not(test))]
    {
        THEME_PREFS_INIT.call_once(|| {
            if let Ok(bytes) = fs::read(ui_prefs_path()) {
                if let Ok(prefs) = serde_json::from_slice::<UiPrefsFile>(&bytes) {
                    let mode = ThemeMode::from_key(&prefs.theme_mode);
                    CURRENT_THEME_MODE.store(mode.to_u8(), Ordering::Release);
                }
            }
        });
        ThemeMode::from_u8(CURRENT_THEME_MODE.load(Ordering::Acquire))
    }
}

/// 获取当前全局生效的主题模式（供独立弹窗、输入框等无工作台引用的组件统一读取）。
pub fn current_theme_mode() -> ThemeMode {
    load_saved_theme_mode()
}

/// 更新当前主题模式并持久化写入 `ui_prefs.json`。
pub fn set_current_theme_mode(mode: ThemeMode) {
    #[cfg(not(test))]
    let _ = load_saved_theme_mode();
    CURRENT_THEME_MODE.store(mode.to_u8(), Ordering::Release);
    #[cfg(not(test))]
    {
        let path = ui_prefs_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = UiPrefsFile {
            theme_mode: mode.as_key().to_owned(),
        };
        if let Ok(json) = serde_json::to_vec_pretty(&payload) {
            let _ = fs::write(path, json);
        }
    }
}

/// 统一语义色板（融合 GNOME Libadwaita 层次感与小米澎湃蓝品牌强调色）：
/// - 侧边栏：`#F3F3F5`（浅色）/ `#26262A`（深色）
/// - 主画布：`#FAFAFA`（浅色）/ `#1D1D20`（深色）
/// - 强调色：统一使用澎湃蓝体系（文字/线框在深色下提亮以保证对比度，实心按钮保持 `#3478F6`）
#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub bg_sidebar: Hsla,
    pub bg_canvas: Hsla,
    pub surface: Hsla,
    pub card_bg: Hsla,
    pub elevated_bg: Hsla,
    pub input_bg: Hsla,
    pub surface_hover: Hsla,
    pub surface_subtle: Hsla,
    pub border: Hsla,
    pub row_divider: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_solid: Hsla,
    pub accent_hover: Hsla,
    pub accent_bg: Hsla,
    pub channel_badge_bg: Hsla,
    pub subtle_btn_bg: Hsla,
    pub subtle_btn_hover: Hsla,
    pub win_ctrl_bg: Hsla,
    pub win_ctrl_hover: Hsla,
    pub switch_off_bg: Hsla,
    pub connected: Hsla,
    pub connected_bg: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    pub danger: Hsla,
    pub danger_bg: Hsla,
}

impl ThemePalette {
    pub fn resolve(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        let is_dark = match mode {
            ThemeMode::System => matches!(
                appearance,
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        };

        if is_dark {
            Self {
                is_dark: true,
                bg_sidebar: rgb(0x26262A).into(),
                bg_canvas: rgb(0x1D1D20).into(),
                surface: rgb(0x28282C).into(),
                card_bg: rgb(0x28282B).into(),
                elevated_bg: rgb(0x2C2C30).into(),
                input_bg: rgb(0x28282C).into(),
                surface_hover: rgba(0xFFFFFF0A).into(),
                surface_subtle: rgba(0xFFFFFF12).into(),
                border: rgba(0xFFFFFF14).into(),
                row_divider: rgba(0xFFFFFF10).into(),
                text_primary: rgb(0xF6F6F7).into(),
                text_secondary: rgb(0xA0A0A8).into(),
                text_muted: rgb(0x76767E).into(),
                accent: rgb(0x4C8DFF).into(),
                accent_solid: rgb(0x3478F6).into(),
                accent_hover: rgb(0x2868E6).into(),
                accent_bg: rgba(0x3478F628).into(),
                channel_badge_bg: rgba(0x3478F624).into(),
                subtle_btn_bg: rgba(0xFFFFFF12).into(),
                subtle_btn_hover: rgba(0xFFFFFF1E).into(),
                win_ctrl_bg: rgba(0xFFFFFF14).into(),
                win_ctrl_hover: rgba(0xFFFFFF24).into(),
                switch_off_bg: rgb(0x48484E).into(),
                connected: rgb(0x33D17A).into(),
                connected_bg: rgba(0x34C75924).into(),
                warning: rgb(0xFFB340).into(),
                warning_bg: rgba(0xFF9F0A26).into(),
                danger: rgb(0xF05252).into(),
                danger_bg: rgba(0xE01B2428).into(),
            }
        } else {
            Self {
                is_dark: false,
                bg_sidebar: rgb(0xF3F3F5).into(),
                bg_canvas: rgb(0xFAFAFA).into(),
                surface: rgb(0xF2F2F4).into(),
                card_bg: rgb(0xF4F4F5).into(),
                elevated_bg: rgb(0xFFFFFF).into(),
                input_bg: rgb(0xEFEFF1).into(),
                surface_hover: rgba(0x00000008).into(),
                surface_subtle: rgba(0x0000000B).into(),
                border: rgb(0xDCDCE0).into(),
                row_divider: rgb(0xE6E6E8).into(),
                text_primary: rgb(0x202022).into(),
                text_secondary: rgb(0x5E5E64).into(),
                text_muted: rgb(0x8A8A92).into(),
                accent: rgb(0x3478F6).into(),
                accent_solid: rgb(0x3478F6).into(),
                accent_hover: rgb(0x2868E6).into(),
                accent_bg: rgb(0xEBF2FF).into(),
                channel_badge_bg: rgba(0x3478F614).into(),
                subtle_btn_bg: rgba(0x00000008).into(),
                subtle_btn_hover: rgba(0x00000012).into(),
                win_ctrl_bg: rgb(0xE7E7E7).into(),
                win_ctrl_hover: rgb(0xDADADA).into(),
                switch_off_bg: rgb(0xDCDCE0).into(),
                connected: rgb(0x1C7D4D).into(),
                connected_bg: rgba(0x34C7591A).into(),
                warning: rgb(0xD97706).into(),
                warning_bg: rgb(0xFEF3C7).into(),
                danger: rgb(0xC82838).into(),
                danger_bg: rgb(0xF6E4E7).into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_key_roundtrip_and_atomic_sync() {
        for mode in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::from_key(mode.as_key()), mode);
            set_current_theme_mode(mode);
            assert_eq!(current_theme_mode(), mode);
        }
        set_current_theme_mode(ThemeMode::System);
        let dark = ThemePalette::resolve(ThemeMode::Dark, WindowAppearance::Light);
        let light = ThemePalette::resolve(ThemeMode::Light, WindowAppearance::Dark);
        assert!(dark.is_dark);
        assert!(!light.is_dark);
    }
}
