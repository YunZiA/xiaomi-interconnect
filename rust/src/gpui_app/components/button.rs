use gpui::{
    Div, ElementId, InteractiveElement, ParentElement, SharedString, Stateful, Styled, div,
    prelude::*, px, rgb,
};

use super::tokens::{accent_tint_bg, subtle_button_bg, subtle_button_hover_bg};
use crate::gpui_app::theme::ThemePalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Solid Xiaomi Blue (`#3478F6`), white text
    Primary,
    /// Soft blue tint (`#EBF2FF` / `rgba(0x3478F628)`), `#3478F6` text, solid blue on hover
    AccentTint,
    /// Subtle neutral button (`rgba(0x00000008)` / `rgba(0xFFFFFF12)`), secondary text
    Subtle,
    /// Danger tint (`palette.danger_bg`), `palette.danger` text
    DangerTint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonSize {
    /// Compact header/inline button (`h: 28px`, `px: 12px`, `text: 12px`, `rounded: 7px`)
    Sm,
    /// Standard row/card action button (`h: 30px`, `px: 12px`, `text: 12px`, `rounded: 7px`)
    Md,
    /// Primary card CTA button (`h: 32px`, `px: 16px`, `text: 12.5px`, `rounded: 8px`)
    Lg,
    /// Full-width form submit button (`h: 40px`, `px: 20px`, `text: 14.5px`, `rounded: 8px`)
    Xl,
}

/// Interactive single-line button (`Stateful<Div>`) with guaranteed `.flex_shrink_0()`
/// and `.whitespace_nowrap()` so CJK labels never wrap onto two lines.
pub fn ui_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    palette: ThemePalette,
) -> Stateful<Div> {
    let (h_px, px_val, radius_px, font_px, weight) = match size {
        ButtonSize::Sm => (28.0, 12.0, 7.0, 12.0, gpui::FontWeight::MEDIUM),
        ButtonSize::Md => (30.0, 12.0, 7.0, 12.0, gpui::FontWeight::MEDIUM),
        ButtonSize::Lg => (32.0, 16.0, 8.0, 12.5, gpui::FontWeight::MEDIUM),
        ButtonSize::Xl => (40.0, 20.0, 8.0, 14.5, gpui::FontWeight::BOLD),
    };

    let (bg_col, fg_col): (gpui::Hsla, gpui::Hsla) = match variant {
        ButtonVariant::Primary => (rgb(0x3478F6).into(), gpui::white().into()),
        ButtonVariant::AccentTint => (accent_tint_bg(palette), rgb(0x3478F6).into()),
        ButtonVariant::Subtle => (subtle_button_bg(palette), palette.text_secondary),
        ButtonVariant::DangerTint => (palette.danger_bg, palette.danger),
    };

    let subtle_hover = subtle_button_hover_bg(palette);

    div()
        .id(id)
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(h_px))
        .px(px(px_val))
        .rounded(px(radius_px))
        .bg(bg_col)
        .cursor_pointer()
        .hover(move |s| match variant {
            ButtonVariant::Primary => s.bg(rgb(0x2868E6)),
            ButtonVariant::AccentTint => s.bg(rgb(0x3478F6)).text_color(gpui::white()),
            ButtonVariant::Subtle => s.bg(subtle_hover),
            ButtonVariant::DangerTint => s.opacity(0.88),
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px))
        .font_weight(weight)
        .text_color(fg_col)
        .child(label.into())
}

/// Non-interactive (or parent-clickable) button visual used inside clickable cards.
pub fn ui_button_label(
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    hover_fill_accent: bool,
    palette: ThemePalette,
) -> Div {
    let (h_px, px_val, radius_px, font_px, weight) = match size {
        ButtonSize::Sm => (28.0, 12.0, 7.0, 12.0, gpui::FontWeight::MEDIUM),
        ButtonSize::Md => (30.0, 12.0, 7.0, 12.0, gpui::FontWeight::MEDIUM),
        ButtonSize::Lg => (32.0, 16.0, 8.0, 12.5, gpui::FontWeight::MEDIUM),
        ButtonSize::Xl => (40.0, 20.0, 8.0, 14.5, gpui::FontWeight::BOLD),
    };

    let (bg_col, fg_col): (gpui::Hsla, gpui::Hsla) = match variant {
        ButtonVariant::Primary => (rgb(0x3478F6).into(), gpui::white().into()),
        ButtonVariant::AccentTint => (accent_tint_bg(palette), rgb(0x3478F6).into()),
        ButtonVariant::Subtle => (subtle_button_bg(palette), palette.text_secondary),
        ButtonVariant::DangerTint => (palette.danger_bg, palette.danger),
    };

    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(h_px))
        .px(px(px_val))
        .rounded(px(radius_px))
        .bg(bg_col)
        .when(hover_fill_accent, |b| {
            b.hover(|s| s.bg(rgb(0x3478F6)).text_color(gpui::white()))
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px))
        .font_weight(weight)
        .text_color(fg_col)
        .child(label.into())
}
