//! 通过真实工作台和隔离的更新快照验证遮罩、键盘退栈与不同下载阶段的提示策略。

use super::*;
use crate::application_api::{AvailableUpdate, UpdateAvailabilityKind, UpdaterPhase};
use crate::gpui_app::views::update_modal::sample_target;
use gpui::{point, ScrollDelta, ScrollEvent, VisualTestContext};

fn click(cx: &mut VisualTestContext, key: &'static str) {
    let bounds = cx
        .debug_bounds(key)
        .unwrap_or_else(|| panic!("缺少控件 {key}"));
    cx.simulate_click(bounds.center(), Default::default());
    cx.run_until_parked();
}

fn phase(root: &Entity<InterconnectWorkspace>, cx: &mut VisualTestContext, phase: UpdaterPhase) {
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Updater, cx, |snapshot| {
            snapshot.updater.phase = phase
        });
    });
    cx.run_until_parked();
}

fn ready(target: AvailableUpdate) -> UpdaterPhase {
    UpdaterPhase::ReadyToInstall {
        target,
        staged_path: "example-update.zip".into(),
        install_command_hint: None,
    }
}

#[gpui::test]
fn update_dialog_is_centered_blocks_shortcuts_and_scrolls_only_notes(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.update(|window, _| window.activate_window());
    let mut target = sample_target();
    target.release_notes[0].groups[0].items = vec!["示例更新内容".repeat(12); 16];
    target.release_notes[0].omitted_count = 3;
    phase(&root, cx, UpdaterPhase::Available(target.clone()));
    let mask = cx.debug_bounds("update-backdrop").unwrap();
    let panel = cx.debug_bounds("update-dialog").unwrap();
    let close = cx.debug_bounds("update-close").unwrap();
    let heading = cx.debug_bounds("update-heading").unwrap();
    let notes = cx.debug_bounds("update-notes").unwrap();
    let action = cx.debug_bounds("update-action").unwrap();
    assert!(mask.size.width >= minimum.width - px(2.));
    assert!((panel.center() - mask.center()).magnitude() <= 1.);
    assert!(panel.top() > mask.top() && panel.bottom() < mask.bottom());
    assert_eq!(close.top() - panel.top(), panel.right() - close.right());
    assert!(close.left() > heading.right() && close.top() < heading.top());
    assert!(action.top() > notes.bottom() && action.bottom() < panel.bottom());
    assert!(cx.debug_bounds("update-notes-more").unwrap().top() > notes.bottom());
    cx.simulate_event(ScrollEvent {
        position: notes.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-5000.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("update-notes-more").unwrap().bottom() <= notes.bottom());
    assert_eq!(cx.debug_bounds("update-action"), Some(action));
    assert_eq!(cx.debug_bounds("update-close"), Some(close));
    cx.dispatch_action(shortcuts::SwitchNav2);
    cx.dispatch_action(shortcuts::SwitchSettings);
    cx.dispatch_action(shortcuts::SwitchDiagnostics);
    assert!(cx.debug_bounds("settings-panel").is_none());
    assert!(cx.debug_bounds("device-hub").is_some());
    click(cx, "sb-clipboard");
    assert!(cx.debug_bounds("update-dialog").is_none());
    assert!(cx.debug_bounds("device-hub").is_some());
    phase(&root, cx, UpdaterPhase::Available(target.clone()));
    assert!(cx.debug_bounds("update-dialog").is_none());
    target.build_id = "example-newer-build".into();
    phase(&root, cx, UpdaterPhase::Available(target));
    assert!(cx.debug_bounds("update-dialog").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("update-dialog").is_none());
}

#[gpui::test]
fn update_dialog_follows_progress_and_reopens_above_about(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.update(|window, _| window.activate_window());
    let target = sample_target();
    phase(&root, cx, UpdaterPhase::Available(target.clone()));
    phase(
        &root,
        cx,
        UpdaterPhase::Downloading {
            target: target.clone(),
            downloaded_bytes: 500,
            total_bytes: 1000,
        },
    );
    assert!(cx.debug_bounds("update-progress").is_some());
    assert!(
        cx.debug_bounds("update-action").unwrap().right()
            < cx.debug_bounds("update-later").unwrap().left()
    );
    assert!(cx.debug_bounds("update-ignore").is_none());
    click(cx, "update-later");
    assert!(root.read_with(cx, |root, cx| matches!(
        root.snapshot(cx).updater.phase,
        UpdaterPhase::Downloading { .. }
    )));
    phase(&root, cx, ready(target));
    assert!(cx.debug_bounds("update-dialog").is_none());
    assert!(cx.debug_bounds("sidebar-update-badge").is_some());
    root.update(cx, |root, cx| {
        root.open_control_modal(ControlTab::About, cx)
    });
    cx.run_until_parked();
    click(cx, "settings-check-update");
    assert!(cx.debug_bounds("update-ready").is_some());
    assert!(cx.debug_bounds("update-notes").is_some());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| snapshot.mirror_active = true);
    });
    cx.run_until_parked();
    click(cx, "update-action");
    assert!(cx.debug_bounds("update-confirm").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("update-confirm").is_none());
    assert!(cx.debug_bounds("update-dialog").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("update-dialog").is_none());
    assert!(cx.debug_bounds("settings-panel").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("settings-panel").is_none());
}

#[gpui::test]
fn update_dialog_defers_to_settings_and_respects_ignored_and_development_builds(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    let target = sample_target();
    root.update(cx, |root, cx| {
        root.open_control_modal(ControlTab::General, cx)
    });
    phase(&root, cx, ready(target.clone()));
    assert!(cx.debug_bounds("update-dialog").is_none());
    click(cx, "settings-close");
    assert!(cx.debug_bounds("update-ready").is_some());
    click(cx, "update-close");
    let mut other = sample_target();
    other.build_id = "example-ignored-build".into();
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Updater, cx, |snapshot| {
            snapshot.updater.ignored_build_id = Some(other.build_id.clone());
        });
    });
    phase(&root, cx, UpdaterPhase::Available(other.clone()));
    assert!(cx.debug_bounds("update-dialog").is_none());
    phase(&root, cx, ready(other.clone()));
    assert!(cx.debug_bounds("update-dialog").is_none());
    assert!(cx.debug_bounds("sidebar-update-badge").is_none());
    other.build_id = "example-rollback".into();
    other.availability = UpdateAvailabilityKind::ChannelRollback;
    phase(&root, cx, UpdaterPhase::Available(other.clone()));
    assert!(cx.debug_bounds("update-dialog").is_none());
    other.availability = UpdateAvailabilityKind::Upgrade;
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Updater, cx, |snapshot| {
            snapshot.updater.installed_is_dev_source = true;
            snapshot.updater.phase = UpdaterPhase::Available(other);
        });
        root.open_control_modal(ControlTab::About, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("update-dialog").is_none());
    click(cx, "settings-check-update");
    assert!(cx.debug_bounds("update-dialog").is_some());
    phase(
        &root,
        cx,
        UpdaterPhase::Error {
            message: "模拟下载失败".into(),
            fallback_url: "https://example.invalid/releases".into(),
        },
    );
    assert!(cx.debug_bounds("update-dialog").is_none());
    assert!(cx.debug_bounds("workspace-feedback-toast").is_some());
    assert!(cx.debug_bounds("settings-check-update").is_some());
}

#[gpui::test]
fn update_dialog_restores_search_focus_and_only_prompts_after_silent_download(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    cx.update(crate::gpui_app::components::focus::bind_keys);
    let (root, cx) = cx.add_window_view(|_, cx| workspace(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.update(|window, app| {
        window.focus(&root.read(app).focus_handle.clone(), app);
        window.activate_window();
    });
    root.update(cx, |root, cx| {
        root.select_sidebar_item(SidebarNavItem::Clipboard, cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(shortcuts::FocusSearch);
    cx.run_until_parked();
    let search = cx.update(|window, app| window.focused(app).unwrap());
    cx.update(|window, app| assert!(!root.read(app).focus_handle.is_focused(window)));
    let target = sample_target();
    phase(
        &root,
        cx,
        UpdaterPhase::Downloading {
            target: target.clone(),
            downloaded_bytes: 1024,
            total_bytes: 0,
        },
    );
    assert!(cx.debug_bounds("update-dialog").is_none());
    phase(&root, cx, ready(target));
    assert!(cx.debug_bounds("update-ready").is_some());
    cx.simulate_keystrokes("tab");
    cx.update(|window, app| {
        assert!(root.read(app).update_modal.read(app).trap_focus().is_focused(window));
        assert!(!search.is_focused(window));
    });
    click(cx, "update-later");
    cx.update(|window, _| assert!(search.is_focused(window)));
}
