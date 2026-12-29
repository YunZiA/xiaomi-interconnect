//! 在隔离工作台绘制互传页，验证单批直连的可见范围和撤销时机。

use super::*;
use crate::application_api::{DeviceMode, WifiDirectMode};

fn click(cx: &mut VisualTestContext, name: &'static str) {
    let position = cx.debug_bounds(name).unwrap().center();
    cx.simulate_click(position, Default::default());
    cx.run_until_parked();
}

fn select_direct(cx: &mut VisualTestContext) {
    click(cx, "mishare-direct");
    let warning = cx.debug_bounds("mishare-direct-warning").unwrap();
    let cancel = cx.debug_bounds("mishare-pending-send-cancel").unwrap();
    let banner = cx.debug_bounds("mishare-pending-send-banner").unwrap();
    let first = cx.debug_bounds("device-card-0").unwrap();
    assert!(warning.left() > banner.left() && warning.right() < cancel.left());
    assert!(warning.bottom() <= banner.bottom() && banner.bottom() < first.top());
    assert!(first.bottom() <= cx.debug_bounds("mishare-sheet-top").unwrap().top());
    assert!(cx.debug_bounds("device-name-0").unwrap().right() < cx.debug_bounds("mishare-send-0").unwrap().left());
}

#[gpui::test]
fn only_the_selected_batch_uses_direct_and_external_commands_stay_automatic(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 3, cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for viewport in [minimum, initial, size(px(1200.0), px(750.0))] {
        cx.simulate_resize(viewport);
        cx.run_until_parked();
        select_direct(cx);
        click(cx, "mishare-send-1");
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.multiple && options.files && !options.directories);
            assert_eq!(options.prompt.as_deref(), Some("直连发送"));
            None
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());
        click(cx, "mishare-send-0");
        cx.simulate_path_prompt_response(|options| {
            assert!(options.prompt.is_none());
            None
        });
        cx.run_until_parked();
    }
    select_direct(cx);
    root.update(cx, |root, cx| root.on_page_event(PageEvent::SendFiles(Some("example-1".into())), cx));
    cx.run_until_parked();
    cx.simulate_path_prompt_response(|options| {
        assert!(options.prompt.is_none());
        None
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
}

#[gpui::test]
fn direct_consent_is_cleared_by_cancel_navigation_account_identity_and_network_policy(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    select_direct(cx);
    click(cx, "mishare-pending-send-cancel");
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    select_direct(cx);
    cx.update(|window, app| workspace_escape(&root, window, app));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    select_direct(cx);
    for tab in [SidebarNavItem::FindDevice, SidebarNavItem::MiShare] {
        root.update(cx, |root, cx| root.select_sidebar_item(tab, cx));
        cx.run_until_parked();
    }
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    select_direct(cx);
    root.update(cx, |root, cx| root.update_snapshot(Domain::Settings, cx, |snapshot| {
        snapshot.device_profile.mode = DeviceMode::XiaomiPad;
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    select_direct(cx);
    root.update(cx, |root, cx| root.update_snapshot(Domain::Account, cx, |snapshot| {
        snapshot.account_user_id = "example-new-account".into();
    }));
    cx.run_until_parked();
    // 切换账号会重置工作台路由，回到互传页后再检查授权，避免把页面消失当作撤销。
    root.update(cx, |root, cx| root.select_sidebar_item(SidebarNavItem::MiShare, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct").is_some());
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    select_direct(cx);
    root.update(cx, |root, cx| root.update_snapshot(Domain::Settings, cx, |snapshot| {
        snapshot.device_profile.wifi_direct_mode = WifiDirectMode::LanOnly;
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    click(cx, "mishare-direct");
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    assert!(!cx.did_prompt_for_paths());
    root.read_with(cx, |root, cx| {
        let notice = root.feedback.read(cx).message().unwrap();
        assert!(notice.contains("仅使用局域网") && notice.contains("智能连接"));
    });
}

#[gpui::test]
fn secondary_sender_revokes_direct_without_a_primary_change(cx: &mut TestAppContext) {
    use crate::application_api::{Business, IdentityPlan};

    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    select_direct(cx);
    for (sender, ready) in [
        (DeviceMode::MacBook, true),
        (DeviceMode::MacBook, false),
        (DeviceMode::XiaomiPc, false),
    ] {
        root.update(cx, |root, cx| root.update_snapshot(Domain::Settings, cx, |snapshot| {
            let profile = &mut snapshot.device_profile;
            profile.custom_identities = true;
            profile.secondary_ready = ready;
            profile.identity_plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::MacBook);
            profile.identity_plan.assign(Business::Send, sender);
        }));
        cx.run_until_parked();
        let primary = sender == DeviceMode::XiaomiPc;
        assert_eq!(cx.debug_bounds("mishare-direct").is_some(), primary);
        assert!(cx.debug_bounds("mishare-direct-warning").is_none());
        assert_eq!(cx.debug_bounds("mishare-send-0").is_some(), primary || ready);
    }
}

#[gpui::test]
fn other_pc_hides_direct_and_revokes_previous_batch_permission(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    select_direct(cx);
    root.update(cx, |root, cx| root.update_snapshot(Domain::Settings, cx, |snapshot| {
        snapshot.device_profile.mode = DeviceMode::OtherPc;
        snapshot.device_profile.wifi_direct_mode = WifiDirectMode::LanOnly;
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-open-dl-dir").is_some());
    assert!(cx.debug_bounds("mishare-direct").is_none());
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    root.update(cx, |root, cx| root.update_snapshot(Domain::Settings, cx, |snapshot| {
        snapshot.device_profile.mode = DeviceMode::XiaomiPc;
        snapshot.device_profile.wifi_direct_mode = WifiDirectMode::ConcurrentOnly;
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct").is_some());
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
}

#[gpui::test]
fn direct_drop_consumes_the_selection_and_external_files_require_a_new_choice(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 3, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    select_direct(cx);
    let position = cx.debug_bounds("device-card-1").unwrap().center();
    cx.simulate_event(FileDropEvent::Entered { position, paths: Default::default() });
    cx.run_until_parked();
    let position = cx.debug_bounds("device-card-1").unwrap().center();
    cx.simulate_event(FileDropEvent::Pending { position });
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).selected_device_for_test(), Some("example-1"));
    });
    select_direct(cx);
    let file = std::env::temp_dir().join(format!("fixture-direct-{}.bin", uuid::Uuid::new_v4()));
    std::fs::write(&file, b"fixture").unwrap();
    root.update(cx, |root, cx| root.open_mishare_send(vec![file.clone()], cx));
    advance_frame(cx, 240);
    assert!(cx.debug_bounds("mishare-direct-warning").is_none());
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_some());
    select_direct(cx);
    click(cx, "mishare-send-1");
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());
    assert!(!cx.did_prompt_for_paths());
    std::fs::remove_file(file).unwrap();
}
