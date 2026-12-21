//! 通用复选框原语（支持方形 `Square` 与圆形 `Circle` 两种外观形态）。

use crate::gpui_app::theme::ThemePalette;
use gpui::{
    Div, ElementId, InteractiveElement, ParentElement, Stateful, Styled, div, prelude::*, px, svg,
};

/// 复选框几何形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckboxShape {
    /// 方形圆角复选框（`15×15px`，常用于表单勾选）。
    Square,
    /// 圆形复选框（`18×18px`，常用于待办任务完成切换）。
    Circle,
}

/// 统一复选框原语（外层可链式挂接 `.on_click` / `.on_mouse_down`）。
pub fn ui_checkbox(
    id: impl Into<ElementId>,
    checked: bool,
    shape: CheckboxShape,
    palette: ThemePalette,
) -> Stateful<Div> {
    let base = div().id(id.into()).flex_shrink_0().cursor_pointer();
    let sized = match shape {
        CheckboxShape::Square => base.w(px(15.0)).h(px(15.0)).rounded(px(4.0)),
        CheckboxShape::Circle => base.w(px(18.0)).h(px(18.0)).rounded_full(),
    };
    let check_size = match shape {
        CheckboxShape::Square => px(10.0),
        CheckboxShape::Circle => px(11.0),
    };
    let unchecked_bg = match shape {
        CheckboxShape::Square => palette.login_input_bg,
        CheckboxShape::Circle => gpui::transparent_black(),
    };

    sized
        .bg(if checked {
            palette.accent_solid
        } else {
            unchecked_bg
        })
        .border_1()
        .border_color(if checked {
            palette.accent_solid
        } else {
            palette.border
        })
        .flex()
        .items_center()
        .justify_center()
        .when(checked, |chk| {
            chk.child(
                svg()
                    .path("icons/check.svg")
                    .size(check_size)
                    .flex_shrink_0()
                    .text_color(gpui::white()),
            )
        })
}
