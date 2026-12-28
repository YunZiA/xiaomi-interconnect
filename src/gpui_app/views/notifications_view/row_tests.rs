//! 使用隔离快照验证通知分组、文字截断、点击展开正文与行内操作的点击边界。

use super::*;
use crate::application_api::{AppSnapshot, NotificationHistoryView, NotificationSource};
use crate::gpui_app::components::{RECORD_SIDE_PADDING_PX, SIDEBAR_WIDTH_PX};
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{TestAppContext, VisualTestContext};

const LONG_CONTENT: &str =
    "第一行示例通知正文\n第二行示例通知正文\n第三行示例通知正文\n第四行示例通知正文\n验证码为 123456";

fn example_view(backend: &TestBackend, cx: &mut Context<NotificationsView>) -> NotificationsView {
    let mut snapshot = AppSnapshot {
        cross_device_flow_enabled: true,
        notification_relay_enabled: true,
        ..Default::default()
    };
    let mut scope = ScopeIndex::default();
    for id in 0..3 {
        let device = format!("{} {id}", "示例设备".repeat(10));
        let mut item = NotificationHistoryView::from_json(&serde_json::json!({
            "id": id,
            "device_name": device,
            "title": format!("{} (100 条以上新消息)", "示例会话".repeat(24)),
            "content": if id == 1 { LONG_CONTENT } else { "示例正文" },
            "verify_code": if id == 1 { "123456" } else { "" },
            "timestamp_ms": if id < 2 { 1_735_732_800_000_i64 } else { 1_735_646_400_000_i64 },
        }));
        item.app_label = "示例应用".repeat(12);
        snapshot.notifications.push(item);
        snapshot.notification_sources.push(NotificationSource {
            id,
            peer_id: format!("example-{id}"),
            device_name: device,
        });
    }
    scope.update(&snapshot, &NotificationDeviceScope::All);
    let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
    let mut view = NotificationsView::new(services, cx);
    view.scope_index = scope;
    view
}

#[gpui::test]
fn day_groups_align_long_titles_counts_and_time_on_hover(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| example_view(&backend, cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for mut size in [minimum, initial, gpui::size(px(1200.0), px(750.0))] {
        size.width -= px(SIDEBAR_WIDTH_PX + 2.0);
        cx.simulate_resize(size);
        cx.run_until_parked();
        let card = cx.debug_bounds("notif-card-0").unwrap();
        let heading = cx.debug_bounds("notif-day-0").unwrap();
        let title = cx.debug_bounds("notif-title-0").unwrap();
        let badge = cx.debug_bounds("notif-count-0").unwrap();
        let time = cx.debug_bounds("notif-time-0").unwrap();
        assert_eq!(heading.left(), card.left() + px(RECORD_SIDE_PADDING_PX));
        let page_title = cx.debug_bounds("page-title").unwrap();
        let icon = cx.debug_bounds("notif-icon-0").unwrap();
        assert_eq!(page_title.left(), heading.left());
        assert_eq!(icon.left(), heading.left());
        assert_eq!(heading.bottom(), card.top());
        assert!(cx.debug_bounds("notif-day-1").is_none());
        assert_eq!(
            card.bottom() + px(8.0),
            cx.debug_bounds("notif-card-1").unwrap().top()
        );
        assert_eq!(
            cx.debug_bounds("notif-day-2").unwrap().left(),
            heading.left()
        );
        assert_eq!(
            title.left(),
            cx.debug_bounds("notif-preview-0").unwrap().left()
        );
        let copy = cx.debug_bounds("notif-copy-0").unwrap();
        assert!(title.size.width > px(0.0) && title.right() < badge.left());
        assert!(badge.right() < copy.left() && copy.right() < time.left() && time.right() < card.right());
        cx.simulate_mouse_move(title.center(), None, Default::default());
        cx.run_until_parked();
        let delete = cx.debug_bounds("notif-delete-0").unwrap();
        assert!(
            badge.right() < copy.left()
                && copy.right() < delete.left()
                && delete.right() < time.left()
        );
        assert_eq!(cx.debug_bounds("notif-title-0"), Some(title));
        assert_eq!(cx.debug_bounds("notif-time-0"), Some(time));
    }
}

fn click(target: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx.debug_bounds(target).unwrap();
    cx.simulate_click(bounds.center(), Default::default());
    cx.run_until_parked();
}

fn clipboard(cx: &mut VisualTestContext) -> Option<String> {
    cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

#[gpui::test]
fn card_click_expands_without_overwriting_clipboard_and_buttons_stay_isolated(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    // 只检查 GPUI 测试剪贴板与乐观快照，避免后台命令写入系统剪贴板。
    backend.client.system().shutdown();
    let (view, cx) = cx.add_window_view(|_, cx| example_view(&backend, cx));
    cx.simulate_resize(gpui::size(px(644.0), px(558.0)));
    cx.run_until_parked();

    let collapsed_height = cx.debug_bounds("notif-preview-1").unwrap().size.height;
    // 单击卡片仅展开完整正文，绝不覆盖系统/测试剪贴板。
    click("notif-preview-1", cx);
    assert_eq!(clipboard(cx), None);
    view.read_with(cx, |view, _| assert!(view.expanded_ids.contains(&1)));
    let expanded_height = cx.debug_bounds("notif-preview-1").unwrap().size.height;
    assert!(expanded_height > collapsed_height);

    // 显式点击复制按钮才复制完整正文，且不改变展开态。
    click("notif-copy-1", cx);
    assert_eq!(clipboard(cx).as_deref(), Some(LONG_CONTENT));
    view.read_with(cx, |view, _| assert!(view.expanded_ids.contains(&1)));

    // 点击验证码按钮仅复制验证码，不折叠卡片。
    click("notif-copy-code-1", cx);
    assert_eq!(clipboard(cx).as_deref(), Some("123456"));
    view.read_with(cx, |view, _| assert!(view.expanded_ids.contains(&1)));

    // 点击删除按钮仅删除该条通知，不覆盖剪贴板。
    let first = cx.debug_bounds("notif-title-0").unwrap();
    cx.simulate_mouse_move(first.center(), None, Default::default());
    cx.run_until_parked();
    click("notif-delete-0", cx);
    assert_eq!(clipboard(cx).as_deref(), Some("123456"));
    view.read_with(cx, |view, cx| {
        let snapshot = view.snapshot(cx);
        assert_eq!(snapshot.notifications.len(), 2);
        assert_eq!(snapshot.notification_sources.len(), 2);
        assert_eq!(snapshot.notifications[0].id, 1);
        assert!(!view.expanded_ids.contains(&0));
    });
    assert!(cx.debug_bounds("notif-day-0").is_some());
    assert!(cx.debug_bounds("notif-day-1").is_some());

    // 再次单击已展开通知（删除第 0 条后位于 idx=0）应收起正文且不覆盖剪贴板。
    click("notif-preview-0", cx);
    view.read_with(cx, |view, _| assert!(!view.expanded_ids.contains(&1)));
    assert_eq!(clipboard(cx).as_deref(), Some("123456"));
}
