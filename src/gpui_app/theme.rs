//! 界面主题模式（跟随系统 / 浅色 / 深色）、持久化读写与语义化色板定义。

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(not(test))]
use std::{path::PathBuf, sync::OnceLock};

use gpui::{rgb, rgba, Hsla, WindowAppearance};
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
            Self::System => crate::i18n::tr("跟随系统", "System"),
            Self::Light => crate::i18n::tr("浅色", "Light"),
            Self::Dark => crate::i18n::tr("深色", "Dark"),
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

#[derive(Default, Serialize, Deserialize)]
struct UiPrefsFile {
    #[serde(default)]
    theme_mode: String,
}

static CURRENT_THEME_MODE: AtomicU8 = AtomicU8::new(0);
#[cfg(not(test))]
static THEME_PREFS_PATH: OnceLock<PathBuf> = OnceLock::new();

fn read_theme_mode(path: &Path) -> ThemeMode {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UiPrefsFile>(&bytes).ok())
        .map_or(ThemeMode::System, |prefs| {
            ThemeMode::from_key(&prefs.theme_mode)
        })
}

fn write_theme_mode(path: &Path, mode: ThemeMode) -> anyhow::Result<()> {
    let payload = UiPrefsFile {
        theme_mode: mode.as_key().to_string(),
    };
    crate::host::atomic_file::write(path, &serde_json::to_vec_pretty(&payload)?)?;
    Ok(())
}

/// UI 启动时注入所属数据目录，一次性加载主题；渲染阶段只读内存。
pub(super) fn initialize_theme_preferences(data_dir: &Path) {
    #[cfg(test)]
    let _ = data_dir;
    #[cfg(not(test))]
    {
        THEME_PREFS_PATH.get_or_init(|| {
            let path = data_dir.join("ui_prefs.json");
            CURRENT_THEME_MODE.store(read_theme_mode(&path).to_u8(), Ordering::Release);
            path
        });
    }
}

/// 获取当前全局生效的主题模式（供独立弹窗、输入框等无工作台引用的组件统一读取）。
pub fn current_theme_mode() -> ThemeMode {
    ThemeMode::from_u8(CURRENT_THEME_MODE.load(Ordering::Acquire))
}

/// 更新当前主题模式并持久化写入 `ui_prefs.json`。
pub fn set_current_theme_mode(mode: ThemeMode) {
    CURRENT_THEME_MODE.store(mode.to_u8(), Ordering::Release);
    #[cfg(not(test))]
    if let Some(path) = THEME_PREFS_PATH.get() {
        if let Err(error) = write_theme_mode(path, mode) {
            tracing::warn!(%error, "保存界面主题偏好失败");
        }
    }
}

/// 统一语义色板（融合 GNOME Libadwaita 层次感与小米澎湃蓝品牌强调色）：
/// - 主导航与设置侧栏共用浅色的白色 `elevated_bg` 和深色的 `bg_sidebar`。
/// - 主画布：`#FAFAFA`（浅色）/ `#1B1B1E`（深色）
/// - 强调色：统一使用澎湃蓝体系（文字/线框在深色下提亮以保证对比度，实心按钮保持 `#3478F6`）
#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub bg_sidebar: Hsla,
    pub bg_canvas: Hsla,
    /// 互联业务列表的画布与工具栏底色。内容卡片使用 elevated_bg。
    pub list_canvas: Hsla,
    pub list_control: Hsla,
    pub surface: Hsla,
    pub card_bg: Hsla,
    pub elevated_bg: Hsla,
    pub input_bg: Hsla,
    pub surface_hover: Hsla,
    pub surface_subtle: Hsla,
    /// 侧栏当前项的半透明选中层，叠在当前主题的侧栏底色上。
    pub selection_overlay: Hsla,
    /// 文件悬停的投送目标使用独立的底色和文字色，避免影响常规选中态。
    pub drop_tint: Hsla,
    pub drop_label: Hsla,
    pub border: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub device_connection: Hsla,
    pub accent: Hsla,
    pub accent_solid: Hsla,
    pub accent_hover: Hsla,
    pub accent_bg: Hsla,
    pub subtle_btn_bg: Hsla,
    pub subtle_btn_hover: Hsla,
    pub win_ctrl_bg: Hsla,
    pub win_ctrl_hover: Hsla,
    pub switch_off_bg: Hsla,
    pub connected: Hsla,
    pub connected_bg: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    /// 警告底色上的高对比度文字与图标前景色（浅/深色主题下均满足 WCAG AA ≥ 4.5:1）。
    pub warning_fg: Hsla,
    pub danger: Hsla,
    pub danger_bg: Hsla,
    // 侧边栏与头像语义色
    pub sidebar_title: Hsla,
    pub sidebar_item_hover_bg: Hsla,
    pub sidebar_item_fg: Hsla,
    pub sidebar_item_icon_fg: Hsla,
    pub avatar_placeholder_bg: Hsla,
    // 登录页语义色（小米澎湃灰画布独立白块）
    pub login_bg: Hsla,
    /// 登录输入框的柔和填充底色。
    pub login_input_bg: Hsla,
    /// 登录输入框悬停态填充底色。
    pub login_input_hover_bg: Hsla,
    /// 登录输入框聚焦态填充底色。
    pub login_input_focus_bg: Hsla,
    /// 登录输入框聚焦时的柔和蓝晕外光。
    pub login_focus_ring: Hsla,
    pub login_title: Hsla,
    pub login_link: Hsla,
    pub login_subtle: Hsla,
    /// 未勾选圆形复选框描边。
    pub login_checkbox_border: Hsla,
    /// 二维码卡片底色（深浅主题均保持纯白以确保高对比度与标准静区）。
    pub qr_surface: Hsla,
    /// 二维码失效或异常时的半透明遮罩层。
    pub qr_overlay_scrim: Hsla,
    // 控件、浮层、遮罩与状态指示语义色
    pub progress_track_bg: Hsla,
    pub segmented_active_bg: Hsla,
    pub scrim_light: Hsla,
    pub media_badge_scrim: Hsla,
    pub media_video_scrim: Hsla,
    pub toast_bg: Hsla,
    pub drag_over_bg: Hsla,
    pub floating_panel_bg: Hsla,
    pub nav_circle_bg: Hsla,
    pub scrollbar_thumb: Hsla,
    pub favorite_star: Hsla,
    pub offline_dot: Hsla,
    // 地图与标点语义色
    pub map_online_dot: Hsla,
    pub map_pin_offline: Hsla,
    pub map_canvas_bg: Hsla,
    pub map_loading_scrim: Hsla,
    pub map_grid_line: Hsla,
    pub map_accuracy_fill: Hsla,
    pub map_accuracy_border: Hsla,
    // 统一阴影层级
    pub shadow_sm: Hsla,
    pub shadow_md: Hsla,
    pub shadow_lg: Hsla,
    pub shadow_pin: Hsla,
    // 云笔记富文本语义色
    pub note_task_checked: Hsla,
    pub note_task_check_fg: Hsla,
    pub note_link: Hsla,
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
                bg_sidebar: rgb(0x232327).into(),
                bg_canvas: rgb(0x1B1B1E).into(),
                list_canvas: rgb(0x1B1B1E).into(),
                list_control: rgb(0x313136).into(),
                surface: rgb(0x28282C).into(),
                card_bg: rgb(0x28282B).into(),
                elevated_bg: rgb(0x2C2C30).into(),
                input_bg: rgb(0x28282C).into(),
                surface_hover: rgba(0xFFFFFF0D).into(),
                surface_subtle: rgba(0xFFFFFF0A).into(),
                selection_overlay: rgba(0xFFFFFF1A).into(),
                drop_tint: rgb(0xFF6900).into(),
                drop_label: rgb(0xFFC693).into(),
                border: rgba(0xFFFFFF0D).into(),
                text_primary: rgb(0xF6F6F7).into(),
                text_secondary: rgb(0xA0A0A8).into(),
                text_muted: rgb(0x76767E).into(),
                device_connection: rgb(0xABABB3).into(),
                accent: rgb(0x4C8DFF).into(),
                accent_solid: rgb(0x3478F6).into(),
                accent_hover: rgb(0x2868E6).into(),
                accent_bg: rgba(0x3478F628).into(),
                subtle_btn_bg: rgba(0xFFFFFF12).into(),
                subtle_btn_hover: rgba(0xFFFFFF1E).into(),
                win_ctrl_bg: gpui::transparent_black(),
                win_ctrl_hover: rgba(0xFFFFFF18).into(),
                switch_off_bg: rgb(0x48484E).into(),
                connected: rgb(0x33D17A).into(),
                connected_bg: rgba(0x34C75924).into(),
                warning: rgb(0xFFB340).into(),
                warning_bg: rgba(0xFF9F0A26).into(),
                warning_fg: rgb(0xFCD34D).into(),
                danger: rgb(0xF05252).into(),
                danger_bg: rgba(0xE01B2428).into(),
                sidebar_title: rgb(0xF5F5F7).into(),
                sidebar_item_hover_bg: rgba(0xFFFFFF0C).into(),
                sidebar_item_fg: rgb(0xB0B0B4).into(),
                sidebar_item_icon_fg: rgb(0xB0B0B4).into(),
                avatar_placeholder_bg: rgb(0x55555C).into(),
                login_bg: rgb(0x141416).into(),
                login_input_bg: rgb(0x222227).into(),
                login_input_hover_bg: rgb(0x292930).into(),
                login_input_focus_bg: rgb(0x1E1F25).into(),
                login_focus_ring: rgba(0x4C8DFF2C).into(),
                login_title: rgb(0xF5F5F7).into(),
                login_link: rgb(0x5A9BFF).into(),
                login_subtle: rgb(0x8E9099).into(),
                login_checkbox_border: rgb(0x565862).into(),
                qr_surface: rgb(0xFFFFFF).into(),
                qr_overlay_scrim: rgba(0xFFFFFFEB).into(),
                progress_track_bg: rgba(0xFFFFFF18).into(),
                segmented_active_bg: rgba(0xFFFFFF1E).into(),
                scrim_light: rgba(0x00000038).into(),
                media_badge_scrim: rgba(0x00000073).into(),
                media_video_scrim: rgba(0x00000080).into(),
                toast_bg: rgba(0x26262AE8).into(),
                drag_over_bg: rgba(0x3478F618).into(),
                floating_panel_bg: rgba(0x1E222AE8).into(),
                nav_circle_bg: rgba(0x2C2C2ECC).into(),
                scrollbar_thumb: rgba(0x8E8E936E).into(),
                favorite_star: rgb(0xF59E0B).into(),
                offline_dot: rgb(0x9CA3AF).into(),
                map_online_dot: rgb(0x34D399).into(),
                map_pin_offline: rgb(0x6B7280).into(),
                map_canvas_bg: rgb(0x181C24).into(),
                map_loading_scrim: rgba(0x181C24B8).into(),
                map_grid_line: rgba(0xFFFFFF0D).into(),
                map_accuracy_fill: rgba(0x3478F620).into(),
                map_accuracy_border: rgba(0x3478F658).into(),
                shadow_sm: rgba(0x00000014).into(),
                shadow_md: rgba(0x00000024).into(),
                shadow_lg: rgba(0x00000030).into(),
                shadow_pin: rgba(0x00000044).into(),
                note_task_checked: rgb(0xF5AC21).into(),
                note_task_check_fg: rgb(0xFFFFFF).into(),
                note_link: rgb(0x5A9BFF).into(),
            }
        } else {
            Self {
                is_dark: false,
                bg_sidebar: rgb(0xF2F3F5).into(),
                bg_canvas: rgb(0xFAFAFA).into(),
                list_canvas: rgb(0xF4F5F7).into(),
                list_control: rgb(0xE9EAEE).into(),
                surface: rgb(0xF2F2F4).into(),
                card_bg: rgb(0xF4F4F5).into(),
                elevated_bg: rgb(0xFFFFFF).into(),
                input_bg: rgb(0xEFEFF1).into(),
                surface_hover: rgba(0x00000009).into(),
                surface_subtle: rgba(0x00000006).into(),
                selection_overlay: rgba(0x18181C14).into(),
                drop_tint: rgb(0xFF6900).into(),
                drop_label: rgb(0xA43A00).into(),
                border: rgb(0xE5E5E8).into(),
                text_primary: rgb(0x202022).into(),
                text_secondary: rgb(0x5E5E64).into(),
                text_muted: rgb(0x8A8A92).into(),
                device_connection: rgb(0x77787B).into(),
                accent: rgb(0x3478F6).into(),
                accent_solid: rgb(0x3478F6).into(),
                accent_hover: rgb(0x2868E6).into(),
                accent_bg: rgb(0xEBF2FF).into(),
                subtle_btn_bg: rgba(0x00000008).into(),
                subtle_btn_hover: rgba(0x00000012).into(),
                win_ctrl_bg: gpui::transparent_black(),
                win_ctrl_hover: rgba(0x00000010).into(),
                switch_off_bg: rgb(0xDCDCE0).into(),
                connected: rgb(0x1C7D4D).into(),
                connected_bg: rgba(0x34C7591A).into(),
                warning: rgb(0xD97706).into(),
                warning_bg: rgb(0xFEF3C7).into(),
                warning_fg: rgb(0x92400E).into(),
                danger: rgb(0xC82838).into(),
                danger_bg: rgb(0xF6E4E7).into(),
                sidebar_title: rgb(0x1B1D1F).into(),
                sidebar_item_hover_bg: rgb(0xF4F4F5).into(),
                sidebar_item_fg: rgb(0x303136).into(),
                sidebar_item_icon_fg: rgb(0x58585A).into(),
                avatar_placeholder_bg: rgb(0xDFDFE3).into(),
                login_bg: rgb(0xF4F5F7).into(),
                login_input_bg: rgb(0xFFFFFF).into(),
                login_input_hover_bg: rgb(0xFBFBFC).into(),
                login_input_focus_bg: rgb(0xFFFFFF).into(),
                login_focus_ring: rgba(0x3478F622).into(),
                login_title: rgb(0x141518).into(),
                login_link: rgb(0x3478F6).into(),
                login_subtle: rgb(0x868992).into(),
                login_checkbox_border: rgb(0xC5C8D0).into(),
                qr_surface: rgb(0xFFFFFF).into(),
                qr_overlay_scrim: rgba(0xFFFFFFEB).into(),
                progress_track_bg: rgba(0x00000012).into(),
                segmented_active_bg: rgb(0xFFFFFF).into(),
                scrim_light: rgba(0x00000038).into(),
                media_badge_scrim: rgba(0x00000073).into(),
                media_video_scrim: rgba(0x00000080).into(),
                toast_bg: rgba(0x1D1D20E6).into(),
                drag_over_bg: rgba(0x3478F614).into(),
                floating_panel_bg: rgba(0xFFFFFFF0).into(),
                nav_circle_bg: rgba(0xF5F5F5D9).into(),
                scrollbar_thumb: rgba(0x8E8E936E).into(),
                favorite_star: rgb(0xF59E0B).into(),
                offline_dot: rgb(0x9CA3AF).into(),
                map_online_dot: rgb(0x34D399).into(),
                map_pin_offline: rgb(0x6B7280).into(),
                map_canvas_bg: rgb(0xE8EEF5).into(),
                map_loading_scrim: rgba(0xFFFFFFB8).into(),
                map_grid_line: rgba(0x0000000C).into(),
                map_accuracy_fill: rgba(0x3478F620).into(),
                map_accuracy_border: rgba(0x3478F658).into(),
                shadow_sm: rgba(0x00000014).into(),
                shadow_md: rgba(0x00000024).into(),
                shadow_lg: rgba(0x00000030).into(),
                shadow_pin: rgba(0x00000044).into(),
                note_task_checked: rgb(0xF5AC21).into(),
                note_task_check_fg: rgb(0xFFFFFF).into(),
                note_link: rgb(0x3687ED).into(),
            }
        }
    }
}

/// 将云笔记文档中的 RGBA 荧光笔色值转换为适配当前文字明度的背景色。
pub fn note_highlight_bg(rgba_value: u32, text_color: Hsla) -> Hsla {
    if text_color.l > 0.55 {
        Hsla::from(rgba(rgba_value)).opacity(0.34)
    } else {
        rgba(rgba_value).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_overlay_remains_neutral_and_more_distinct_than_hover() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let palette = ThemePalette::resolve(mode, WindowAppearance::Light);
            let overlay = palette.selection_overlay;
            assert!(overlay.a > 0.0 && overlay.a < 1.0);
            let sidebar = if palette.is_dark {
                palette.bg_sidebar
            } else {
                palette.elevated_bg
            };
            let selected = sidebar.blend(overlay);
            let hovered = sidebar.blend(palette.sidebar_item_hover_bg);
            assert!(selected.s < 0.1);
            if palette.is_dark {
                assert!(selected.l > hovered.l);
            } else {
                assert!(selected.l < hovered.l);
            }
        }
    }

    #[test]
    fn theme_preferences_are_scoped_and_replace_existing_file() {
        let root = std::env::temp_dir().join(format!("theme-fixture-{}", uuid::Uuid::new_v4()));
        let first = root.join("first/ui_prefs.json");
        let second = root.join("second/ui_prefs.json");
        assert_eq!(read_theme_mode(&first), ThemeMode::System);
        write_theme_mode(&first, ThemeMode::Dark).unwrap();
        write_theme_mode(&second, ThemeMode::Light).unwrap();
        write_theme_mode(&first, ThemeMode::System).unwrap();
        assert_eq!(read_theme_mode(&first), ThemeMode::System);
        assert_eq!(read_theme_mode(&second), ThemeMode::Light);
        assert_eq!(fs::read_dir(first.parent().unwrap()).unwrap().count(), 1);
        let _ = fs::remove_dir_all(root);
    }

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

    fn srgb_channel_to_linear(c: f32) -> f64 {
        let c = f64::from(c.clamp(0.0, 1.0));
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(color: gpui::Rgba) -> f64 {
        0.2126 * srgb_channel_to_linear(color.r)
            + 0.7152 * srgb_channel_to_linear(color.g)
            + 0.0722 * srgb_channel_to_linear(color.b)
    }

    fn wcag_contrast_ratio(fg: Hsla, bg: Hsla) -> f64 {
        let l1 = relative_luminance(fg.to_rgb());
        let l2 = relative_luminance(bg.to_rgb());
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn warning_fg_meets_wcag_aa_contrast_on_warning_bg() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let palette = ThemePalette::resolve(mode, WindowAppearance::Light);
            let effective_bg = palette.elevated_bg.blend(palette.warning_bg);
            let ratio = wcag_contrast_ratio(palette.warning_fg, effective_bg);
            assert!(
                ratio >= 4.5,
                "warning_fg contrast ratio {ratio:.2} < 4.5 for mode {mode:?}"
            );
        }
    }
}
