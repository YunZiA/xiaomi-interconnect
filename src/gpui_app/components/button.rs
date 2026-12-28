use crate::gpui_app::components::tokens::{
    FONT_BODY_SM, FONT_CAPTION, FONT_LG, RADIUS_CARD_SM, RADIUS_CONTROL, RADIUS_MD,
};
use gpui::{
    div, prelude::*, px, svg, Div, ElementId, Hsla, InteractiveElement, ParentElement,
    SharedString, Stateful, Styled,
};

use super::tokens::{accent_tint_bg, subtle_button_bg, subtle_button_hover_bg};
use crate::gpui_app::theme::ThemePalette;

/// 工具栏悬停提示，既可显示操作名称，也可显示当前设备的动态信息。
pub(crate) struct ToolHint(pub SharedString, pub ThemePalette);

impl Render for ToolHint {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "toolbar-hint".into())
            .px_2()
            .py_1()
            .rounded(px(RADIUS_CONTROL))
            .bg(self.1.toast_bg)
            .text_color(gpui::white())
            .text_size(px(FONT_CAPTION))
            .child(self.0.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    /// 实心澎湃蓝（`#3478F6`），白色文字
    Primary,
    /// 浅蓝底色（`palette.accent_bg`），蓝色文字，悬停转为实心蓝
    AccentTint,
    /// 柔和中性按钮（`palette.subtle_btn_bg`），次级文字色
    Subtle,
    /// 无底色幽灵按钮，悬停浮现柔和中性底色
    Ghost,
    /// 危险操作浅红按钮（`palette.danger_bg` / `palette.danger`）
    DangerTint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonSize {
    /// 紧凑顶栏/内联按钮（`h: 28px`, `px: 12px`, `text: 12px`, `rounded: 7px`）
    Sm,
    /// 标准行内/卡片按钮（`h: 30px`, `px: 12px`, `text: 12px`, `rounded: 7px`）
    Md,
    /// 卡片主行动按钮（`h: 32px`, `px: 16px`, `text: 12.5px`, `rounded: 8px`）
    Lg,
    /// 全宽表单提交按钮（`h: 40px`, `px: 20px`, `text: 14.5px`, `rounded: 10px`）
    Xl,
}

impl ButtonSize {
    fn dimensions(self) -> (f32, f32, f32, f32, gpui::FontWeight) {
        match self {
            Self::Sm => (
                28.0,
                12.0,
                RADIUS_CONTROL,
                FONT_CAPTION,
                gpui::FontWeight::MEDIUM,
            ),
            Self::Md => (
                30.0,
                12.0,
                RADIUS_CONTROL,
                FONT_CAPTION,
                gpui::FontWeight::MEDIUM,
            ),
            Self::Lg => (
                32.0,
                16.0,
                RADIUS_MD,
                FONT_BODY_SM,
                gpui::FontWeight::MEDIUM,
            ),
            Self::Xl => (
                40.0,
                20.0,
                RADIUS_CARD_SM,
                FONT_LG,
                gpui::FontWeight::SEMIBOLD,
            ),
        }
    }
}

/// 为纯图标按钮统一补齐无障碍角色、名称与悬停提示。
pub trait IconButtonExt: Sized {
    fn with_hint(self, label: impl Into<SharedString>, palette: ThemePalette) -> Self;
}

impl IconButtonExt for Stateful<Div> {
    fn with_hint(self, label: impl Into<SharedString>, palette: ThemePalette) -> Self {
        let label: SharedString = label.into();
        let tooltip_label = label.clone();
        self.role(gpui::Role::Button)
            .aria_label(label)
            .tooltip(move |_, cx| cx.new(|_| ToolHint(tooltip_label.clone(), palette)).into())
    }
}

/// 单行交互按钮（`Stateful<Div>`），固定 `.flex_shrink_0()` 与 `.whitespace_nowrap()` 防止中文折行。
pub fn ui_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    palette: ThemePalette,
) -> Stateful<Div> {
    let (h_px, px_val, radius_px, font_px, weight) = size.dimensions();
    let label: SharedString = label.into();

    let (bg_col, fg_col): (gpui::Hsla, gpui::Hsla) = match variant {
        ButtonVariant::Primary => (palette.accent_solid, gpui::white()),
        ButtonVariant::AccentTint => (accent_tint_bg(palette), palette.accent),
        ButtonVariant::Subtle => (subtle_button_bg(palette), palette.text_secondary),
        ButtonVariant::Ghost => (gpui::transparent_black(), palette.text_secondary),
        ButtonVariant::DangerTint => (palette.danger_bg, palette.danger),
    };

    let subtle_hover = subtle_button_hover_bg(palette);

    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(h_px))
        .px(px(px_val))
        .rounded(px(radius_px))
        .bg(bg_col)
        .cursor_pointer()
        .hover(move |s| match variant {
            ButtonVariant::Primary => s.bg(palette.accent_hover),
            ButtonVariant::AccentTint => s.bg(palette.accent_solid).text_color(gpui::white()),
            ButtonVariant::Subtle | ButtonVariant::Ghost => s.bg(subtle_hover),
            ButtonVariant::DangerTint => s.opacity(0.88),
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px))
        .font_weight(weight)
        .text_color(fg_col)
        .child(label)
}

/// 带范围/条数确认文案的历史清空入口：非确认态展示带悬停提示的图标按钮，确认态展示写明影响范围的胶囊。
pub(crate) fn ui_clear_history_button_with_scope(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    confirming: bool,
    palette: ThemePalette,
) -> Stateful<Div> {
    if confirming {
        ui_button(
            id,
            confirm_label,
            ButtonVariant::DangerTint,
            ButtonSize::Sm,
            palette,
        )
        .rounded_full()
    } else {
        ui_icon_button(id, "icons/trash.svg", palette.text_secondary, palette)
            .with_hint(label, palette)
    }
}

/// 28×28 的圆形图标按钮，16px 图标两侧各留 6px，与顶栏端点的对齐补偿一致。
///
/// 用于列表行或顶栏内的轻量操作（刷新 / 取消 / 删除），与文字按钮同高，不挤占行内空间。
pub fn ui_icon_button(
    id: impl Into<ElementId>,
    icon: &'static str,
    tint: Hsla,
    palette: ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .flex_shrink_0()
        .size(px(28.0))
        .rounded_full()
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(subtle_button_hover_bg(palette)))
        .child(svg().path(icon).size(px(16.0)).text_color(tint))
}

/// 用于整卡可点击容器内部的静态按钮视觉标签。
pub fn ui_button_label(
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    hover_fill_accent: bool,
    palette: ThemePalette,
) -> Div {
    let (h_px, px_val, radius_px, font_px, weight) = size.dimensions();

    let (bg_col, fg_col): (gpui::Hsla, gpui::Hsla) = match variant {
        ButtonVariant::Primary => (palette.accent_solid, gpui::white()),
        ButtonVariant::AccentTint => (accent_tint_bg(palette), palette.accent),
        ButtonVariant::Subtle => (subtle_button_bg(palette), palette.text_secondary),
        ButtonVariant::Ghost => (gpui::transparent_black(), palette.text_secondary),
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
            b.hover(move |s| s.bg(palette.accent_solid).text_color(gpui::white()))
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px))
        .font_weight(weight)
        .text_color(fg_col)
        .child(label.into())
}
