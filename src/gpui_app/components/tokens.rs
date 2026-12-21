//! 组件级色彩访问器与排版字阶常量。

use crate::gpui_app::theme::ThemePalette;

/// 辅助说明 / 徽章字号（11px）。
pub const FONT_XS: f32 = 11.0;
/// 常规正文 / 列表项字号（13.5px）。
pub const FONT_MD: f32 = 13.5;
/// 导航标题 / 表单行主标题字号（14.5px）。
pub const FONT_LG: f32 = 14.5;

pub fn card_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.card_bg
}

pub fn row_divider_color(palette: ThemePalette) -> gpui::Hsla {
    palette.row_divider
}

pub fn accent_tint_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.accent_bg
}

pub fn channel_badge_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.channel_badge_bg
}

pub fn subtle_button_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.subtle_btn_bg
}

pub fn subtle_button_hover_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.subtle_btn_hover
}
