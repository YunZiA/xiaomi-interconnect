use gpui::{
    Div, InteractiveElement, MouseButton, ParentElement, Stateful, StatefulInteractiveElement,
    Styled, div, point, px, rgba,
};

thread_local! {
    static SCROLL_HANDLES: std::cell::RefCell<std::collections::BTreeMap<&'static str, gpui::ScrollHandle>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

pub fn scroll_to_item(id: &'static str, item_idx: usize) {
    SCROLL_HANDLES.with(|map| {
        if let Some(h) = map.borrow().get(id) {
            h.scroll_to_item(item_idx);
        }
    });
}

/// Block scroll viewport wrapping an Auto-height flex column with a persistent scrollbar.
pub fn scroll_view(id: &'static str, inner: Div) -> Stateful<Div> {
    let handle = SCROLL_HANDLES.with(|map| {
        map.borrow_mut()
            .entry(id)
            .or_insert_with(gpui::ScrollHandle::new)
            .clone()
    });

    div()
        .id((id, 1usize))
        .relative()
        .size_full()
        .child(
            div()
                .id(id)
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(inner.w_full().flex().flex_col()),
        )
        .child(
            div()
                .id((id, 2usize))
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(2.0))
                .w(px(8.0))
                .on_mouse_down(MouseButton::Left, {
                    let handle = handle.clone();
                    move |event: &gpui::MouseDownEvent, window, _cx| {
                        let bounds = handle.bounds();
                        let max_y = f32::from(handle.max_offset().y);
                        let viewport_h = f32::from(bounds.size.height);
                        if max_y > 1.0 && viewport_h > 16.0 {
                            let rel_y = (f32::from(event.position.y) - f32::from(bounds.origin.y))
                                .clamp(0.0, viewport_h);
                            let ratio = (rel_y / viewport_h).clamp(0.0, 1.0);
                            handle.set_offset(point(px(0.0), px(-ratio * max_y)));
                            window.refresh();
                        }
                    }
                })
                .on_mouse_move({
                    let handle = handle.clone();
                    move |event: &gpui::MouseMoveEvent, window, _cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            let bounds = handle.bounds();
                            let max_y = f32::from(handle.max_offset().y);
                            let viewport_h = f32::from(bounds.size.height);
                            if max_y > 1.0 && viewport_h > 16.0 {
                                let rel_y =
                                    (f32::from(event.position.y) - f32::from(bounds.origin.y))
                                        .clamp(0.0, viewport_h);
                                let ratio = (rel_y / viewport_h).clamp(0.0, 1.0);
                                handle.set_offset(point(px(0.0), px(-ratio * max_y)));
                                window.refresh();
                            }
                        }
                    }
                })
                .child(
                    gpui::canvas(
                        |_bounds, _window, _cx| (),
                        move |bounds, (), window, _cx| {
                            let max_y = f32::from(handle.max_offset().y);
                            let viewport_h = f32::from(bounds.size.height);
                            if max_y <= 1.0 || viewport_h <= 16.0 {
                                return;
                            }
                            let content_h = viewport_h + max_y;
                            let track_h = viewport_h.max(20.0);
                            let thumb_h = (track_h * (viewport_h / content_h)).clamp(28.0, track_h);
                            let scroll_y = (-f32::from(handle.offset().y)).clamp(0.0, max_y);
                            let progress = (scroll_y / max_y).clamp(0.0, 1.0);
                            let thumb_top =
                                f32::from(bounds.origin.y) + progress * (track_h - thumb_h);
                            let thumb_bounds = gpui::Bounds::new(
                                point(bounds.origin.x + px(1.5), px(thumb_top)),
                                gpui::size(px(5.0), px(thumb_h)),
                            );
                            window.paint_quad(
                                gpui::fill(thumb_bounds, rgba(0x8E8E936E)).corner_radii(px(2.5)),
                            );
                        },
                    )
                    .size_full(),
                ),
        )
}
