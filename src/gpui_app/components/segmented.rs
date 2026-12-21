//! 通用分段选择控件原语（支持紧密与标准两种尺寸及等宽拉伸模式）。

use crate::gpui_app::components::tokens::{FONT_CAPTION, RADIUS_CONTROL, RADIUS_MD, RADIUS_SM};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    App, BoxShadow, ClickEvent, Div, ElementId, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, prelude::*, px, transparent_black,
};

/// 分段选择控件尺寸规格。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentedSize {
    /// 紧凑高度（`28px`）：适合工具条筛选与窄侧栏。
    Sm,
    /// 标准高度（`30px`）：适合设置行与主顶栏筛选。
    Md,
}

/// 分段选项点击回调别名。
pub type SegmentedClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 分段控件的单个选项定义。
pub struct SegmentedOption {
    pub id: ElementId,
    pub label: SharedString,
    pub selected: bool,
    pub on_click: SegmentedClickHandler,
}

/// 统一分段选择控件：外轨复用 `palette.input_bg`，激活胶囊取 `palette.segmented_active_bg`。
pub fn ui_segmented_control(
    size: SegmentedSize,
    fill_width: bool,
    palette: ThemePalette,
    options: Vec<SegmentedOption>,
) -> Div {
    let (track_h, track_r, item_r) = match size {
        SegmentedSize::Sm => (px(28.0), px(RADIUS_CONTROL), px(5.0)),
        SegmentedSize::Md => (px(30.0), px(RADIUS_MD), px(RADIUS_SM)),
    };

    div()
        .h(track_h)
        .when(fill_width, |d| d.w_full())
        .p(px(2.5))
        .rounded(track_r)
        .bg(palette.input_bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_0p5()
        .children(options.into_iter().map(move |opt| {
            let selected = opt.selected;
            let on_click = opt.on_click;
            div()
                .id(opt.id)
                .when(fill_width, |d| d.flex_1())
                .h_full()
                .px_2p5()
                .rounded(item_r)
                .bg(if selected {
                    palette.segmented_active_bg
                } else {
                    transparent_black()
                })
                .when(selected && !palette.is_dark, |el| {
                    el.shadow(vec![BoxShadow {
                        color: palette.shadow_sm,
                        blur_radius: px(3.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(1.0)),
                        inset: false,
                    }])
                })
                .cursor_pointer()
                .hover(move |s| {
                    if selected {
                        s
                    } else {
                        s.bg(palette.surface_hover).text_color(palette.text_primary)
                    }
                })
                .on_click(move |ev, window, cx| on_click(ev, window, cx))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(FONT_CAPTION))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if selected {
                    palette.text_primary
                } else {
                    palette.text_secondary
                })
                .child(opt.label)
        }))
}
