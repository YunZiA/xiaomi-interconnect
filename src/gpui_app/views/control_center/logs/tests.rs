use super::*;
use crate::i18n::Locale;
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

#[tokio::test]
async fn english_kcp_log_labels_keep_searchable_metric_keys() {
    let backend = TestBackend::new();
    backend.seed_diagnostic_logs();
    let report = backend.client.diagnostics().logs(None).await.unwrap().unwrap();
    let row = report
        .rows
        .into_iter()
        .find(|row| row.metrics.kcp.as_deref().is_some_and(|kcp| kcp.quota_pct.is_some()))
        .unwrap();
    let line = crate::i18n::with_test_locale(Locale::EnUs, || Line::new(row));
    assert!(line.detail.contains("File 1234567"));
    assert!(line.title.contains("Quota 30%"));
    assert!(line.title.contains("Retransmissions: 3"));
    assert!(line.full.contains("kcp_file_id=1234567"));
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
    view.update(cx, |v, cx| {
        v.logs.search.update(cx, |input, cx| input.set_text("srtt_ms", cx));
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let matches = v.logs.matching("srtt_ms");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].title.contains("12.50 MiB/s"));
        assert!(matches[0].title.contains("重传 3 段"));
        assert!(matches[0].title.contains("配额 30%"));
        let file = v.logs.matching("kcp_file_id=1234567");
        assert_eq!(file.len(), 2);
        assert!(file.iter().any(|row| row.title.contains("+1.0 s  0.00 MiB/s")));
        assert!(v.logs.stats(&file).contains("平均 1200 ms"));
    });
    click("log-row-0", cx);
    view.read_with(cx, |v, _| {
        let detail = v.logs.expanded.as_deref().unwrap();
        assert!(detail.contains("srtt_ms=2.750"));
        assert!(detail.contains("rmt_wnd=1024"));
        assert!(detail.contains("token_wait_ms=13.250"));
        assert!(detail.contains("slot_wait_ms=29.500"));
        assert!(detail.contains("burst_loss_shrinks=2"));
    });
    click("page-search-clear", cx);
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
