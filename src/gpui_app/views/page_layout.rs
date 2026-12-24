//! 工作台页面共用的标题栏、操作区和正文边界。滚动视口保持全宽，由行内容应用页边距。

use gpui::{
    deferred, div, prelude::*, px, svg, Context, Div, Entity, MouseButton, Pixels, SharedString,
    Stateful,
};

use super::page::WorkspacePage;
use crate::gpui_app::components::{
    record_meta, record_surface, record_title, ui_popover_backdrop, ui_popover_surface,
    ui_search_box, WindowDragExt, FONT_PAGE_TITLE, PAGE_HEADER_HEIGHT_PX, RADIUS_CARD_LG,
    RECORD_GAP_PX, RECORD_HEIGHT_PX, RECORD_SIDE_PADDING_PX, SIDEBAR_WIDTH_PX,
    WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::text_input::TextInput;
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::SidebarNavItem;

/// 28px 无底色图标按钮内 16px SVG 的单侧留白，用于端点图标与页边距视觉对齐。
const ICON_BUTTON_OPTICAL_INSET_PX: f32 = 6.0;

#[derive(Clone, Copy)]
pub(crate) struct PageLayout {
    /// 筛选栏和卡片外缘距主内容区两侧的逻辑像素数。
    pub inset: Pixels,
    /// 页标题距主内容区左缘的逻辑像素数。
    title_inset: Pixels,
    /// 扣除侧栏、窗口两侧各 1px 边框和页边距后的网格可用宽度，单位为逻辑像素。
    pub content_width: f32,
    pub compact: bool,
}

impl PageLayout {
    /// 传入包含侧栏的窗口宽度，保证页面切换时断点一致。
    pub fn new(window_width: f32) -> Self {
        let compact = window_width < 880.0;
        let inset = if compact { 18.0 } else { 24.0 };
        Self {
            inset: px(inset),
            title_inset: px(inset),
            content_width: (window_width - SIDEBAR_WIDTH_PX - 2.0 - 2.0 * inset).max(0.0),
            compact,
        }
    }

    /// 列表页以卡片内的首个元素为起点，标题与图标同列，卡片宽度和右侧工具区不变。
    pub fn for_records(window_width: f32) -> Self {
        let layout = Self::new(window_width);
        Self {
            title_inset: layout.inset + px(RECORD_SIDE_PADDING_PX),
            ..layout
        }
    }

    /// 一级页面从导航项取得标题。标题后的空间由范围选择、搜索和操作按钮共享。
    pub fn page(self, nav: SidebarNavItem, palette: ThemePalette, tools: Div) -> Div {
        self.page_with_title(self.title(nav.label(), palette), palette, tools)
    }

    pub(super) fn page_with_title(self, title: Div, palette: ThemePalette, tools: Div) -> Div {
        div()
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            .child(
                self.bar()
                    .debug_selector(|| "page-header".into())
                    .child(title.debug_selector(|| "page-title".into()).flex_shrink_0())
                    .child(
                        tools
                            .debug_selector(|| "page-tools".into())
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3(),
                    ),
            )
    }

    /// 标题固定，范围菜单对齐工具区左缘，操作菜单可对齐右缘。
    pub fn scoped_page<T: WorkspacePage + 'static>(
        self,
        nav: SidebarNavItem,
        palette: ThemePalette,
        tools: Div,
        menu: Option<Stateful<Div>>,
        cx: &Context<T>,
    ) -> Div {
        let (tools, backdrop) = Self::scope_menu(tools, menu, cx);
        self.page(nav, palette, tools).children(backdrop)
    }

    /// 标题本身作为范围入口，菜单随标题左缘定位，右侧工具区只放搜索和操作。
    pub fn scope_title_page<T: WorkspacePage + 'static>(
        self,
        title: Div,
        palette: ThemePalette,
        tools: Div,
        menu: Option<Stateful<Div>>,
        cx: &Context<T>,
    ) -> Div {
        let (title, backdrop) = Self::scope_menu(title, menu, cx);
        self.page_with_title(title, palette, tools)
            .children(backdrop)
    }

    /// 菜单自行指定水平对齐，统一在入口下方展开。遮罩覆盖整个页面，延后绘制的菜单优先命中。
    fn scope_menu<T: WorkspacePage + 'static>(
        anchor: Div,
        menu: Option<Stateful<Div>>,
        cx: &Context<T>,
    ) -> (Div, Option<impl IntoElement>) {
        let Some(menu) = menu else {
            return (anchor, None);
        };
        let weak = cx.weak_entity();
        let anchor = anchor
            .relative()
            .child(deferred(menu.absolute().top_full().mt_1p5()).with_priority(1));
        let backdrop = ui_popover_backdrop("page-scope-backdrop", move |_, cx| {
            let _ = weak.update(cx, |page, cx| page.close_popovers(cx));
        });
        (anchor, Some(deferred(backdrop)))
    }

    pub fn menu(id: &'static str, palette: ThemePalette) -> Stateful<Div> {
        ui_popover_surface(id, palette)
            .debug_selector(|| "page-scope-menu".into())
            .left_0()
            .w(px(230.0))
            .max_h(px(460.0))
            .overflow_y_scroll()
            .p_2p5()
            .rounded(px(RADIUS_CARD_LG))
            .gap_1()
    }

    /// 详情与灯箱也使用相同的拖拽区，右端为悬浮窗口控件留出空间。
    pub fn bar(self) -> Div {
        div()
            .w_full()
            .h(px(PAGE_HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .pl(self.title_inset)
            .pr(self.inset.max(px(WIN_CONTROLS_SAFE_RIGHT_PX)))
            .flex()
            .items_center()
            .gap_2()
            .window_drag_area()
    }

    pub fn title(self, text: impl Into<gpui::SharedString>, palette: ThemePalette) -> Div {
        div()
            .truncate()
            .text_size(px(FONT_PAGE_TITLE))
            .line_height(px(28.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(palette.text_primary)
            .child(text.into())
    }

    /// 标题栏按钮阻止按下事件启动窗口拖动，组外的空白仍可拖动。
    pub fn actions() -> Div {
        div()
            .debug_selector(|| "page-actions".into())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }

    /// 抵消顶栏左侧无底色图标按钮的内部留白，使图标笔触与正文左缘对齐。
    pub fn leading_icon<T: Styled>(button: T) -> T {
        button.ml(px(-ICON_BUTTON_OPTICAL_INSET_PX))
    }

    /// macOS 抵消顶栏最右端无底色图标按钮的内部留白；其他平台保留右侧窗口按钮安全区。
    pub fn trailing_icon<T: Styled>(button: T) -> T {
        #[cfg(target_os = "macos")]
        {
            button.mr(px(-ICON_BUTTON_OPTICAL_INSET_PX))
        }
        #[cfg(not(target_os = "macos"))]
        {
            button
        }
    }

    pub fn search(input: &Entity<TextInput>, palette: ThemePalette, cx: &gpui::App) -> Div {
        ui_search_box(input, palette, cx)
            .ml_auto()
            .flex_1()
            .min_w(px(112.0))
            .max_w(px(168.0))
    }

    pub fn body() -> Div {
        div()
            .debug_selector(|| "page-body".into())
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
    }

    /// 等高虚拟行仅在下方留间距，第一张卡片与空状态的顶边对齐。
    pub fn record_slot(self) -> Div {
        div()
            .w_full()
            .px(self.inset)
            .h(px(RECORD_HEIGHT_PX + RECORD_GAP_PX))
            .pb(px(RECORD_GAP_PX))
    }

    /// 等高和变高列表共用悬停滚动条，滑轨始终位于全宽视口的右边缘。
    pub fn record_list((list, track): (Stateful<Div>, Stateful<Div>)) -> Stateful<Div> {
        list.group("record-list").child(
            track
                .invisible()
                .group_hover("record-list", |s| s.visible()),
        )
    }

    pub fn empty_state(
        nav: SidebarNavItem,
        title: impl Into<SharedString>,
        hint: impl Into<SharedString>,
        palette: ThemePalette,
    ) -> Div {
        let hint = hint.into();
        record_surface(palette)
            .debug_selector(|| "empty-state-card".into())
            .px_6()
            .py_10()
            .flex()
            .flex_col()
            .items_center()
            .text_center()
            .gap_1()
            .child(
                svg()
                    .path(nav.icon_path(false))
                    .size(px(32.0))
                    .mb_1()
                    .text_color(palette.text_muted),
            )
            .child(record_title(palette).max_w_full().child(title.into()))
            .when(!hint.is_empty(), |col| {
                col.child(record_meta(palette).max_w_full().child(hint))
            })
    }

    pub fn filters(self) -> Div {
        div()
            .debug_selector(|| "page-filters".into())
            .w_full()
            .flex_shrink_0()
            .px(self.inset)
            .pb_3()
            .flex()
            .items_center()
            .gap_2p5()
    }
}
