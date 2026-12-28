//! 分段选择控件。工作台使用胶囊形筛选栏，设置项和紧凑工具条保留小圆角。

use super::RECORD_SIDE_PADDING_PX;
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_CAPTION, PAGE_CONTROL_HEIGHT_PX, RADIUS_CONTROL, RADIUS_MD, RADIUS_SM,
};
use crate::gpui_app::theme::ThemePalette;
use gpui::{
    div, point, prelude::*, px, transparent_black, App, BoxShadow, ClickEvent, Div, ElementId,
    InteractiveElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};

/// 分段选择控件尺寸规格。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentedSize {
    /// 紧凑高度（`28px`）：适合工具条筛选与窄侧栏。
    Sm,
    /// 设置项使用的标准高度（30px）。
    Md,
    /// 列表页左侧的分类栏，首项文字与页标题、记录图标对齐。
    Page,
    /// 与标题并排的筛选栏，保持紧凑的选项间距。
    PageInline,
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

/// 工作台分段与搜索框共用底色，选中项使用主题提供的独立高亮色。
pub fn ui_segmented_control(
    size: SegmentedSize,
    fill_width: bool,
    palette: ThemePalette,
    options: Vec<SegmentedOption>,
) -> Div {
    let page = matches!(size, SegmentedSize::Page | SegmentedSize::PageInline);
    let leading = size == SegmentedSize::Page;
    let track_padding = if page { 3.0 } else { 2.5 };
    let (track_h, track_r, item_r, font) = match size {
        SegmentedSize::Sm => (28.0, RADIUS_CONTROL, 5.0, FONT_CAPTION),
        SegmentedSize::Md => (30.0, RADIUS_MD, RADIUS_SM, FONT_CAPTION),
        SegmentedSize::Page | SegmentedSize::PageInline => {
            let radius = PAGE_CONTROL_HEIGHT_PX / 2.0;
            (
                PAGE_CONTROL_HEIGHT_PX,
                radius,
                radius - track_padding,
                FONT_BODY_COMPACT,
            )
        }
    };

    div()
        .when(leading, |d| d.debug_selector(|| "page-filter-track".into()))
        .h(px(track_h))
        .when(fill_width, |d| d.w_full())
        .p(px(track_padding))
        .rounded(px(track_r))
        .bg(if page {
            palette.list_control
        } else {
            palette.input_bg
        })
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_0p5()
        .children(options.into_iter().enumerate().map(move |(index, opt)| {
            let selected = opt.selected;
            let on_click = opt.on_click;
            let item = div()
                .id(opt.id)
                .role(gpui::Role::Tab)
                .aria_label(opt.label.clone())
                .aria_selected(opt.selected)
                .when(leading && selected, |d| {
                    d.debug_selector(|| "page-filter-selected".into())
                })
                .when(fill_width, |d| d.flex_1())
                .h_full()
                .when_else(
                    leading,
                    |d| d.px(px(RECORD_SIDE_PADDING_PX - track_padding)),
                    |d| d.px_2p5(),
                )
                .rounded(px(item_r))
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
                .text_size(px(font))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if selected {
                    palette.text_primary
                } else {
                    palette.text_secondary
                });
            if leading {
                item.child(
                    div()
                        .debug_selector(move || format!("page-filter-label-{index}"))
                        .child(opt.label),
                )
            } else {
                item.child(opt.label)
            }
        }))
}
