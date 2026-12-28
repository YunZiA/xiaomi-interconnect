use super::*;
use gpui::{size, PinchEvent, TestAppContext, TouchPhase};

fn marker(id: &str, lng: f64) -> MapMarker {
    MapMarker {
        id: id.into(),
        label: format!("示例设备 {id}"),
        lat: 0.0,
        lng,
        accuracy: None,
        online: true,
    }
}

fn map(cx: &mut Context<TileMap>) -> TileMap {
    let mut map = TileMap::new(Arc::new(TileCache::new("fixture-no-download".into())), cx);
    map.set_markers(
        vec![marker("a", 0.0), marker("b", 0.004)],
        Some("a".into()),
        true,
        cx,
    );
    map
}

#[gpui::test]
fn layer_and_zoom_buttons_stay_fixed_across_zoom_levels(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    cx.simulate_resize(size(px(644.0), px(558.0)));
    cx.run_until_parked();
    let anchors = [
        "map-layer-std",
        "map-layer-sat",
        "map-focus-selected-btn",
        "map-zoom-in-btn",
        "map-zoom-out-btn",
        "map-scale",
    ];
    let initial = anchors.map(|id| cx.debug_bounds(id).unwrap());
    assert_eq!(initial[0].size, initial[1].size);
    assert!(initial[0].right() <= initial[1].left());
    map.update(cx, |map, cx| map.zoom_by(10.0 - map.zoom, None, cx));
    for (button, level) in [
        ("map-zoom-out-btn", 9.0),
        ("map-zoom-in-btn", 10.0),
        ("map-layer-sat", 10.0),
        ("map-focus-selected-btn", DEFAULT_DEVICE_ZOOM),
    ] {
        let bounds = cx.debug_bounds(button).unwrap();
        cx.simulate_click(bounds.center(), Default::default());
        assert_eq!(map.read_with(cx, |map, _| map.zoom), level);
        assert_eq!(initial, anchors.map(|id| cx.debug_bounds(id).unwrap()));
    }
    assert_eq!(
        map.read_with(cx, |map, _| map.layer_mode),
        MapLayerMode::Satellite
    );
}

#[test]
fn scale_line_fits_its_slot_and_represents_the_labeled_distance() {
    for latitude in [0.0, 60.0, projection::MAX_MERCATOR_LAT] {
        for level in 6..=36 {
            let mpp = projection::meters_per_pixel(latitude, f64::from(level) / 2.0);
            let (distance, width) = controls::scale_distance(mpp);
            assert!((28.0..=72.0).contains(&width));
            assert!((f64::from(distance) / mpp - f64::from(width)).abs() < 0.001);
        }
    }
}

#[gpui::test]
fn label_click_selects_device_without_starting_drag(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    cx.simulate_resize(size(px(800.0), px(500.0)));
    cx.run_until_parked();
    let label = cx.debug_bounds("map-label-1").unwrap();
    let viewport = cx.debug_bounds("tile-map-viewport").unwrap();
    let pin = cx.debug_bounds("map-pin-1").unwrap();
    assert!(viewport.contains(&label.center()));
    assert_eq!(pin.center().x, label.center().x);
    cx.simulate_mouse_down(label.center(), MouseButton::Left, Default::default());
    map.update(cx, |map, _| assert!(map.drag_last_pos.is_none()));
    cx.simulate_mouse_up(label.center(), MouseButton::Left, Default::default());
    map.update(cx, |map, _| {
        assert_eq!(map.selected_id.as_deref(), Some("b"));
        assert_eq!(map.center_lng, 0.004);
    });
    let pin = cx.debug_bounds("map-pin-0").unwrap();
    cx.simulate_click(pin.center(), Default::default());
    map.update(cx, |map, _| {
        assert_eq!(map.selected_id.as_deref(), Some("a"));
        assert_eq!(map.center_lng, 0.0);
    });
}

#[gpui::test]
fn unlocated_selection_never_focuses_another_device(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    map.update(cx, |map, cx| {
        map.set_markers(vec![marker("b", 0.004)], Some("a".into()), true, cx);
        assert!(map.resolve_focus_target().is_none());
        map.focus_selected(cx);
        assert_ne!(map.center_lng, 0.004);
        map.set_markers(
            vec![marker("b", 0.004), marker("a", 0.01)],
            Some("a".into()),
            false,
            cx,
        );
        assert_eq!(map.center_lng, 0.01);
    });
}

#[gpui::test]
fn pinch_zooms_at_pointer_and_controls_block_gestures(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    cx.simulate_resize(size(px(800.0), px(500.0)));
    cx.run_until_parked();
    let pinch = |position| PinchEvent {
        position,
        delta: 0.5,
        phase: TouchPhase::Moved,
        ..Default::default()
    };
    let controls = cx.debug_bounds("tile-map-controls").unwrap();
    cx.simulate_event(pinch(controls.center()));
    map.update(cx, |map, _| assert_eq!(map.zoom, DEFAULT_DEVICE_ZOOM));
    let position = point(px(520.0), px(300.0));
    let before = cx.debug_bounds("map-pin-0").unwrap().center();
    cx.simulate_mouse_move(position, None, Default::default());
    cx.simulate_event(pinch(position));
    let after = cx.debug_bounds("map-pin-0").unwrap().center();
    assert!((after - position - (before - position) * 1.5).magnitude() <= 1.0);
    map.update(cx, |map, _| {
        assert!((map.zoom - DEFAULT_DEVICE_ZOOM - 1.5_f64.log2()).abs() < 1e-6);
    });
}

#[gpui::test]
fn repeated_wheel_zoom_stays_anchored_after_resizing(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    for width in [800.0, 1200.0, 620.0] {
        cx.simulate_resize(size(px(width), px(480.0)));
        cx.run_until_parked();
        let start = cx.debug_bounds("map-pin-0").unwrap().center();
        let position = start + point(px(42.0), px(35.0));
        for step in 0..60 {
            let dy = if step < 30 { -12.5 } else { 12.5 };
            cx.simulate_event(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
                ..Default::default()
            });
            let zoom = map.read_with(cx, |map, _| map.zoom);
            let scale = (zoom - DEFAULT_DEVICE_ZOOM).exp2() as f32;
            let expected = position + (start - position) * scale;
            let actual = cx.debug_bounds("map-pin-0").unwrap().center();
            assert!((actual - expected).magnitude() <= 1.0);
            if step == 29 {
                assert!((zoom - (DEFAULT_DEVICE_ZOOM - 3.0)).abs() < 1e-6);
            }
        }
        let end = cx.debug_bounds("map-pin-0").unwrap().center();
        assert!((end - start).magnitude() <= 1.0);
    }
}

#[gpui::test]
fn user_pan_survives_updates_until_refocus(cx: &mut TestAppContext) {
    let (map, cx) = cx.add_window_view(|_, cx| map(cx));
    cx.simulate_resize(size(px(800.0), px(500.0)));
    cx.run_until_parked();
    let start = point(px(200.0), px(250.0));
    let end = point(px(240.0), px(260.0));
    let before = cx.debug_bounds("map-pin-0").unwrap().center();
    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
    assert_eq!(
        cx.debug_bounds("map-pin-0").unwrap().center(),
        before + (end - start)
    );
    map.update(cx, |map, cx| {
        let center = map.center_lng;
        map.set_markers(vec![marker("a", 0.001)], Some("a".into()), false, cx);
        assert_eq!(map.center_lng, center);
        map.focus_selected(cx);
        assert_eq!(map.center_lng, 0.001);
        map.set_markers(vec![marker("a", 0.002)], Some("a".into()), false, cx);
        assert_eq!(map.center_lng, 0.002);
        map.set_markers(Vec::new(), None, false, cx);
        assert_eq!(map.center_lng, DEFAULT_CENTER_LNG);
        assert_eq!(map.zoom, DEFAULT_CITY_ZOOM);
    });
}

#[gpui::test]
fn english_locale_keeps_layer_buttons_equal_width_and_in_bounds(cx: &mut TestAppContext) {
    use crate::i18n::{set_language_preference, LanguagePreference};

    set_language_preference(LanguagePreference::EnUs);
    let (_map, cx) = cx.add_window_view(|_, cx| map(cx));
    cx.simulate_resize(size(px(644.0), px(558.0)));
    cx.run_until_parked();
    let std_btn = cx.debug_bounds("map-layer-std").unwrap();
    let sat_btn = cx.debug_bounds("map-layer-sat").unwrap();
    let viewport = cx.debug_bounds("tile-map-viewport").unwrap();
    assert_eq!(std_btn.size, sat_btn.size);
    assert!(std_btn.size.width >= px(76.0));
    assert!(std_btn.right() <= sat_btn.left());
    assert!(sat_btn.right() <= viewport.right());
    set_language_preference(LanguagePreference::System);
}
