use super::*;
use crate::gpui_app::store::{test_support::TestBackend, ViewServices};
use gpui::{TestAppContext, VisualTestContext};

fn click(id: &'static str, cx: &mut VisualTestContext) {
    let button = cx
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("找不到控件 {id}"));
    let bounds = cx.debug_bounds("settings-panel").unwrap();
    assert!(
        button.right() <= bounds.right() && button.bottom() <= bounds.bottom(),
        "{id} 超出弹窗"
    );
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
}

#[gpui::test]
async fn diagnostic_actions_are_scoped_to_the_panel(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    backend.seed_diagnostic_logs();
    let (view, cx) = cx.add_window_view(|_, cx| {
        ControlCenterModal::new(
            ViewServices::with_snapshot(backend.client.clone(), Default::default(), cx),
            cx,
        )
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-diagnostics", cx);
    let title = cx.debug_bounds("settings-title").unwrap();
    let copy = cx.debug_bounds("settings-copy-all").unwrap();
    let close = cx.debug_bounds("settings-close").unwrap();
    let open = cx.debug_bounds("diag-logs").unwrap();
    let export_entry = cx.debug_bounds("diag-export").unwrap();
    assert!(title.right() <= copy.left() && copy.right() <= close.left());
    assert!(open.top() >= copy.bottom() && open.bottom() <= export_entry.top());
    click("diag-logs", cx);
    cx.condition(&view, |v, _| !v.logs.loading).await;
    cx.run_until_parked();
    let back = cx.debug_bounds("diag-logs").unwrap();
    let logs_title = cx.debug_bounds("settings-title").unwrap();
    let logs_export = cx.debug_bounds("diag-export").unwrap();
    assert!(cx.debug_bounds("settings-copy-all").is_none());
    assert!(back.right() <= logs_title.left());
    assert!(logs_title.right() <= logs_export.left() && logs_export.right() <= close.left());
    click("logs-pause", cx);
    assert!(view.read_with(cx, |v, _| v.logs.paused && v.logs.subscription.is_none()));
    click("logs-business", cx);
    click("log-option-7", cx);
    assert_eq!(view.read_with(cx, |v, _| v.logs.business), Some("互传"));
    view.read_with(cx, |v, _| {
        let lines = v.logs.matching("WLAN");
        assert_eq!(lines.len(), 3);
        assert_eq!(v.logs.matching("WLAN → BLE").len(), 1);
        assert!(v.logs.stats(&lines).contains("阶段失败 1   回退 1"));
    });
    click("log-row-0", cx);
    assert!(view.read_with(cx, |v, _| v.logs.expanded.is_some()));
    click("logs-trace-0", cx);
    view.read_with(cx, |v, cx| {
        let search = v.logs.search.read(cx).text();
        assert_eq!(search.len(), 32);
        assert_eq!(v.logs.matching(&search).len(), 3);
        assert!(v.logs.expanded.is_none());
    });
    click("page-search-clear", cx);
    click("logs-level", cx);
    click("log-option-2", cx);
    assert_eq!(view.read_with(cx, |v, _| v.logs.matching("").len()), 1);
    click("logs-writing", cx);
    click("log-option-4", cx);
    cx.condition(&view, |v, _| {
        !v.logs.writing && v.logs.report.settings.level == LogLevel::Debug
    })
    .await;
    cx.run_until_parked();
    click("logs-clear", cx);
    assert!(
        view.read_with(cx, |v, _| v.confirm.is_confirming("clear-logs")
            && !v.logs.writing)
    );
    click("logs-clear", cx);
    cx.condition(&view, |v, _| !v.logs.writing).await;
    cx.run_until_parked();
    let destination = tempfile::tempdir().unwrap();
    click("diag-export", cx);
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![destination.path().to_owned()])
    });
    cx.condition(&view, |v, _| !v.logs.exporting).await;
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    click("logs-pause", cx);
    click("ctrl-nav-about", cx);
    assert!(view.read_with(cx, |v, _| !v.logs.open && v.logs.subscription.is_none()));
}
