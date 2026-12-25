//! 直接绘制设置弹窗，使用隔离快照检查分页、滚动和菜单遮罩。

use super::*;
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{point, size, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext};

fn settings(client: AppClient, cx: &mut Context<ControlCenterModal>) -> ControlCenterModal {
    let snapshot = AppSnapshot {
        logged_in: true,
        account_nickname: "示例用户".repeat(30),
        device_name: "示例电脑".into(),
        device_id: "example-device".repeat(16),
        mishare_save_dir: "示例文件夹/".repeat(20),
        history_persistence_enabled: true,
        ..Default::default()
    };
    ControlCenterModal::new(ViewServices::with_snapshot(client, snapshot, cx), cx)
}

fn click(id: &'static str, cx: &mut VisualTestContext) {
    let button = cx
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("找不到控件 {id}"));
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
}

#[gpui::test]
fn device_mode_selector_centers_on_title_and_status(cx: &mut TestAppContext) {
    use crate::application_api::{DeviceMode, MacBookCredentials};

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-interconnect", cx);

    for (mode, credentials) in [
        (DeviceMode::MacBook, MacBookCredentials::Ready),
        (DeviceMode::XiaomiPc, MacBookCredentials::Invalid),
        (DeviceMode::XiaomiPc, MacBookCredentials::Missing),
        (DeviceMode::XiaomiPad, MacBookCredentials::Present),
    ] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                snapshot.device_profile.mode = mode;
                snapshot.device_profile.macbook_credentials = credentials;
            });
            cx.notify();
        });
        cx.run_until_parked();
        let title = cx.debug_bounds("settings-device-mode-title").unwrap();
        let summary = cx.debug_bounds("settings-device-mode-summary").unwrap();
        let selector = cx.debug_bounds("settings-device-mode").unwrap();
        assert_eq!(title.left(), summary.left());
        assert!((px(0.)..=px(2.)).contains(&(summary.top() - title.bottom())));
        assert!(
            summary.right() < selector.left(),
            "{mode:?} {summary:?} {selector:?}"
        );
        let center = (title.top() + summary.bottom()) / 2.;
        assert!((selector.center().y - center).abs() <= px(1.), "{mode:?}");
    }
}

#[gpui::test]
fn first_click_only_requests_separate_enrolment_confirmation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.macbook_credentials = crate::application_api::MacBookCredentials::Missing;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();
    click("settings-enrol-macbook", cx);
    view.read_with(cx, |view, _| {
        assert!(view.confirm.as_deref().is_some_and(|key| key.starts_with("macbook-enrol-")));
        assert!(!view.setting_in_progress && view.pending_settings.is_empty());
    });
    click("ctrl-nav-account", cx);
    assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
}

#[gpui::test]
fn join_code_is_limited_to_the_ready_macbook_profile(cx: &mut TestAppContext) {
    use crate::application_api::DeviceMode;
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.run_until_parked();
    click("ctrl-nav-interconnect", cx);
    assert!(cx.debug_bounds("settings-join-toggle").is_none());
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.mode = DeviceMode::MacBook;
            snapshot.device_profile.identity_ready = true;
            snapshot.cross_device_flow_enabled = true;
        });
        cx.notify();
    });
    cx.run_until_parked();
    let button = cx.debug_bounds("settings-join-toggle").unwrap();
    assert!(button.top() >= cx.debug_bounds("settings-device-mode").unwrap().bottom());
    assert!(button.right() <= cx.debug_bounds("settings-panel").unwrap().right());
    assert!(cx.debug_bounds("settings-join-image").is_none());
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Account, cx, |snapshot| snapshot.logged_in = false);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-join-toggle").is_none());
}

#[gpui::test]
fn settings_keep_actions_visible_and_clear_confirmation_when_switching(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for viewport in [minimum, initial, size(px(1200.), px(760.))] {
        cx.simulate_resize(viewport);
        cx.run_until_parked();
        let panel = cx.debug_bounds("settings-panel").unwrap();
        let header = cx.debug_bounds("settings-title").unwrap();
        let close = cx.debug_bounds("settings-close").unwrap();
        assert!(panel.top() >= px(HEADER_HEIGHT_PX) && panel.bottom() <= viewport.height);
        assert_eq!(panel.center().x, viewport.width / 2.);
        assert_eq!(header.center().y, close.center().y);
        for (nav, tab, action) in [
            (
                "ctrl-nav-account",
                ControlTab::Account,
                "settings-account-action",
            ),
            (
                "ctrl-nav-general",
                ControlTab::General,
                "settings-retention",
            ),
            (
                "ctrl-nav-interconnect",
                ControlTab::Interconnect,
                "settings-change-folder",
            ),
            (
                "ctrl-nav-diagnostics",
                ControlTab::Diagnostics,
                "settings-copy-ble",
            ),
            ("ctrl-nav-about", ControlTab::About, "settings-quit"),
        ] {
            click(nav, cx);
            assert_eq!(view.read_with(cx, |view, _| view.tab()), tab);
            assert_eq!(
                cx.debug_bounds("settings-title").unwrap().left(),
                header.left()
            );
            assert_eq!(cx.debug_bounds("settings-close"), Some(close));
            let bounds = cx.debug_bounds(action).unwrap();
            assert!(
                bounds.top() >= header.bottom() && bounds.bottom() < panel.bottom(),
                "{tab:?} {bounds:?} {panel:?}"
            );
            assert!(bounds.right() <= close.right(), "{tab:?}");
            if tab == ControlTab::Interconnect {
                let modes = cx.debug_bounds("settings-device-mode").unwrap();
                assert!(modes.left() >= header.left() && modes.right() <= close.right());
                assert!(modes.bottom() <= bounds.top());
            }
            assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
            if tab == ControlTab::Account {
                let profile = cx.debug_bounds("settings-profile").unwrap();
                let nickname = cx.debug_bounds("settings-profile-name").unwrap();
                let label = cx.debug_bounds("settings-device-name-label").unwrap();
                let edit = cx.debug_bounds("settings-name-edit").unwrap();
                let copy = cx.debug_bounds("settings-copy-id").unwrap();
                assert!((nickname.center().x - profile.center().x).abs() <= px(1.));
                assert!(nickname.left() >= header.left() && nickname.bottom() < label.top());
                assert_eq!(header.left(), label.left());
                assert!(profile.left() < label.left());
                assert_eq!(profile.right(), close.right());
                assert_eq!(bounds.left(), profile.left());
                assert_eq!(bounds.right(), profile.right());
                assert_eq!(edit.right(), copy.right());
                assert_eq!(edit.left(), copy.left());
                assert!(copy.right() <= profile.right());
                click(action, cx);
                assert!(
                    view.read_with(cx, |view, _| view.confirm.as_deref() == Some("ctrl_logout"))
                );
            } else {
                assert!(bounds.left() >= header.left(), "{tab:?}");
            }
            if tab == ControlTab::General {
                let theme = cx.debug_bounds("settings-theme").unwrap();
                let startup = cx.debug_bounds("ctrl-autostart-switch").unwrap();
                assert_eq!(header.left(), startup.left());
                assert_eq!(theme.right(), startup.right());
                assert!(theme.top() >= header.bottom() && theme.bottom() < startup.top());
            }
        }
    }
}

#[gpui::test]
fn device_name_can_be_edited_by_click_or_tab_and_cancelled(cx: &mut TestAppContext) {
    cx.update(crate::gpui_app::components::focus::bind_keys);
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let input = view.read_with(cx, |view, _| view.device_name_input.clone());
    let original = input.read_with(cx, |input, _| input.text());
    let copy = cx.debug_bounds("settings-copy-id").unwrap();
    for target in [
        "settings-device-name-label",
        "settings-name-value",
        "settings-name-edit",
    ] {
        assert!(cx.debug_bounds("settings-name").is_none());
        click(target, cx);
        let field = cx.debug_bounds("settings-name").unwrap();
        cx.simulate_input("新");
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |input, _| input.text()),
            format!("{original}新")
        );
        assert_eq!(cx.debug_bounds("settings-name"), Some(field));
        assert_eq!(cx.debug_bounds("settings-copy-id"), Some(copy));
        click("settings-name-cancel", cx);
        assert_eq!(input.read_with(cx, |input, _| input.text()), original);
    }
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-name").is_some());
    cx.simulate_input("新");
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            assert!(view.handle_escape(window, cx));
            assert!(!view.handle_escape(window, cx));
        })
    });
    cx.run_until_parked();
    assert_eq!(input.read_with(cx, |input, _| input.text()), original);
    assert!(cx.debug_bounds("settings-name-edit").is_some());
}

#[gpui::test]
fn device_id_row_copies_the_full_value_only_when_available(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let id = view.read_with(cx, |view, cx| view.snapshot(cx).device_id.clone());
    let label = "settings-device-id-label";
    for target in [label, "settings-id-value", "settings-copy-id"] {
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("原内容".into())));
        click(target, cx);
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some(id.as_str()));
    }
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Device, cx, |snapshot| snapshot.device_id.clear());
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-copy-id").is_none());
    click(label, cx);
    let unchanged = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(unchanged, Some(id));
}

#[gpui::test]
async fn device_name_submit_returns_to_the_saved_value(cx: &mut TestAppContext) {
    cx.update(crate::gpui_app::text_input::bind_text_input_keys);
    // 设置命令使用共享阻塞池，等待它完成后再检查界面和后端。
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    for (suffix, expected) in [("甲", "示例电脑甲"), ("乙", "示例电脑甲乙")] {
        click("settings-name-edit", cx);
        cx.simulate_input(suffix);
        if suffix == "甲" {
            cx.simulate_keystrokes("enter");
        } else {
            click("settings-name-save", cx);
        }
        cx.condition(&view, |view, _| !view.device_name_saving)
            .await;
        cx.run_until_parked();
        assert_eq!(backend.initial().device_name, expected);
        assert_eq!(
            view.read_with(cx, |view, cx| view.snapshot(cx).device_name.clone()),
            expected
        );
        assert!(cx.debug_bounds("settings-name-edit").is_some());
        assert!(cx.debug_bounds("settings-name").is_none());
    }
}

#[gpui::test]
fn device_name_draft_survives_tab_changes_and_keeps_the_save_action(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-name-save").is_none());
    let draft = "示例名称".repeat(20);
    let input = view.read_with(cx, |view, _| view.device_name_input.clone());
    input.update(cx, |input, cx| input.set_text(draft.clone(), cx));
    cx.run_until_parked();
    click("ctrl-nav-general", cx);
    click("ctrl-nav-account", cx);
    assert_eq!(input.read_with(cx, |input, _| input.text()), draft);
    let name = cx.debug_bounds("settings-name").unwrap();
    let save = cx.debug_bounds("settings-name-save").unwrap();
    assert!(name.right() < save.left());
    assert_eq!(
        save.right(),
        cx.debug_bounds("settings-copy-id").unwrap().right()
    );
}

#[gpui::test]
fn disabled_preferences_ignore_clicks_and_keep_their_values(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.history_persistence_enabled = false;
            snapshot.cross_device_flow_enabled = false;
            snapshot.clipboard_sync_enabled = true;
        });
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-general", cx);
    click("settings-retention", cx);
    assert!(!view.read_with(cx, |view, _| view.has_open_popover()));
    click("ctrl-nav-interconnect", cx);
    click("ctrl-clipboard-sync-switch", cx);
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).clipboard_sync_enabled));
}

#[gpui::test]
fn retention_menu_opens_above_its_button_and_blocks_navigation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-general", cx);
    click("settings-retention", cx);
    let trigger = cx.debug_bounds("settings-retention").unwrap();
    let menu = cx.debug_bounds("settings-retention-menu").unwrap();
    assert!(menu.top() > cx.debug_bounds("settings-title").unwrap().bottom());
    assert!(
        menu.bottom() < trigger.top() && menu.size.height > px(100.),
        "{menu:?} {trigger:?}"
    );
    click("ctrl-nav-about", cx);
    assert!(cx.debug_bounds("settings-retention-menu").is_none());
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        ControlTab::General
    );
    click("ctrl-nav-about", cx);
    assert_eq!(view.read_with(cx, |view, _| view.tab()), ControlTab::About);
}

#[gpui::test]
fn diagnostics_scroll_keeps_copy_all_and_resets_on_tab_change(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-diagnostics", cx);
    let all = cx.debug_bounds("settings-copy-all").unwrap();
    let ble = cx.debug_bounds("settings-copy-ble").unwrap();
    let panel = cx.debug_bounds("settings-panel").unwrap();
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("settings-copy-all"), Some(all));
    assert!(cx.debug_bounds("settings-copy-wifi").unwrap().top() < panel.bottom());
    click("ctrl-nav-interconnect", cx);
    click("ctrl-nav-diagnostics", cx);
    assert_eq!(cx.debug_bounds("settings-copy-ble"), Some(ble));
}
