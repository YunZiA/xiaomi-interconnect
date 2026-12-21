//! 组件级色彩访问器、全局布局尺寸常量与排版字阶常量。

use crate::gpui_app::theme::ThemePalette;

/// 主导航与相册可用宽度计算共用的侧栏宽度（逻辑像素）。
pub const SIDEBAR_WIDTH_PX: f32 = 174.0;
/// 常规页顶栏与悬浮窗口控制区高度（逻辑像素）。
pub const HEADER_HEIGHT_PX: f32 = 44.0;
/// 设备互联首页在标题上下保留更多拖动空间。
pub const DEVICE_HEADER_HEIGHT_PX: f32 = 68.0;
/// 右上角三枚悬浮窗口控制键的安全右侧边距（`112px`）。
pub const WIN_CONTROLS_SAFE_RIGHT_PX: f32 = 112.0;

/// 辅助说明 / 徽章字号（11px）。
pub const FONT_XS: f32 = 11.0;
/// 常规正文 / 列表项字号（13.5px）。
pub const FONT_MD: f32 = 13.5;
/// 导航标题 / 表单行主标题字号（14.5px）。
pub const FONT_LG: f32 = 14.5;

/// 紧凑辅助文字及常规说明文字字号。
pub const FONT_CAPTION_COMPACT: f32 = 11.5;
pub const FONT_CAPTION: f32 = 12.0;
/// 小型、紧凑和较大正文层级，保持现有布局字阶。
pub const FONT_BODY_SM: f32 = 12.5;
pub const FONT_BODY_COMPACT: f32 = 13.0;
pub const FONT_BODY_LG: f32 = 14.0;
pub const FONT_TITLE: f32 = 15.0;
pub const FONT_DEVICE_NAME: f32 = 15.5;
pub const FONT_PAGE_TITLE: f32 = 19.0;

/// 圆角尺寸阶梯（单位为像素）；优先使用对应控件及卡片的公共原语。
pub const RADIUS_XS: f32 = 4.0;
pub const RADIUS_SM: f32 = 6.0;
pub const RADIUS_CONTROL: f32 = 7.0;
pub const RADIUS_MD: f32 = 8.0;
pub const RADIUS_CARD_SM: f32 = 10.0;
pub const RADIUS_CARD: f32 = 12.0;
pub const RADIUS_CARD_LG: f32 = 14.0;
pub const RADIUS_DIALOG: f32 = 16.0;

pub fn card_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.card_bg
}

pub fn accent_tint_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.accent_bg
}

pub fn subtle_button_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.subtle_btn_bg
}

pub fn subtle_button_hover_bg(palette: ThemePalette) -> gpui::Hsla {
    palette.subtle_btn_hover
}
