//! 用同一窗口依次绘制四个列表，检查正文列、操作区和筛选栏在切页及缩放后仍对齐。

use super::*;
use crate::application_api::{
    MiShareTransferView, NotificationHistoryView, NotificationSource, RemoteFileCategory,
    RemoteFileEntry,
};
use crate::gpui_app::components::{PAGE_CONTROL_HEIGHT_PX, RECORD_GAP_PX, RECORD_HEIGHT_PX};
use serde_json::json;

fn with_records(
    client: AppClient,
    cx: &mut Context<InterconnectWorkspace>,
) -> InterconnectWorkspace {
    let mut snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        notification_relay_enabled: true,
        ..Default::default()
    };
    let mut files = Vec::new();
    for id in 1..=2 {
        let long_text = "示例内容".repeat(48);
        snapshot.history.push(ClipboardItemView::from_json(&json!({
            "id": id, "content": long_text,
            "is_across_devices": true, "source_device_name": "示例手机",
        })));
        snapshot
            .notifications
            .push(NotificationHistoryView::from_json(&json!({
                "id": id, "title": long_text, "content": "正文", "device_name": "示例手机",
            })));
        snapshot.notification_sources.push(NotificationSource {
            id,
            peer_id: "example-phone".into(),
            device_name: "示例手机".into(),
        });
        snapshot
            .transfers
            .push(MiShareTransferView::from_json(&json!({
                "transfer_id": format!("example-transfer-{id}"),
                "file_name": long_text, "is_complete": true,
            })));
        files.push(RemoteFileEntry {
            name: long_text,
            path: format!("/sdcard/示例-{id}"),
            parent_path: "/sdcard".into(),
            is_dir: id == 1,
            size: 2048,
            category: RemoteFileCategory::All,
            mirror_resource_url: None,
            local_cache_path: None,
        });
    }
    let services = ViewServices::with_snapshot(client, snapshot, cx);
    let mut root = InterconnectWorkspace::with_services(services, cx);
    root.remote_files
        .update(cx, |page, _| page.set_entries_for_test(files));
    root.route.nav = SidebarNavItem::Clipboard;
    root
}

#[gpui::test]
fn main_lists_align_record_columns_and_controls(cx: &mut TestAppContext) {
    use SidebarNavItem::*;
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| with_records(backend.client.clone(), cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for viewport in [minimum, initial, size(px(1200.0), px(750.0))] {
        cx.simulate_resize(viewport);
        let mut columns = None;
        let mut first_card = None;
        for (nav, row_id, icon_id, title_id, action_id) in [
            (
                Clipboard,
                "clipboard-row-1",
                "clipboard-icon-1",
                "clipboard-content-1",
                "clipboard-favorite-1",
            ),
            (
                RemoteFiles,
                "rf-row-0",
                "rf-icon-0",
                "rf-name-0",
                "rf-rename-0",
            ),
            (
                Notifications,
                "notif-card-0",
                "notif-icon-0",
                "notif-title-0",
                "notif-time-0",
            ),
            (
                MiShare,
                "mishare-transfer-0",
                "mishare-icon-0",
                "mishare-filename-0",
                "mishare-actions-0",
            ),
        ] {
            root.update(cx, |root, cx| {
                root.route.nav = nav;
                cx.notify();
            });
            cx.run_until_parked();
            let row = cx.debug_bounds(row_id).unwrap();
            let icon = cx.debug_bounds(icon_id).unwrap();
            let title = cx.debug_bounds(title_id).unwrap();
            let action = cx.debug_bounds(action_id).unwrap();
            let bounds = (row.left(), title.left(), row.right());
            assert_eq!(bounds, *columns.get_or_insert(bounds), "{nav:?}");
            let page_title = cx.debug_bounds("page-title").unwrap();
            assert_eq!(page_title.left(), icon.left(), "{nav:?}");
            assert!(
                row.left() < icon.left() && icon.right() < title.left(),
                "{nav:?}"
            );
            if nav == MiShare {
                let history_title = cx.debug_bounds("mishare-history-title").unwrap();
                assert_eq!(page_title.left(), history_title.left());
            }
            if nav == Notifications {
                let copy = cx.debug_bounds("notif-copy-0").unwrap();
                assert!(title.right() < copy.left() && copy.right() < action.left());
            }
            assert_eq!(row.size.height, px(RECORD_HEIGHT_PX), "{nav:?} {row:?}");
            assert!(
                title.size.width > px(0.) && title.right() < action.left(),
                "{nav:?}"
            );
            assert!(action.right() < row.right(), "{nav:?}");
            if matches!(nav, Clipboard | RemoteFiles) {
                let track = cx.debug_bounds("page-filter-track").unwrap();
                let first_label = cx.debug_bounds("page-filter-label-0").unwrap();
                assert_eq!(track.left(), row.left(), "{nav:?}");
                assert_eq!(first_label.left(), page_title.left(), "{nav:?}");
                assert_eq!(row, *first_card.get_or_insert(row));
                assert_eq!(row.top(), cx.debug_bounds("page-body").unwrap().top());
                let (meta_id, next_id) = if nav == Clipboard {
                    ("clipboard-meta-1", "clipboard-row-2")
                } else {
                    ("rf-meta-0", "rf-row-1")
                };
                let meta = cx.debug_bounds(meta_id).unwrap();
                assert_eq!(meta.left(), title.left());
                assert!(meta.top() > title.bottom() && meta.bottom() < row.bottom());
                let next = cx.debug_bounds(next_id).unwrap();
                assert_eq!(next.top() - row.bottom(), px(RECORD_GAP_PX));
            }
            let control = match nav {
                MiShare => "mishare-filters",
                RemoteFiles => "rf-search",
                _ => "page-search",
            };
            assert_eq!(
                cx.debug_bounds(control).unwrap().size.height,
                px(PAGE_CONTROL_HEIGHT_PX)
            );
        }
    }
}

#[gpui::test]
fn clipboard_filter_label_stays_aligned_when_switching_categories(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_root, cx) = cx.add_window_view(|_, cx| with_records(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let left = cx.debug_bounds("page-title").unwrap().left();
    for label in ["page-filter-label-1", "page-filter-label-0"] {
        let target = cx.debug_bounds(label).unwrap();
        cx.simulate_click(target.center(), Default::default());
        cx.run_until_parked();
        let selected = cx.debug_bounds("page-filter-selected").unwrap();
        let active_label = cx.debug_bounds(label).unwrap();
        let first_label = cx.debug_bounds("page-filter-label-0").unwrap();
        assert_eq!(selected.center().x, active_label.center().x);
        assert_eq!(first_label.left(), left);
    }
}

#[gpui::test]
fn file_delete_hover_preserves_rename_and_click_requires_confirmation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| with_records(backend.client.clone(), cx));
    root.update(cx, |root, cx| {
        root.route.nav = SidebarNavItem::RemoteFiles;
        cx.notify();
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let name = cx.debug_bounds("rf-name-0").unwrap();
    let rename = cx.debug_bounds("rf-rename-0").unwrap();
    cx.simulate_mouse_move(name.center(), None, Default::default());
    cx.run_until_parked();
    let delete = cx.debug_bounds("rf-delete-0").unwrap();
    assert_eq!(cx.debug_bounds("rf-rename-0"), Some(rename));
    assert!(delete.left() > rename.right());
    cx.simulate_click(delete.center(), Default::default());
    cx.run_until_parked();
    let confirm = cx.debug_bounds("rf-confirm-delete-0").unwrap();
    assert!(confirm.right() < cx.debug_bounds("rf-row-0").unwrap().right());
    assert!(cx.debug_bounds("rf-row-1").is_some());
}
