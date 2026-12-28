//! 模态对话框单源原语与底层辅助功能子树惰性化包装。
//!
//! 统一封装三项模态基础设施：
//! * `ui_a11y_inert`：当模态层打开时，将底层主工作区标记为 `accesskit::Node::set_hidden()`，
//!   在保留半透明遮罩下底层画面绘制的同时隔离屏幕阅读器浏览；
//! * `ui_modal_dialog`：为模态对话框外层写入 `Role::Dialog`、`label` 与 `set_modal()`，
//!   外层与内部表面使用独立 `ElementId` 以避免 debug 下 AccessKit NodeId 冲突；
//! * `ui_confirm_dialog`：高危确认弹窗单源原语，内置遮罩拦截、模态焦点陷阱及键盘确认/取消。

use std::panic::Location;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Bounds, Context, Element, ElementId, FocusHandle,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, MouseButton, Pixels, Role,
    SharedString, Window,
};

use super::button::{ui_button, ButtonSize, ButtonVariant};
use super::focus::{FocusScopeExt, FocusableControlExt};
use super::popover::{ui_popover_backdrop, ui_popover_surface};
use super::tokens::{FONT_BODY_SM, FONT_TITLE, RADIUS_DIALOG};
use crate::gpui_app::theme::ThemePalette;

struct A11yInert {
    id: ElementId,
    inert: bool,
    child: AnyElement,
    location: &'static Location<'static>,
}

impl Element for A11yInert {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        self.inert.then(|| self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        Some(self.location)
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }

    fn a11y_role(&self) -> Option<Role> {
        self.inert.then_some(Role::GenericContainer)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        if self.inert {
            // 将底层整棵子树从辅助功能树隐藏，同时保持底层画面正常绘制。
            node.set_hidden();
        }
    }
}

/// 当 `inert == true` 时，把子树在辅助功能树中标记为隐藏以实现模态背景隔离；
/// `inert == false` 时完全透传，不产生额外布局或辅助功能节点。
#[track_caller]
pub fn ui_a11y_inert(
    id: impl Into<ElementId>,
    inert: bool,
    child: impl IntoElement,
) -> AnyElement {
    A11yInert {
        id: id.into(),
        inert,
        child: child.into_any_element(),
        location: Location::caller(),
    }
    .into_any()
}

struct ModalDialog {
    id: ElementId,
    label: SharedString,
    child: AnyElement,
    location: &'static Location<'static>,
}

impl Element for ModalDialog {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        Some(self.location)
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }

    fn a11y_role(&self) -> Option<Role> {
        Some(Role::Dialog)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_label(self.label.to_string());
        node.set_modal();
    }
}

/// 为模态对话框表面写入 `Role::Dialog`、无障碍名称与 `modal` 标志。
///
/// 调用方应为外层提供独立 `id`，内部 `ui_popover_surface` 不应再重复设置 `.role(Role::Dialog)`。
#[track_caller]
pub fn ui_modal_dialog(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    child: impl IntoElement,
) -> AnyElement {
    ModalDialog {
        id: id.into(),
        label: label.into(),
        child: child.into_any_element(),
        location: Location::caller(),
    }
    .into_any()
}

/// 独立确认弹窗的构造参数，供高危操作二次确认场景共用。
pub struct ConfirmDialogProps {
    pub backdrop_id: ElementId,
    pub dialog_id: ElementId,
    pub dialog_selector: &'static str,
    pub cancel_selector: &'static str,
    pub confirm_selector: &'static str,
    pub group_index: isize,
    pub trap_focus: FocusHandle,
    pub cancel_focus: FocusHandle,
    pub confirm_focus: FocusHandle,
    pub title: SharedString,
    pub preview: Option<AnyElement>,
    pub body: SharedString,
    pub cancel_label: SharedString,
    pub confirm_label: SharedString,
    pub destructive: bool,
    pub palette: ThemePalette,
}

/// 单源独立确认弹窗原语：组合半透明遮罩、模态焦点陷阱、`Role::Dialog` 无障碍语义与键盘可激活按钮。
#[track_caller]
pub fn ui_confirm_dialog<T: 'static>(
    props: ConfirmDialogProps,
    window: &Window,
    cx: &mut Context<T>,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let palette = props.palette;
    let cancel_cb = Rc::new(on_cancel);
    let confirm_cb = Rc::new(on_confirm);

    let cancel_backdrop = Rc::clone(&cancel_cb);
    let cancel_click = Rc::clone(&cancel_cb);
    let cancel_key = Rc::clone(&cancel_cb);
    let confirm_click = Rc::clone(&confirm_cb);
    let confirm_key = Rc::clone(&confirm_cb);

    let dialog_selector = props.dialog_selector;
    let cancel_selector = props.cancel_selector;
    let confirm_selector = props.confirm_selector;

    let surface_id = ElementId::Name(format!("{dialog_selector}-surface").into());
    let confirm_variant = if props.destructive {
        ButtonVariant::DangerTint
    } else {
        ButtonVariant::Primary
    };
    let confirm_ring = if props.destructive {
        palette.danger
    } else {
        palette.accent
    };

    let surface = ui_popover_surface(surface_id, palette)
        .debug_selector(move || dialog_selector.into())
        .w(px(380.0))
        .max_w_full()
        .p_5()
        .rounded(px(RADIUS_DIALOG))
        .border_1()
        .border_color(palette.border)
        .gap_3()
        .child(
            div()
                .text_size(px(FONT_TITLE))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(props.title.clone()),
        )
        .when_some(props.preview, |el, preview| el.child(preview))
        .child(
            div()
                .text_size(px(FONT_BODY_SM))
                .line_height(px(19.0))
                .text_color(palette.text_secondary)
                .child(props.body),
        )
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    ui_button(
                        cancel_selector,
                        props.cancel_label,
                        ButtonVariant::Subtle,
                        ButtonSize::Md,
                        palette,
                    )
                    .debug_selector(move || cancel_selector.into())
                    .focusable_control(
                        &props.cancel_focus,
                        0,
                        palette.accent,
                        window,
                        move |window, cx| cancel_key(window, cx),
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        cancel_click(window, cx);
                    }),
                )
                .child(
                    ui_button(
                        confirm_selector,
                        props.confirm_label,
                        confirm_variant,
                        ButtonSize::Md,
                        palette,
                    )
                    .debug_selector(move || confirm_selector.into())
                    .focusable_control(
                        &props.confirm_focus,
                        1,
                        confirm_ring,
                        window,
                        move |window, cx| confirm_key(window, cx),
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        confirm_click(window, cx);
                    }),
                ),
        );

    ui_popover_backdrop(props.backdrop_id, move |window, cx| {
        cancel_backdrop(window, cx);
    })
    .bg(palette.scrim_light)
    .flex()
    .items_center()
    .justify_center()
    .p_6()
    .focus_trap_scope(props.group_index, &props.trap_focus, cx)
    .child(ui_modal_dialog(props.dialog_id, props.title, surface))
    .into_any_element()
}
