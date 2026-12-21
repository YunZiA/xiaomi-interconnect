use gpui::{Hsla, WindowAppearance, rgb, rgba};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }
}

/// GNOME Libadwaita ("Resources / 资源") Color Palette:
/// - Sidebar: `#F0F0F2` (light) / `#242428` (dark), active nav pill `#DCDCE0` / `#36363C`
/// - Main view: `#FAFAFA` (light) / `#1C1C1F` (dark), borderless rows with subtle hover `#F0F0F2`
/// - Pastel mini-cards in sidebar with 2px colored bottom accent lines (Blue, Rose, Coral, Amber, Teal)
#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub bg_sidebar: Hsla,
    pub bg_canvas: Hsla,
    pub surface: Hsla,
    pub surface_elevated: Hsla,
    pub surface_hover: Hsla,
    pub surface_subtle: Hsla,
    pub nav_selected_bg: Hsla,
    pub border: Hsla,
    pub border_hover: Hsla,
    pub pill_active_shadow: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_bg: Hsla,
    pub switch_on: Hsla,
    pub connected: Hsla,
    pub connected_bg: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    pub info: Hsla,
    pub info_bg: Hsla,
    pub danger: Hsla,
    pub danger_bg: Hsla,
    // Libadwaita Resources-style pastel mini-card palettes (bg, bottom_line, text)
    pub pastel_blue_bg: Hsla,
    pub pastel_blue_line: Hsla,
    pub pastel_blue_fg: Hsla,
    pub pastel_rose_bg: Hsla,
    pub pastel_rose_line: Hsla,
    pub pastel_rose_fg: Hsla,
    pub pastel_amber_bg: Hsla,
    pub pastel_amber_line: Hsla,
    pub pastel_amber_fg: Hsla,
    pub pastel_teal_bg: Hsla,
    pub pastel_teal_line: Hsla,
    pub pastel_teal_fg: Hsla,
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
                surface_elevated: rgb(0x303036).into(),
                surface_hover: rgba(0xFFFFFF0A).into(),
                surface_subtle: rgba(0xFFFFFF12).into(),
                nav_selected_bg: rgba(0xFFFFFF16).into(),
                border: rgba(0xFFFFFF14).into(),
                border_hover: rgba(0xFFFFFF28).into(),
                pill_active_shadow: rgba(0x00000040).into(),
                text_primary: rgb(0xF6F6F7).into(),
                text_secondary: rgb(0x9E9EA6).into(),
                text_muted: rgb(0x72727A).into(),
                accent: rgb(0x3584E4).into(),
                accent_bg: rgba(0x3584E426).into(),
                switch_on: rgb(0x3584E4).into(),
                connected: rgb(0x33D17A).into(),
                connected_bg: rgba(0x33D17A22).into(),
                warning: rgb(0xF5C211).into(),
                warning_bg: rgba(0xF5C21122).into(),
                info: rgb(0x62A0EA).into(),
                info_bg: rgba(0x62A0EA22).into(),
                danger: rgb(0xE01B24).into(),
                danger_bg: rgba(0xE01B2428).into(),
                pastel_blue_bg: rgba(0x3584E424).into(),
                pastel_blue_line: rgb(0x62A0EA).into(),
                pastel_blue_fg: rgb(0x99C1F1).into(),
                pastel_rose_bg: rgba(0xC061CB24).into(),
                pastel_rose_line: rgb(0xDC8ADD).into(),
                pastel_rose_fg: rgb(0xE6A8E7).into(),
                pastel_amber_bg: rgba(0xE6610024).into(),
                pastel_amber_line: rgb(0xFF7800).into(),
                pastel_amber_fg: rgb(0xFFA348).into(),
                pastel_teal_bg: rgba(0x2EC27E24).into(),
                pastel_teal_line: rgb(0x33D17A).into(),
                pastel_teal_fg: rgb(0x8FF0A4).into(),
            }
        } else {
            Self {
                is_dark: false,
                bg_sidebar: rgb(0xF3F3F5).into(),
                bg_canvas: rgb(0xFAFAFA).into(),
                surface: rgb(0xF2F2F4).into(),
                surface_elevated: rgb(0xE6E6EA).into(),
                surface_hover: rgba(0x00000008).into(),
                surface_subtle: rgba(0x0000000B).into(),
                nav_selected_bg: rgb(0xE3E3E6).into(),
                border: rgb(0xDCDCE0).into(),
                border_hover: rgb(0xC4C4CA).into(),
                pill_active_shadow: rgba(0x00000012).into(),
                text_primary: rgb(0x242426).into(),
                text_secondary: rgb(0x5E5E64).into(),
                text_muted: rgb(0x8A8A92).into(),
                accent: rgb(0x1C71D8).into(),
                accent_bg: rgba(0x1C71D818).into(),
                switch_on: rgb(0x2EC27E).into(),
                connected: rgb(0x1C7D4D).into(),
                connected_bg: rgb(0xDCF0E5).into(),
                warning: rgb(0xB56800).into(),
                warning_bg: rgb(0xF5E6D3).into(),
                info: rgb(0x1C71D8).into(),
                info_bg: rgb(0xDCE7F2).into(),
                danger: rgb(0xB8283A).into(),
                danger_bg: rgb(0xF6E4E7).into(),
                pastel_blue_bg: rgb(0xDCE6F0).into(),
                pastel_blue_line: rgb(0x4A90D9).into(),
                pastel_blue_fg: rgb(0x234D78).into(),
                pastel_rose_bg: rgb(0xEDD8E6).into(),
                pastel_rose_line: rgb(0xB85D9C).into(),
                pastel_rose_fg: rgb(0x6E2B59).into(),
                pastel_amber_bg: rgb(0xF2E4D5).into(),
                pastel_amber_line: rgb(0xE08B3E).into(),
                pastel_amber_fg: rgb(0x7A4312).into(),
                pastel_teal_bg: rgb(0xDDECE6).into(),
                pastel_teal_line: rgb(0x2E9E6B).into(),
                pastel_teal_fg: rgb(0x1B5E3F).into(),
            }
        }
    }
}
