//! 使用隔离窗口检查各接收阶段的布局和操作，不发起传输或打开真实文件。

use super::{ConfirmPhase, MiShareConfirmWindow};
use crate::gpui_app::{components::focus, mishare_window};
use crate::i18n::{with_test_locale, Locale};
use gpui::{px, Entity, TestAppContext, VisualTestContext};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn confirm_window(
    sender: String,
    network_switch: bool,
    cx: &mut TestAppContext,
) -> (Entity<MiShareConfirmWindow>, &mut VisualTestContext) {
    cx.update(focus::bind_keys);
    cx.update(mishare_window::bind_mishare_window_keys);
    let (view, window) = cx.add_window_view(|window, cx| {
        let dialog = MiShareConfirmWindow::new(
            "示例报告.pdf".into(),
            1024,
            sender,
            None,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            window.window_handle(),
            true,
            false,
            network_switch,
            None,
            cx,
        );
        window.focus(&dialog.focus_handle, cx);
        dialog
    });
    window.simulate_resize(mishare_window::window_sizes().1);
    window.run_until_parked();
    (view, window)
}

#[gpui::test]
fn mishare_confirm_window_keeps_size_visible_beside_long_sender(cx: &mut TestAppContext) {
    let (view, window) = confirm_window("示例手机".repeat(20), false, cx);
    view.update(window, |dialog, cx| {
        dialog.file_name = format!("{}.pdf", "示例报告".repeat(20));
        cx.notify();
    });
    let (initial, minimum) = mishare_window::window_sizes();
    let widths = [initial, minimum].map(|size| {
        window.simulate_resize(size);
        window.run_until_parked();
        let sender = window.debug_bounds("mishare-confirm-sender").unwrap();
        let file_size = window.debug_bounds("mishare-confirm-size").unwrap();
        let name = window.debug_bounds("mishare-confirm-filename").unwrap();
        assert_eq!(sender.left(), name.left());
        assert_eq!(file_size.left() - sender.right(), px(8.0));
        assert_eq!(file_size.top(), sender.top());
        assert_eq!(file_size.right(), size.width - px(16.0));
        assert_eq!(file_size.right(), name.right());
        file_size.size.width
    });
    assert_eq!(widths[0], widths[1]);
}

#[gpui::test]
fn transfer_phases_keep_summary_in_place_and_swap_footer(cx: &mut TestAppContext) {
    let (view, window) = confirm_window("示例手机".into(), false, cx);
    let name = window.debug_bounds("mishare-confirm-filename").unwrap();
    let sender = window.debug_bounds("mishare-confirm-sender").unwrap();
    let reject = window.debug_bounds("mishare-confirm-reject").unwrap();
    let accept = window.debug_bounds("mishare-confirm-accept").unwrap();
    assert_eq!(reject.size, accept.size);
    assert!(sender.bottom() < reject.top());
    assert!(sender.right() < window.debug_bounds("mishare-confirm-size").unwrap().left());
    view.update(window, |dialog, cx| {
        dialog.phase = ConfirmPhase::Receiving {
            transferred_bytes: 512,
            total_bytes: 1024,
            pct: 50,
        };
        cx.notify();
    });
    window.run_until_parked();
    assert_eq!(window.debug_bounds("mishare-confirm-filename"), Some(name));
    assert_eq!(window.debug_bounds("mishare-confirm-sender"), Some(sender));
    let progress = window.debug_bounds("mishare-confirm-progress").unwrap();
    assert_eq!(progress.top(), accept.top());
    assert_eq!(progress.left(), reject.left());
    assert_eq!(progress.right(), accept.right());
    assert!(window.debug_bounds("mishare-confirm-accept").is_none());

    view.update(window, |dialog, cx| {
        dialog.phase = ConfirmPhase::Completed {
            saved_path: "示例报告.pdf".into(),
        };
        cx.notify();
    });
    window.run_until_parked();
    assert_eq!(
        window.window_title().as_deref(),
        Some("接收完成 示例报告.pdf")
    );
    assert_eq!(window.debug_bounds("mishare-confirm-filename"), Some(name));
    assert_eq!(window.debug_bounds("mishare-confirm-sender"), Some(sender));
    assert_eq!(window.debug_bounds("mishare-open-folder"), Some(reject));
    assert_eq!(window.debug_bounds("mishare-open-file"), Some(accept));
    assert!(window.debug_bounds("mishare-confirm-progress").is_none());
    let status = window.debug_bounds("mishare-confirm-status").unwrap();
    assert_eq!(status.center().x, progress.center().x);
}

#[gpui::test]
fn missing_sender_leaves_size_aligned_with_filename(cx: &mut TestAppContext) {
    let (_view, window) = confirm_window("  ".into(), false, cx);
    assert!(window.debug_bounds("mishare-confirm-sender").is_none());
    let name = window.debug_bounds("mishare-confirm-filename").unwrap();
    let size = window.debug_bounds("mishare-confirm-size").unwrap();
    assert_eq!(name.left(), size.left());
}

#[gpui::test]
fn switch_warning_fits_and_enter_uses_focused_choice(cx: &mut TestAppContext) {
    with_test_locale(Locale::EnUs, || {
        let temp = tempfile::tempdir().unwrap();
        let result = temp.path().join("reply");
        let (view, window) = confirm_window(String::new(), true, cx);
        view.update(window, |dialog, _| dialog.out_path = Some(result.clone()));
        let warning = window.debug_bounds("mishare-network-warning").unwrap();
        let reject = window.debug_bounds("mishare-confirm-reject").unwrap();
        let title = window.debug_bounds("mishare-confirm-filename").unwrap();
        let status = window.debug_bounds("mishare-confirm-status").unwrap();
        assert!(status.bottom() <= title.top());
        assert!(warning.bottom() <= reject.top(), "{warning:?} {reject:?}");
        assert!(window.debug_bounds("mishare-confirm-size").is_none());
        window.simulate_keystrokes("tab enter");
        window.run_until_parked();
        assert_eq!(std::fs::read_to_string(result).unwrap(), "reject");
        assert!(cx.update(|app| app.windows().is_empty()));
    });
}

#[gpui::test]
fn mishare_confirm_window_retains_failed_state_without_closing(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let save_dir = temp.path().to_owned();
    let missing_file = save_dir.join("missing.pdf");
    let (view, window) = confirm_window("示例手机".into(), false, cx);
    view.update(window, |dialog, cx| {
        dialog.phase = ConfirmPhase::Completed {
            saved_path: missing_file,
        };
        cx.notify();
    });
    window.run_until_parked();
    let open = window.debug_bounds("mishare-open-file").unwrap();
    window.simulate_click(open.center(), Default::default());
    window.run_until_parked();
    view.read_with(window, |dialog, _| {
        assert!(matches!(
            dialog.phase,
            ConfirmPhase::Failed {
                saved_path: Some(_),
                ..
            }
        ));
    });
    assert_eq!(
        window.window_title().as_deref(),
        Some("打开失败 示例报告.pdf")
    );
    let reason = window
        .debug_bounds("mishare-confirm-failed-reason")
        .unwrap();
    let retry = window.debug_bounds("mishare-failed-retry-open").unwrap();
    assert!(reason.bottom() < retry.top());
    assert!(window.debug_bounds("mishare-failed-open-dir").is_some());
    assert!(window.debug_bounds("mishare-failed-view-records").is_some());
    assert!(window.debug_bounds("mishare-failed-close").is_some());
    window.simulate_click(retry.center(), Default::default());
    window.run_until_parked();
    assert_eq!(
        window.debug_bounds("mishare-failed-retry-open"),
        Some(retry)
    );

    view.update(window, |dialog, cx| {
        dialog.enter_failed("示例连接已中断".repeat(40), None, save_dir, cx);
    });
    window.run_until_parked();
    assert_eq!(
        window.window_title().as_deref(),
        Some("接收失败 示例报告.pdf")
    );
    assert!(window.debug_bounds("mishare-failed-open-dir").is_some());
    assert!(window.debug_bounds("mishare-failed-view-records").is_some());
    assert!(window.debug_bounds("mishare-failed-retry-open").is_none());
    let close = window.debug_bounds("mishare-failed-close").unwrap();
    let reason = window
        .debug_bounds("mishare-confirm-failed-reason")
        .unwrap();
    assert!(reason.bottom() < close.top());
    assert!(close.bottom() <= mishare_window::window_sizes().1.height);
    window.simulate_click(close.center(), Default::default());
    window.run_until_parked();
    assert!(cx.update(|app| app.windows().is_empty()));
}
