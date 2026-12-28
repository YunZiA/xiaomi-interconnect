//! 本机名称的值和编辑框共用一个焦点，切换显示方式时保留 Tab 顺序和草稿。

use super::ControlCenterModal;
use crate::gpui_app::components::{
    ui_button, ui_input_frame, ButtonSize, ButtonVariant, InputFrameStyle, RADIUS_MD,
};
use crate::gpui_app::text_input::Submit;
use crate::gpui_app::theme::ThemePalette;
use gpui::{div, prelude::*, px, Context, Div, Focusable, MouseButton, Window};

impl ControlCenterModal {
    pub(super) fn device_name_row(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let input = self.device_name_input.read(cx);
        let focus = input.focus_handle(cx);
        let focused = focus.is_focused(window);
        let name = input.text();
        let changed = name.trim() != self.snapshot(cx).device_name;
        let row = Self::device_row(
            crate::i18n::tr("本机名称", "Device Name"),
            "settings-device-name-label",
            palette,
        )
            .border_b_1()
            .border_color(palette.surface_hover);

        if focused || changed || self.device_name_saving {
            let can_save = changed && !name.trim().is_empty() && !self.device_name_saving;
            return row.child(self.name_editor(palette, focused, can_save, cx));
        }

        let value = if name.trim().is_empty() {
            crate::i18n::tr("未设置", "Not Set")
        } else {
            name.trim()
        };
        row.track_focus(&focus)
            .group("device-info-row")
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.notify()))
            .child(
                Self::device_value(value.into(), palette)
                    .debug_selector(|| "settings-name-value".into()),
            )
            .child(
                Self::device_indicator("icons/chevron_right.svg", palette)
                    .debug_selector(|| "settings-name-edit".into()),
            )
    }

    fn name_editor(
        &self,
        palette: ThemePalette,
        focused: bool,
        can_save: bool,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .child(
                ui_input_frame(InputFrameStyle::Standard, palette)
                    .debug_selector(|| "settings-name".into())
                    .flex_1()
                    .min_w_0()
                    .h(px(36.))
                    .px_3()
                    .rounded(px(RADIUS_MD))
                    .bg(palette.subtle_btn_bg)
                    .border_1()
                    .border_color(if focused {
                        palette.text_muted
                    } else {
                        palette.border
                    })
                    .cursor(gpui::CursorStyle::IBeam)
                    .capture_action(cx.listener(|this, _: &Submit, window, cx| {
                        cx.stop_propagation();
                        this.save_device_name(window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            window.focus(&this.device_name_input.read(cx).focus_handle(cx), cx);
                            cx.notify();
                        }),
                    )
                    .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.notify()))
                    .child(self.device_name_input.clone()),
            )
            .child(
                ui_button(
                    "ctrl-device-name-cancel-btn",
                    crate::i18n::tr("取消", "Cancel"),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    palette,
                )
                .debug_selector(|| "settings-name-cancel".into())
                .when(!self.device_name_saving, |button| {
                    button.on_click(cx.listener(|this, _, window, cx| {
                        this.cancel_device_name_edit(window, cx);
                    }))
                })
                .when(self.device_name_saving, |button| {
                    button.cursor_default().opacity(0.5)
                }),
            )
            .child(
                ui_button(
                    "ctrl-device-name-save-btn",
                    if self.device_name_saving {
                        crate::i18n::tr("保存中", "Saving")
                    } else {
                        crate::i18n::tr("保存", "Save")
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    palette,
                )
                .debug_selector(|| "settings-name-save".into())
                .when(self.device_name_saving, |button| button.px_1p5())
                .when(can_save, |button| {
                    button
                        .text_color(palette.text_primary)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_device_name(window, cx);
                        }))
                })
                .when(!can_save, |button| button.cursor_default().opacity(0.5)),
            )
    }

    /// 编辑期间服务端可能已更新名称，取消时以当前快照为准。
    pub(in super::super) fn cancel_device_name_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.snapshot(cx).device_name.clone();
        self.last_synced_device_name = name.clone();
        self.device_name_input
            .update(cx, |input, cx| input.set_text_silent(name, cx));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }
}
