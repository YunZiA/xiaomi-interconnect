use gpui::{ rgb, rgba };

use crate::gpui_app::theme::ThemePalette;

pub fn card_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgb(0x28282B).into()
    } else {
        rgb(0xF4F4F5).into()
    }
}

pub fn row_divider_color(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0xFFFFFF10).into()
    } else {
        rgb(0xE6E6E8).into()
    }
}

pub fn accent_tint_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0x3478F628).into()
    } else {
        rgb(0xEBF2FF).into()
    }
}

pub fn channel_badge_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0x3478F624).into()
    } else {
        rgba(0x3478F614).into()
    }
}

pub fn subtle_button_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0xFFFFFF12).into()
    } else {
        rgba(0x00000008).into()
    }
}

pub fn subtle_button_hover_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0xFFFFFF1E).into()
    } else {
        rgba(0x00000012).into()
    }
}

pub fn icon_container_bg(palette: ThemePalette) -> gpui::Hsla {
    if palette.is_dark {
        rgba(0xFFFFFF0A).into()
    } else {
        rgba(0x00000005).into()
    }
}
