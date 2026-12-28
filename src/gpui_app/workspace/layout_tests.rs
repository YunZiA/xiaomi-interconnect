//! 通过工作台实际绘制结果检查跨页对齐。直接切换底座，避免激活文件查询和云同步。

use super::*;
use crate::application_api::{AppSnapshot, CloudFindDeviceView, DeviceInfo};
use crate::gpui_app::components::{
    PAGE_HEADER_HEIGHT_PX, RECORD_SIDE_PADDING_PX, WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{px, size, TestAppContext};

mod records;
mod updates;

fn workspace(client: AppClient, cx: &mut Context<InterconnectWorkspace>) -> InterconnectWorkspace {
    let services = ViewServices::with_snapshot(
        client,
        AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![DeviceInfo::from_json(&serde_json::json!({
                "device_id": "example-phone",
                "device_name": "用于检查标题截断的示例手机".repeat(6),
                "device_type": "xiaomi_phone",
            }))]
            .into(),
            ..Default::default()
        },
        cx,
    );
    services.update_cloud(cx, false, |snapshot| {
        snapshot.synced_at_ms = 1;
        snapshot.find_devices = (0..10)
            .map(|index| CloudFindDeviceView {
                fid: format!("example-{index}"),
                display_name: format!("示例设备 {index}"),
                can_stop_ring: true,
                ..Default::default()
            })
            .collect();
    });
    InterconnectWorkspace::with_services(services, cx)
}

#[gpui::test]
fn pages_align_titles_tools_and_content_when_resized(cx: &mut TestAppContext) {
    use SidebarNavItem::*;
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [initial, minimum, size(px(1200.0), px(750.0))] {
        cx.simulate_resize(size);
        let mut editor_bounds = None;
        let mut filter_bounds = None;
        for nav in [
            FindDevice,
            Clipboard,
            MiShare,
            Notifications,
            RemoteFiles,
            CloudGallery,
            CloudNotes,
            CloudTodos,
        ] {
            root.update(cx, |root, cx| {
                root.route.nav = nav;
                cx.notify();
            });
            cx.run_until_parked();
            let sidebar = cx.debug_bounds("workspace-sidebar").unwrap();
            let first_item = cx.debug_bounds("sb-interconnect").unwrap();
            let header = cx.debug_bounds("page-header").unwrap();
            let title = cx.debug_bounds("page-title").unwrap();
            let tools = cx.debug_bounds("page-tools").unwrap();
            let body = cx.debug_bounds("page-body").unwrap();
            let inset = if size == minimum { px(18.0) } else { px(24.0) };
            assert_eq!(header.left(), sidebar.right(), "{nav:?}");
            if cfg!(target_os = "macos") {
                assert_eq!(first_item.top(), header.bottom(), "{nav:?}");
            } else {
                assert_eq!(first_item.center().y, header.center().y, "{nav:?}");
            }
            let footer = cx.debug_bounds("sidebar-account-footer").unwrap();
            assert_eq!(footer.left(), first_item.left(), "{nav:?}");
            assert_eq!(footer.right(), first_item.right(), "{nav:?}");
            assert_eq!(header.size.height, px(PAGE_HEADER_HEIGHT_PX), "{nav:?}");
            let title_offset = if matches!(nav, Clipboard | MiShare | Notifications | RemoteFiles) {
                px(RECORD_SIDE_PADDING_PX)
            } else {
                px(0.0)
            };
            assert_eq!(
                title.left(),
                header.left() + inset + title_offset,
                "{nav:?}"
            );
            assert_eq!(title.center().y, header.center().y, "{nav:?}");
            assert!(
                title.size.width > px(0.0) && title.right() < tools.left(),
                "{nav:?}"
            );
            assert!(
                tools.right() <= header.right() - px(WIN_CONTROLS_SAFE_RIGHT_PX),
                "{nav:?}"
            );
            if let Some(actions) = cx.debug_bounds("page-actions") {
                assert_eq!(actions.right(), tools.right(), "{nav:?}");
                assert!(actions.left() >= tools.left(), "{nav:?}");
            }
            if matches!(nav, Clipboard | RemoteFiles) {
                let filters = cx.debug_bounds("page-filters").unwrap();
                assert_eq!(filters, *filter_bounds.get_or_insert(filters));
                assert_eq!(filters.top(), header.bottom());
                assert_eq!(body.top(), filters.bottom());
            } else {
                assert_eq!(body.top(), header.bottom(), "{nav:?}");
            }
            if nav == FindDevice {
                let hub = cx.debug_bounds("device-hub").unwrap();
                let toolbar = cx.debug_bounds("device-toolbar").unwrap();
                let image = cx.debug_bounds("device-image-0").unwrap();
                assert_eq!(hub.top(), body.top());
                assert_eq!(hub.center().x, body.center().x);
                assert_eq!(toolbar.center().x, image.center().x);
                assert!(hub.left() >= title.left() && toolbar.left() >= title.left());
                assert!(image.bottom() < toolbar.top() && toolbar.bottom() <= hub.bottom());
            }
            if nav == MiShare {
                let card = cx.debug_bounds("device-card-0").unwrap();
                let name = cx.debug_bounds("device-name-0").unwrap();
                let image = cx.debug_bounds("mishare-image-0").unwrap();
                assert_eq!(title.left(), image.left());
                assert_eq!(card.left(), header.left() + inset);
                assert_eq!(card.top(), body.top());
                assert_eq!(card.right(), body.right() - inset);
                assert_eq!(card.size.height, px(82.0));
                assert!(name.left() > card.left() && name.right() < card.right());
            }
            if matches!(nav, CloudNotes | CloudTodos) {
                let list = cx.debug_bounds("editor-list").unwrap();
                let editor = cx.debug_bounds("editor-content").unwrap();
                let switch = cx.debug_bounds("editor-switch-page").unwrap();
                let bounds = (list, editor, switch);
                assert_eq!(bounds, *editor_bounds.get_or_insert(bounds));
                assert_eq!(list.left(), title.left());
                assert_eq!(list.top(), editor.top());
                assert_eq!(editor.right(), header.right() - inset);
            }
        }
    }
}

#[gpui::test]
fn cloud_find_fills_the_pane_and_keeps_actions_above_the_scale(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    root.update(cx, |root, cx| {
        root.route.nav = SidebarNavItem::CloudFind;
        root.services.update_cloud(cx, false, |snapshot| {
            let dev = &mut snapshot.find_devices[0];
            dev.display_name = "示例设备名称".repeat(18);
            dev.address = "示例街道示例大楼".repeat(30);
            dev.latitude = Some(0.0);
            dev.longitude = Some(0.0);
            dev.location_update_time = 1;
            dev.battery_level = Some(100);
        });
        cx.notify();
    });
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [initial, minimum, size(px(1200.0), px(750.0))] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let sidebar = cx.debug_bounds("workspace-sidebar").unwrap();
        let map = cx.debug_bounds("tile-map-viewport").unwrap();
        assert_eq!(map, cx.debug_bounds("page-body").unwrap());
        assert_eq!(map.left(), sidebar.right());
        assert_eq!(map.right(), size.width - px(1.0));
        assert_eq!(map.top(), sidebar.top());
        assert_eq!(map.bottom(), sidebar.bottom());
        let panel = cx.debug_bounds("find-panel").unwrap();
        let header = cx.debug_bounds("find-header").unwrap();
        let devices = cx.debug_bounds("find-device-list").unwrap();
        let controls = cx.debug_bounds("tile-map-controls").unwrap();
        let actions = cx.debug_bounds("find-device-actions").unwrap();
        let scale = cx.debug_bounds("map-scale").unwrap();
        let label = cx.debug_bounds("map-label-0").unwrap();
        assert_eq!(header.size.height, px(PAGE_HEADER_HEIGHT_PX));
        assert!(header.bottom() <= devices.top() && devices.bottom() < actions.top());
        assert!(panel.bottom() < scale.top(), "{panel:?} {scale:?}");
        assert!(panel.right() < label.left() && panel.right() < controls.left());
        assert_eq!(
            controls.right(),
            cx.debug_bounds("map-zoom-in-btn").unwrap().right()
        );
        if !cfg!(target_os = "macos") {
            assert!(controls.top() >= map.top() + px(PAGE_HEADER_HEIGHT_PX));
        }
        for button in [
            "find-card-copy-btn",
            "find-card-open-map-btn",
            "find-card-ring-btn",
            "find-card-stop-ring-btn",
            "find-card-locate-btn",
        ] {
            let bounds = cx.debug_bounds(button).unwrap();
            assert!(
                bounds.left() >= actions.left() && bounds.right() <= actions.right(),
                "{button} {bounds:?}"
            );
        }
    }
}

#[gpui::test]
fn cloud_find_panel_and_location_changes_leave_map_controls_in_place(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    root.update(cx, |root, cx| {
        root.route.nav = SidebarNavItem::CloudFind;
        cx.notify();
    });
    cx.run_until_parked();
    let stable = [
        "find-sync",
        "tile-map-controls",
        "map-zoom-in-btn",
        "map-zoom-out-btn",
    ];
    let before = stable.map(|id| cx.debug_bounds(id).unwrap());
    assert!(cx.debug_bounds("map-focus-selected-btn").is_none());
    root.update(cx, |root, cx| {
        root.services.update_cloud(cx, false, |snapshot| {
            let dev = &mut snapshot.find_devices[1];
            dev.latitude = Some(0.0);
            dev.longitude = Some(0.0);
        });
    });
    cx.run_until_parked();
    let row = cx.debug_bounds("find-row-1").unwrap();
    cx.simulate_click(row.center(), Default::default());
    assert!(cx.debug_bounds("map-focus-selected-btn").is_some());
    assert_eq!(before, stable.map(|id| cx.debug_bounds(id).unwrap()));
    let pin = cx.debug_bounds("map-pin-0").unwrap();
    let list = cx.debug_bounds("find-device-list").unwrap();
    cx.simulate_event(gpui::ScrollEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-2000.0))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert!(list.contains(&cx.debug_bounds("find-row-9").unwrap().center()));
    assert_eq!(pin, cx.debug_bounds("map-pin-0").unwrap());
    let collapse = cx.debug_bounds("find-toggle").unwrap();
    cx.simulate_click(collapse.center(), Default::default());
    assert!(cx.debug_bounds("find-device-list").is_none());
    assert!(cx.debug_bounds("find-device-actions").is_none());
    assert_eq!(pin, cx.debug_bounds("map-pin-0").unwrap());
    cx.simulate_click(pin.center(), Default::default());
    assert!(cx.debug_bounds("find-device-actions").is_some());
    root.update(cx, |root, cx| {
        root.services.update_cloud(cx, false, |snapshot| {
            snapshot.find_devices.remove(0);
            snapshot.find_devices.truncate(1);
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-device-list").is_none());
    assert!(cx.debug_bounds("find-device-actions").is_some());
    assert_eq!(before, stable.map(|id| cx.debug_bounds(id).unwrap()));
    root.update(cx, |root, cx| {
        root.services
            .update_cloud(cx, false, |snapshot| snapshot.find_devices.clear());
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-toggle").is_none());
    assert!(cx.debug_bounds("find-device-actions").is_none());
    assert_eq!(before, stable.map(|id| cx.debug_bounds(id).unwrap()));
}

#[gpui::test]
fn clearing_a_search_keeps_the_field_in_place(cx: &mut TestAppContext) {
    use SidebarNavItem::*;
    let backend = TestBackend::new();
    // 搜索和清空均会触发文件查询，布局测试只需要输入事件与取消后的重绘。
    backend.client.system().shutdown();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    for nav in [
        Clipboard,
        Notifications,
        RemoteFiles,
        CloudNotes,
        CloudTodos,
    ] {
        root.update(cx, |root, cx| {
            root.route.nav = nav;
            cx.notify();
        });
        cx.run_until_parked();
        let id = if nav == RemoteFiles {
            "rf-search"
        } else {
            "page-search"
        };
        let search = cx.debug_bounds(id).unwrap();
        assert!(cx.debug_bounds("page-search-clear").is_none());
        cx.simulate_click(search.center(), Default::default());
        cx.simulate_keystrokes("x");
        let clear = cx.debug_bounds("page-search-clear").unwrap();
        assert_eq!(cx.debug_bounds(id).unwrap(), search, "{nav:?}");
        assert!(clear.right() <= search.right() && clear.left() > search.center().x);
        cx.simulate_click(clear.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("page-search-clear").is_none(), "{nav:?}");
        assert_eq!(cx.debug_bounds(id).unwrap(), search, "{nav:?}");
    }
}

#[gpui::test]
fn scope_menus_follow_the_trigger_and_intercept_outside_clicks(cx: &mut TestAppContext) {
    use SidebarNavItem::*;
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for nav in [Notifications, RemoteFiles, CloudNotes, CloudGallery] {
        root.update(cx, |root, cx| {
            root.route.nav = nav;
            cx.notify();
        });
        cx.simulate_resize(initial);
        cx.run_until_parked();
        let id = if nav == RemoteFiles {
            "rf-device-scope-btn"
        } else {
            "page-scope"
        };
        let button = cx.debug_bounds(id).unwrap();
        cx.simulate_click(button.center(), Default::default());
        cx.simulate_resize(minimum);
        cx.run_until_parked();
        let button = cx.debug_bounds(id).unwrap();
        let menu = cx.debug_bounds("page-scope-menu").unwrap();
        assert_eq!(menu.left(), button.left(), "{nav:?}");
        assert!(menu.top() > button.bottom() && menu.bottom() <= minimum.height);
        // 点击菜单内边距应由面板吞掉。点击菜单外的页面标题才关闭菜单。
        cx.simulate_click(
            menu.origin + gpui::point(px(5.0), px(5.0)),
            Default::default(),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("page-scope-menu").is_some(), "{nav:?}");
        let title = cx.debug_bounds("page-title").unwrap();
        cx.simulate_click(title.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("page-scope-menu").is_none(), "{nav:?}");
    }
}

#[gpui::test]
fn many_folders_scroll_inside_the_menu_at_minimum_size(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    root.update(cx, |root, cx| {
        root.services.update_cloud(cx, false, |snapshot| {
            snapshot.note_folders.resize_with(30, Default::default);
            for (idx, folder) in snapshot.note_folders.iter_mut().enumerate() {
                folder.sync_id = format!("example-folder-{idx}");
                folder.name = format!("示例文件夹 {idx}");
            }
        });
        root.select_sidebar_item(SidebarNavItem::CloudNotes, cx);
    });
    cx.run_until_parked();
    let scope = cx.debug_bounds("page-scope").unwrap();
    cx.simulate_click(scope.center(), Default::default());
    cx.run_until_parked();
    let menu = cx.debug_bounds("page-scope-menu").unwrap();
    assert!(menu.bottom() < minimum.height);
    cx.simulate_event(gpui::ScrollEvent {
        position: menu.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(-2000.0))),
        ..Default::default()
    });
    cx.run_until_parked();
    let add = cx.debug_bounds("note-add-folder").unwrap();
    assert!(
        add.top() > menu.top() && add.bottom() <= menu.bottom(),
        "{menu:?} {add:?}"
    );
}

#[gpui::test]
fn detail_back_and_editor_switch_remain_clickable(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    let header = cx.debug_bounds("page-header").unwrap();
    root.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("detail-header").unwrap(), header);
    let back = cx.debug_bounds("detail-back").unwrap();
    cx.simulate_click(back.center(), Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("page-header").unwrap(), header);
    root.update(cx, |root, cx| {
        root.select_sidebar_item(SidebarNavItem::CloudNotes, cx)
    });
    for target in [SidebarNavItem::CloudTodos, SidebarNavItem::CloudNotes] {
        cx.run_until_parked();
        let switch = cx.debug_bounds("editor-switch-page").unwrap();
        cx.simulate_click(switch.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(root.read_with(cx, |root, _| root.route.page()), target);
    }
}

#[gpui::test]
fn clipboard_header_groups_actions_and_aligns_trailing_icon(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let sample_item = crate::application_api::ClipboardItemView::from_json(&serde_json::json!({
        "id": 7,
        "content": "示例剪贴板记录",
        "mime_type": "text/plain",
        "is_favorite": false,
    }));
    let (root, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::with_snapshot(
            backend.client.clone(),
            AppSnapshot {
                logged_in: true,
                history: vec![sample_item].into(),
                ..Default::default()
            },
            cx,
        );
        let mut root = InterconnectWorkspace::with_services(services, cx);
        root.route.nav = SidebarNavItem::Clipboard;
        root
    });
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [initial, minimum] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let header = cx.debug_bounds("page-header").unwrap();
        let title = cx.debug_bounds("page-title").unwrap();
        let search = cx.debug_bounds("page-search").unwrap();
        let actions = cx.debug_bounds("page-actions").unwrap();
        let sort = cx.debug_bounds("clipboard-sort").unwrap();
        let clear = cx.debug_bounds("clipboard-clear").unwrap();
        assert_eq!(search.center().y, title.center().y, "{size:?}");
        assert_eq!(sort.center().y, title.center().y, "{size:?}");
        assert_eq!(clear.center().y, title.center().y, "{size:?}");
        assert!(
            sort.left() - search.right() > clear.left() - sort.right(),
            "搜索框与操作组之间应大于同组图标间距: {search:?} {sort:?} {clear:?}"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(clear.right(), actions.right() + px(6.0), "{size:?}");
            assert!(clear.right() <= header.right() - px(12.0), "{size:?}");
        }
    }
    let clear = cx.debug_bounds("clipboard-clear").unwrap();
    cx.simulate_click(clear.center(), Default::default());
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("clipboard-clear").is_none(),
        "点击尾端图标按钮应正常切换为确认清空按钮"
    );
    assert!(
        cx.debug_bounds("clipboard-clear-confirm").is_some(),
        "确认态应展示写明范围与条数的清空胶囊"
    );
    let _ = root;
}

#[gpui::test]
fn clipboard_clear_hides_on_filter_or_search_and_when_only_favorites_remain(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let items = vec![
        crate::application_api::ClipboardItemView::from_json(&serde_json::json!({
            "id": 1,
            "content": "示例非收藏记录一",
            "mime_type": "text/plain",
            "is_favorite": false,
        })),
        crate::application_api::ClipboardItemView::from_json(&serde_json::json!({
            "id": 2,
            "content": "示例收藏记录",
            "mime_type": "text/plain",
            "is_favorite": true,
        })),
    ];
    let initial_items = items.clone();
    let (root, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::with_snapshot(
            backend.client.clone(),
            AppSnapshot {
                logged_in: true,
                history: initial_items.into(),
                history_clearable_count: 1,
                history_has_favorites: true,
                ..Default::default()
            },
            cx,
        );
        let mut root = InterconnectWorkspace::with_services(services, cx);
        root.route.nav = SidebarNavItem::Clipboard;
        root
    });
    let restore_history = |root: &Entity<InterconnectWorkspace>,
                           cx: &mut gpui::VisualTestContext| {
        root.update(cx, |root, cx| {
            root.update_snapshot(Domain::Clipboard, cx, |snapshot| {
                snapshot.history = items.clone().into();
                snapshot.history_clearable_count = 1;
                snapshot.history_has_favorites = true;
            });
        });
        cx.run_until_parked();
    };
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    // 默认「全部」且无搜索词时展示清空按钮，点击进入确认态。
    let clear = cx.debug_bounds("clipboard-clear").unwrap();
    cx.simulate_click(clear.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("clipboard-clear").is_none());
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_some());

    // 切换分类筛选后隐藏清空入口并重置确认态（即便筛选结果仍有非收藏项）。
    let second_filter = cx.debug_bounds("page-filter-label-1").unwrap();
    cx.simulate_click(second_filter.center(), Default::default());
    cx.run_until_parked();
    restore_history(&root, cx);
    assert!(cx.debug_bounds("clipboard-clear").is_none());
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_none());

    // 切回「全部」并收到查询结果后恢复图标态，不再停留在确认态。
    let all_filter = cx.debug_bounds("page-filter-label-0").unwrap();
    cx.simulate_click(all_filter.center(), Default::default());
    cx.run_until_parked();
    restore_history(&root, cx);
    let clear = cx.debug_bounds("clipboard-clear").unwrap();
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_none());

    // 进入确认态后输入搜索词，清空入口隐藏并重置确认态。
    cx.simulate_click(clear.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_some());
    let search = cx.debug_bounds("page-search").unwrap();
    cx.simulate_click(search.center(), Default::default());
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    restore_history(&root, cx);
    assert!(cx.debug_bounds("clipboard-clear").is_none());
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_none());

    // 清空搜索词并收到查询结果后恢复图标态。
    let search_clear = cx.debug_bounds("page-search-clear").unwrap();
    cx.simulate_click(search_clear.center(), Default::default());
    cx.run_until_parked();
    restore_history(&root, cx);
    assert!(cx.debug_bounds("clipboard-clear").is_some());

    // 当剩余记录全部为收藏（无可清空项）时隐藏清空入口。
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            for item in snapshot.history.iter_mut() {
                item.is_favorite = true;
            }
            snapshot.history_clearable_count = 0;
            snapshot.history_has_favorites = true;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("clipboard-clear").is_none());
    assert!(cx.debug_bounds("clipboard-clear-confirm").is_none());
}
