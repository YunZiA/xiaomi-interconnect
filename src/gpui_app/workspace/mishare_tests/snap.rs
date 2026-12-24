//! 按虚拟时钟推进显示帧，检查手势交接时面板和设备的实际绘制位置。

use super::*;
use gpui::{Pixels, Point, ScrollDelta, ScrollEvent};

fn grip(cx: &mut VisualTestContext) -> Point<Pixels> {
    cx.debug_bounds("mishare-grip").unwrap().center()
}

#[gpui::test]
fn history_uses_the_grip_as_its_top_padding(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Transfer, cx, |snapshot| {
            snapshot.transfers.remove(0);
            snapshot.transfers.truncate(8);
        });
    });
    cx.run_until_parked();
    let handle = cx.debug_bounds("mishare-grip").unwrap();
    let header = cx.debug_bounds("mishare-history-header").unwrap();
    assert_eq!(handle.size.height, px(24.));
    assert_eq!(header.top(), handle.bottom());
    let filters = cx.debug_bounds("mishare-filters").unwrap();
    cx.simulate_click(filters.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-clear").is_none());
    assert_eq!(cx.debug_bounds("mishare-grip").unwrap(), handle);
}

#[gpui::test]
fn interrupted_pull_moves_from_the_rendered_frame_without_overshoot(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.run_until_parked();
    let start = grip(cx);
    let pulled = point(start.x, start.y + px(48.));
    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(pulled, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(pulled, MouseButton::Left, Default::default());
    advance_frame(cx, 0);
    assert_eq!(grip(cx), pulled);
    advance_frame(cx, 48);
    let caught = grip(cx);
    assert!(caught.y > pulled.y && caught.y < start.y + px(94.));
    cx.simulate_mouse_down(caught, MouseButton::Left, Default::default());
    advance_frame(cx, 240);
    assert_eq!(grip(cx), caught);
    let pushed = point(start.x, caught.y - px(40.));
    cx.simulate_mouse_move(pushed, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(pushed, MouseButton::Left, Default::default());
    advance_frame(cx, 0);
    assert_eq!(grip(cx), pushed);
    let mut previous = pushed.y;
    for _ in 0..12 {
        advance_frame(cx, 16);
        let y = grip(cx).y;
        assert!(start.y <= y && y <= previous);
        assert_cards_extend_behind_corners(cx);
        previous = y;
    }
    assert_eq!(grip(cx), start);
    assert!(cx.debug_bounds("device-card-2").is_none());

    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(pulled, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(start, MouseButton::Left, Default::default());
    advance_frame(cx, 240);
    assert_eq!(grip(cx), start);
}

#[gpui::test]
fn rapid_pager_clicks_advance_smoothly_from_current_frame(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let next = cx.debug_bounds("mishare-strip-next").unwrap().center();
    cx.simulate_click(next, Default::default());
    advance_frame(cx, 48);
    let mid = cx.debug_bounds("device-card-1").unwrap();
    assert!(first.left() < mid.left());
    cx.simulate_click(next, Default::default());
    advance_frame(cx, 24);
    let moved = cx.debug_bounds("device-card-1").unwrap();
    assert!(moved.left() < mid.left());
    advance_frame(cx, 240);
    assert_eq!(cx.debug_bounds("device-card-2"), Some(first));
}

#[gpui::test]
fn continuing_a_swipe_does_not_snap_back(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let swipe = |dx| ScrollEvent {
        position: first.center(),
        delta: ScrollDelta::Pixels(point(px(dx), px(0.))),
        ..Default::default()
    };
    cx.simulate_event(swipe(-56.));
    advance_frame(cx, 105);
    let mid = cx.debug_bounds("device-card-1").unwrap();
    cx.simulate_event(swipe(-8.));
    advance_frame(cx, 110);
    let next = cx.debug_bounds("device-card-1").unwrap();
    assert!(first.left() < next.left() && next.left() < mid.left());
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));
}

#[gpui::test]
fn pulling_partially_scrolled_history_preserves_the_grip_position(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.run_until_parked();
    let folded = grip(cx);
    let position = cx.debug_bounds("mishare-history-header").unwrap().center();
    cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.), px(-60.))),
        ..Default::default()
    });
    cx.run_until_parked();
    let covered = grip(cx);
    assert!(covered.y < folded.y);
    cx.simulate_mouse_down(covered, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert_eq!(grip(cx), covered);
    let moved = point(covered.x, covered.y + px(14.));
    cx.simulate_mouse_move(moved, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(moved, MouseButton::Left, Default::default());
    advance_frame(cx, 0);
    assert_eq!(grip(cx), moved);
    advance_frame(cx, 50);
    assert!(grip(cx).y > moved.y && grip(cx).y < folded.y);
    advance_frame(cx, 160);
    assert_eq!(grip(cx), folded);
}

#[gpui::test]
fn tall_grid_aligns_the_visible_row_while_folding(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 12, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let folded = grip(cx);
    cx.simulate_click(folded, Default::default());
    advance_frame(cx, 200);
    let opened = grip(cx);
    cx.simulate_event(ScrollEvent {
        position: first.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-60.))),
        ..Default::default()
    });
    cx.run_until_parked();
    let second_row = cx.debug_bounds("device-card-2").unwrap();
    assert!(second_row.top() > first.top());
    cx.simulate_click(opened, Default::default());
    advance_frame(cx, 0);
    assert_eq!(cx.debug_bounds("device-card-2"), Some(second_row));
    let mut previous = second_row.top();
    for _ in 0..12 {
        advance_frame(cx, 16);
        let y = cx.debug_bounds("device-card-2").unwrap().top();
        assert!(first.top() <= y && y <= previous);
        assert_cards_extend_behind_corners(cx);
        previous = y;
    }
    assert_eq!(cx.debug_bounds("device-card-2"), Some(first));
    assert_eq!(grip(cx), folded);
}
