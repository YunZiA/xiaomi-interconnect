//! 直接绘制设置弹窗，使用隔离快照检查分页、滚动和菜单遮罩。

use super::*;
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{point, size, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext};

mod identity_plan;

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

// 账号及身份组合会改变面板高度，点击前按控件实际位置滚动并确认控件没有被标题栏裁切。
fn reveal(id: &'static str, cx: &mut VisualTestContext) {
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    let row = cx.debug_bounds(id).unwrap();
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), header.bottom() + px(52.) - row.top())),
        ..Default::default()
    });
    cx.run_until_parked();
    let row = cx.debug_bounds(id).unwrap();
    assert!(row.top() >= header.bottom() && row.bottom() <= panel.bottom(), "{id}: {row:?}");
    assert!(row.left() >= header.left() && row.right() <= panel.right());
}

// GPUI 能返回滚动区外的布局坐标。先让历史设置进入可点击区域，避免禁用态测试因点击落空而通过。
fn scroll_to_clipboard_history(cx: &mut VisualTestContext) {
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
        ..Default::default()
    });
    cx.run_until_parked();
    for id in ["ctrl-persist-switch", "settings-retention"] {
        let bounds = cx.debug_bounds(id).unwrap();
        assert!(
            bounds.top() >= header.bottom() && bounds.bottom() <= panel.bottom(),
            "{id} 未进入设置页可见区域：{bounds:?}"
        );
    }
}

#[gpui::test]
fn device_mode_selector_centers_on_title_and_status(cx: &mut TestAppContext) {
    use crate::application_api::{DeviceMode, IdentityCredentials};

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-interconnect", cx);

    for (mode, credentials) in [
        (DeviceMode::MacBook, IdentityCredentials::Ready),
        (DeviceMode::XiaomiPc, IdentityCredentials::Invalid),
        (DeviceMode::XiaomiPc, IdentityCredentials::Missing),
        (DeviceMode::XiaomiPad, IdentityCredentials::Present),
        (DeviceMode::OtherPc, IdentityCredentials::Ready),
    ] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                snapshot.device_profile.mode = mode;
                snapshot.device_profile.macbook_credentials = credentials;
                if mode == DeviceMode::OtherPc {
                    snapshot.device_profile.other_pc_credentials = credentials;
                    snapshot.device_profile.identity_ready = true;
                }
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
fn other_pc_enrolment_is_separate_from_macbook_and_lan_receiver(cx: &mut TestAppContext) {
    use crate::application_api::{DeviceMode, LanReceiverState, IdentityCredentials, WifiDirectMode};

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.identity_ready = true;
            snapshot.device_profile.macbook_credentials = IdentityCredentials::Missing;
            snapshot.device_profile.other_pc_credentials = IdentityCredentials::Missing;
            snapshot.device_profile.lan_receiver = LanReceiverState::Missing;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();
    click("settings-enrol-macbook", cx);
    let selector = cx.debug_bounds("settings-device-mode").unwrap();
    // 最右侧是「其他电脑」，重复选择也不能确认签发。
    for _ in 0..2 {
        cx.simulate_click(point(selector.right() - px(22.), selector.center().y), Default::default());
        cx.run_until_parked();
        let button = cx.debug_bounds("settings-enrol-other-pc").unwrap();
        let panel = cx.debug_bounds("settings-panel").unwrap();
        assert!(button.bottom() <= panel.bottom() && button.right() <= panel.right());
        assert!(cx.debug_bounds("settings-enrol-macbook").is_none());
        assert!(cx.debug_bounds("settings-enrol-lan").is_none());
        view.read_with(cx, |view, cx| {
            assert!(view.confirm.as_deref().is_some_and(|key| key.starts_with("other-pc-enrol-")));
            assert_eq!(view.snapshot(cx).device_profile.mode, DeviceMode::XiaomiPc);
            assert!(!view.setting_in_progress && view.pending_settings.is_empty());
        });
    }
    click("ctrl-nav-account", cx);
    assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.mode = DeviceMode::OtherPc;
            snapshot.device_profile.other_pc_credentials = IdentityCredentials::Ready;
            snapshot.device_profile.wifi_direct_mode = WifiDirectMode::LanOnly;
            snapshot.device_profile.lan_receiver = LanReceiverState::Waiting;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-other-pc-lan-only").is_some());
    assert!(cx.debug_bounds("ctrl-clipboard-sync-switch").is_some());
    for id in [
        "settings-enrol-other-pc", "settings-enrol-lan", "ctrl-lan-receiver",
        "settings-wifi-mode-concurrent", "settings-wifi-mode-lan-only",
        "settings-wifi-mode-allow-switch", "ctrl-prefer-lan-concurrent",
        "ctrl-notification-relay-switch", "ctrl-mirror-relay-switch",
    ] {
        assert!(cx.debug_bounds(id).is_none(), "其他电脑不应显示 {id}");
    }
}

#[gpui::test]
fn first_lan_receiver_click_requires_explicit_certificate_confirmation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.identity_ready = true;
            snapshot.device_profile.lan_receiver = crate::application_api::LanReceiverState::Missing;
            snapshot.p2p.state = "ready".into();
            snapshot.device_profile.macbook_credentials = crate::application_api::IdentityCredentials::Missing;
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

    click("ctrl-nav-interconnect", cx);
    let panel = cx.debug_bounds("settings-panel").unwrap();
    for id in [
        "settings-wifi-mode-concurrent",
        "settings-wifi-mode-lan-only",
        "settings-wifi-mode-allow-switch",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "应显示网络模式选项 {id}");
    }
    reveal("ctrl-lan-receiver", cx);
    click("ctrl-lan-receiver", cx);
    let confirm = cx.debug_bounds("settings-enrol-lan").unwrap();
    assert!(confirm.bottom() <= panel.bottom() && confirm.right() <= panel.right());
    view.read_with(cx, |view, _| {
        assert!(view.confirm.as_deref().is_some_and(|key| key.starts_with("lan-receiver-")));
        assert!(!view.setting_in_progress && view.pending_settings.is_empty());
    });
    click("ctrl-nav-account", cx);
    assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
}

#[gpui::test]
async fn join_code_is_limited_to_the_ready_macbook_profile(cx: &mut TestAppContext) {
    use crate::application_api::DeviceMode;
    use gpui::{Image, ImageFormat};
    use std::sync::Arc;

    cx.background_executor.allow_parking();

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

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
    let folder_before = cx.debug_bounds("settings-change-folder").unwrap();
    assert!(button.top() >= cx.debug_bounds("settings-device-mode").unwrap().bottom());
    assert!(button.right() <= cx.debug_bounds("settings-panel").unwrap().right());
    assert!(cx.debug_bounds("settings-join-dialog").is_none());
    assert!(cx.debug_bounds("settings-join-image").is_none());

    // 点击「显示二维码」弹出居中弹窗，不推挤下方「互传接收目录」位置。
    click("settings-join-toggle", cx);
    assert!(cx.debug_bounds("settings-join-dialog").is_some());
    assert_eq!(cx.debug_bounds("settings-change-folder"), Some(folder_before));

    // 注入虚构 1x1 PNG 后弹窗内居中渲染二维码与刷新按钮，Esc 仅收起二维码弹窗。
    view.update(cx, |view, cx| {
        view.join_code
            .seed_image_for_test(Arc::new(Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec())));
        cx.notify();
    });
    cx.run_until_parked();
    let mask = cx.debug_bounds("settings-join-backdrop").unwrap();
    let dialog = cx.debug_bounds("settings-join-dialog").unwrap();
    assert!((dialog.center() - mask.center()).magnitude() <= 1.);
    assert!(cx.debug_bounds("settings-join-image").is_some());
    assert!(cx.debug_bounds("settings-join-security-hint").is_some());
    assert!(cx.debug_bounds("settings-join-refresh").is_some());

    let handled = cx.update(|window, app| {
        view.update(app, |view, cx| view.handle_escape(window, cx))
    });
    cx.run_until_parked();
    assert!(handled);
    assert!(cx.debug_bounds("settings-join-dialog").is_none());
    assert!(cx.debug_bounds("settings-join-image").is_none());
    assert!(cx.debug_bounds("settings-panel").is_some());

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
                "diag-logs",
            ),
            ("ctrl-nav-about", ControlTab::About, "settings-check-update"),
        ] {
            click(nav, cx);
            assert_eq!(view.read_with(cx, |view, _| view.tab()), tab);
            assert_eq!(
                cx.debug_bounds("settings-title").unwrap().left(),
                header.left()
            );
            assert_eq!(cx.debug_bounds("settings-close"), Some(close));
            if tab == ControlTab::General {
                let theme = cx.debug_bounds("settings-theme").unwrap();
                let startup = cx.debug_bounds("ctrl-autostart-switch").unwrap();
                assert_eq!(header.left(), startup.left());
                assert_eq!(theme.right(), startup.right());
                assert!(theme.top() >= header.bottom() && theme.bottom() < startup.top());
                scroll_to_clipboard_history(cx);
            }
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
    scroll_to_clipboard_history(cx);
    click("settings-retention", cx);
    assert!(!view.read_with(cx, |view, _| view.has_open_popover()));
    click("ctrl-nav-interconnect", cx);
    click("ctrl-clipboard-sync-switch", cx);
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).clipboard_sync_enabled));
}

#[gpui::test]
async fn notification_categories_follow_master_switch_and_keep_preferences(
    cx: &mut TestAppContext,
) {
    use crate::application_api::{NotificationCategory::*, NotificationPreferences};

    let switches = [
        ("ctrl-clipboard-notification-switch", Clipboard),
        ("ctrl-mishare-notification-switch", MiShare),
        ("ctrl-phone-notification-switch", PhoneNotification),
        ("ctrl-ringfind-notification-switch", RingFind),
    ];
    // 设置命令使用共享阻塞池，允许停放并等待写入完成后再校验界面与后端。
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-general", cx);

    let mut expected = NotificationPreferences::default();
    for (selector, category) in switches {
        click(selector, cx);
        expected.set(category, false);
        cx.condition(&view, |view, _| {
            !view.setting_in_progress && view.pending_settings.is_empty()
        })
        .await;
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, cx| view.snapshot(cx).notification_preferences),
            expected,
            "{selector}"
        );
        assert_eq!(backend.client.settings().snapshot().notification_preferences, expected);
    }

    // 连续点击不同开关，验证串行写入和总开关隐藏期间的混合偏好。
    click("ctrl-clipboard-notification-switch", cx);
    expected.set(Clipboard, true);
    for enabled in [false, true] {
        click("ctrl-notify-switch", cx);
        expected.enabled = enabled;
        cx.condition(&view, |view, _| {
            !view.setting_in_progress && view.pending_settings.is_empty()
        })
        .await;
        cx.run_until_parked();
        for (selector, _) in switches {
            assert_eq!(cx.debug_bounds(selector).is_some(), enabled, "{selector}");
        }
        assert_eq!(
            view.read_with(cx, |view, cx| view.snapshot(cx).notification_preferences),
            expected
        );
        assert_eq!(backend.client.settings().snapshot().notification_preferences, expected);
    }
}

#[gpui::test]
fn retention_menu_opens_above_its_button_and_blocks_navigation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-general", cx);
    scroll_to_clipboard_history(cx);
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
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.identity_ready = true;
            snapshot.cross_device_flow_enabled = true;
        });
        view.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.service_running = true;
            snapshot.transport_ready = true;
        });
        cx.notify();
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-diagnostics", cx);

    let all = cx.debug_bounds("settings-copy-all").unwrap();
    let close = cx.debug_bounds("settings-close").unwrap();
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let conclusion = cx.debug_bounds("diag-conclusion-card").unwrap();
    let wifi_entry = cx.debug_bounds("diag-wifi-selftest-entry").unwrap();
    let logs_entry = cx.debug_bounds("diag-logs").unwrap();
    let export_entry = cx.debug_bounds("diag-export").unwrap();
    let tech_toggle = cx.debug_bounds("diag-tech-details-toggle").unwrap();
    // 健康状态下不展示异常原因卡，首屏直达检测结论、三大可执行操作与技术详情折叠开关。
    assert!(cx.debug_bounds("diag-causes-card").is_none());
    assert!(conclusion.bottom() < wifi_entry.top());
    assert!(wifi_entry.bottom() <= logs_entry.top());
    assert!(logs_entry.bottom() <= export_entry.top());
    assert!(export_entry.bottom() < panel.bottom());
    assert!(tech_toggle.bottom() <= panel.bottom());
    // 默认折叠底层技术参数。
    assert!(cx.debug_bounds("settings-copy-ble").is_none());
    assert!(cx.debug_bounds("settings-copy-wifi").is_none());
    assert!(cx.debug_bounds("settings-copy-identity").is_none());

    // 展开技术详情后可查看蓝牙、Wi-Fi 与设备身份，滚动期间顶栏「复制全部」保持固定。
    click("diag-tech-details-toggle", cx);
    assert!(cx.debug_bounds("settings-copy-ble").is_some());
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("settings-copy-all"), Some(all));
    let wifi = cx.debug_bounds("settings-copy-wifi").unwrap();
    let identity = cx.debug_bounds("settings-copy-identity").unwrap();
    assert!(wifi.top() < panel.bottom() && wifi.right() <= close.right());
    assert!(identity.top() < panel.bottom() && identity.right() <= close.right());

    // 切换分页后自动收起技术详情并复位滚动位置。
    click("ctrl-nav-interconnect", cx);
    click("ctrl-nav-diagnostics", cx);
    assert!(cx.debug_bounds("settings-copy-ble").is_none());
    assert_eq!(cx.debug_bounds("diag-conclusion-card"), Some(conclusion));
}

#[gpui::test]
fn about_tab_renders_updater_controls_project_links_and_badge(cx: &mut TestAppContext) {
    use crate::application_api::UpdaterPhase;

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    click("ctrl-nav-about", cx);
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    let close = cx.debug_bounds("settings-close").unwrap();
    let brand_card = cx.debug_bounds("about-brand-card").unwrap();
    let brand_icon = cx.debug_bounds("about-brand-icon").unwrap();
    let brand_title = cx.debug_bounds("about-brand-title").unwrap();
    let brand_version = cx.debug_bounds("about-brand-version").unwrap();
    let status_pill = cx.debug_bounds("about-service-status").unwrap();
    let check_row = cx.debug_bounds("settings-check-update").unwrap();
    let channel = cx.debug_bounds("settings-update-channel").unwrap();
    assert!(brand_card.top() >= header.bottom());
    assert!(brand_card.bottom() < check_row.top());
    assert!(check_row.top() >= header.bottom());
    assert!(check_row.bottom() <= channel.top());
    assert!(channel.bottom() < panel.bottom());
    assert_eq!(brand_icon.left(), header.left());
    assert_eq!(brand_card.right(), close.right());
    assert_eq!(brand_title.left(), brand_version.left());
    assert!(brand_icon.right() < brand_title.left());
    assert!((px(0.)..=px(4.)).contains(&(brand_version.top() - brand_title.bottom())));
    assert!((brand_icon.center().y - brand_card.center().y).abs() <= px(1.));
    assert!((status_pill.center().y - brand_card.center().y).abs() <= px(1.));
    assert_eq!(status_pill.right(), brand_card.right() - px(16.));
    assert!(brand_title.right() + px(48.) < status_pill.left());
    assert!(cx.debug_bounds("about-update-badge").is_none());

    // 切换服务运行态与流转总开关，状态胶囊始终锚定在品牌卡右内边距并垂直居中。
    for (service_running, flow_enabled) in [(true, true), (true, false), (false, true)] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Device, cx, |snapshot| {
                snapshot.service_running = service_running;
            });
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                snapshot.cross_device_flow_enabled = flow_enabled;
            });
            cx.notify();
        });
        cx.run_until_parked();
        let pill = cx.debug_bounds("about-service-status").unwrap();
        assert_eq!(pill.right(), brand_card.right() - px(16.));
        assert!((pill.center().y - brand_card.center().y).abs() <= px(1.));
    }

    // 被动更新状态直接收口到「检查更新」整行，不出现额外的发布页或主行动按钮。
    for phase in [UpdaterPhase::UpToDate, UpdaterPhase::NoPublishedRelease] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Updater, cx, |snapshot| {
                snapshot.updater.phase = phase;
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("update-action").is_none());
        assert!(cx.debug_bounds("settings-check-update").is_some());
    }

    // 向下滚动到底部验证项目信息卡片（版本复制、仓库、协议、作者、贡献者）与通栏退出按钮。
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-1200.))),
        ..Default::default()
    });
    cx.run_until_parked();
    let action_rows = [
        "about-version-copy",
        "about-changelog-link",
        "about-repo-link",
        "about-license-link",
        "about-author-link",
        "about-contributors-link",
    ];
    let first_row = cx.debug_bounds(action_rows[0]).unwrap();
    for selector in action_rows {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("关于页缺少控件 {selector}"));
        assert_eq!(bounds.left(), header.left(), "{selector} 左缘未与标题对齐");
        assert_eq!(bounds.right(), first_row.right(), "{selector} 右缘未对齐");
        assert!(bounds.right() <= close.right(), "{selector} 越出右边界");
    }

    // 底部「停止并退出」采用与「退出登录」一致的通栏卡片宽度并支持二次确认。
    let quit_btn = cx.debug_bounds("settings-quit").unwrap();
    assert_eq!(quit_btn.left(), header.left() - px(16.0));
    assert_eq!(quit_btn.right(), close.right());

    // 点击当前版本整行复制完整版本与构建号。
    let expected_version = view.read_with(cx, |view, cx| {
        let snapshot = view.snapshot(cx);
        format!("v{} ({})", snapshot.app_version, snapshot.build_id)
    });
    cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("原内容".into())));
    click("about-version-copy", cx);
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some(expected_version.as_str()));

    // 点击一次「停止并退出」仅进入二次确认，切换分页后自动清空。
    click("settings-quit", cx);
    assert!(view.read_with(cx, |view, _| {
        view.confirm.as_deref() == Some("ctrl_shutdown_daemon")
    }));
    click("ctrl-nav-account", cx);
    assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
    click("ctrl-nav-about", cx);

    // 可用和就绪状态都只提供查看入口，日志和更新按钮由工作台弹窗承载。
    let target = crate::gpui_app::views::update_modal::sample_target();
    for phase in [
        UpdaterPhase::Available(target.clone()),
        UpdaterPhase::ReadyToInstall {
            target,
            staged_path: "example-update.zip".into(),
            install_command_hint: None,
        },
    ] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Updater, cx, |snapshot| snapshot.updater.phase = phase);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("about-update-badge").is_some());
        assert_eq!(cx.debug_bounds("settings-check-update"), Some(check_row));
        assert_eq!(cx.debug_bounds("settings-update-channel"), Some(channel));
        assert!(cx.debug_bounds("update-dialog").is_none());
    }
}

#[gpui::test]
async fn interconnect_network_modes_advanced_switches_and_diagnostics_shortcut(
    cx: &mut TestAppContext,
) {
    use crate::application_api::{DeviceMode, NetworkAdvancedSettings, WifiDirectMode};

    // 预置关闭同网优先和两项高级选项，验证切换三档网络模式不会改写高级网络设置。
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let advanced = NetworkAdvancedSettings {
        prefer_lan_when_concurrent: false,
        adaptive_rate_limit: false,
        prioritize_mirror: false,
    };
    backend
        .client
        .settings()
        .set_network_advanced_settings(DeviceMode::XiaomiPc, advanced)
        .await
        .unwrap();
    let initial = backend.client.settings().snapshot().device_profile;
    assert_eq!(initial.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
    assert_eq!(initial.network_advanced, advanced);
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile = initial;
            snapshot.cross_device_flow_enabled = true;
            snapshot.p2p.state = "ready".into();
            snapshot.p2p.wifi_direct_mode = initial.wifi_direct_mode;
        });
    });
    cx.run_until_parked();

    click("ctrl-nav-interconnect", cx);

    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    reveal("settings-wifi-mode-allow-switch", cx);
    let concurrent = cx.debug_bounds("settings-wifi-mode-concurrent").unwrap();
    let lan_only = cx.debug_bounds("settings-wifi-mode-lan-only").unwrap();
    let allow_switch = cx.debug_bounds("settings-wifi-mode-allow-switch").unwrap();
    assert!(concurrent.bottom() <= lan_only.top());
    assert!(lan_only.bottom() <= allow_switch.top());
    assert!(allow_switch.bottom() <= panel.bottom());

    for (selector, expected) in [
        ("settings-wifi-mode-lan-only", WifiDirectMode::LanOnly),
        ("settings-wifi-mode-allow-switch", WifiDirectMode::AllowSwitch),
        ("settings-wifi-mode-concurrent", WifiDirectMode::ConcurrentOnly),
    ] {
        reveal(selector, cx);
        click(selector, cx);
        cx.condition(&view, |view, _| {
            !view.setting_in_progress && view.pending_settings.is_empty()
        })
        .await;
        cx.run_until_parked();
        let saved = backend.client.settings().snapshot().device_profile;
        assert_eq!(saved.wifi_direct_mode, expected);
        assert_eq!(saved.network_advanced, advanced);
        assert_eq!(saved.preferences.prefer_lan, advanced.prefer_lan_when_concurrent);
        assert_eq!(saved.preferences.allow_cross_network, expected != WifiDirectMode::LanOnly);
        assert_eq!(saved.preferences.prevent_wifi_switch, expected != WifiDirectMode::AllowSwitch);
        view.read_with(cx, |view, cx| {
            let snapshot = view.snapshot(cx);
            assert_eq!(snapshot.device_profile, saved);
            assert_eq!(snapshot.p2p.wifi_direct_mode, expected);
        });
    }

    reveal("settings-open-wifi-diagnostics", cx);
    let prefer_lan = cx.debug_bounds("ctrl-prefer-lan-concurrent").unwrap();
    let adaptive = cx.debug_bounds("ctrl-adaptive-rate-limit").unwrap();
    let mirror = cx.debug_bounds("ctrl-prioritize-mirror").unwrap();
    let diag_entry = cx.debug_bounds("settings-open-wifi-diagnostics").unwrap();
    assert!(prefer_lan.top() >= header.bottom());
    assert!(prefer_lan.bottom() <= adaptive.top());
    assert!(adaptive.bottom() <= mirror.top());
    assert!(mirror.bottom() <= diag_entry.top());
    assert!(diag_entry.bottom() <= panel.bottom());

    click("ctrl-prefer-lan-concurrent", cx);
    click("ctrl-adaptive-rate-limit", cx);
    click("ctrl-prioritize-mirror", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    let saved = backend.client.settings().snapshot().device_profile;
    assert!(saved.network_advanced.prefer_lan_when_concurrent);
    assert!(saved.network_advanced.adaptive_rate_limit);
    assert!(saved.network_advanced.prioritize_mirror);
    assert_eq!(saved.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
    assert!(saved.preferences.prefer_lan);
    assert_eq!(view.read_with(cx, |view, cx| view.snapshot(cx).device_profile), saved);

    // 点击「无线网卡兼容性诊断」入口应原地弹出自检弹窗并保持在「设备互联」分页。
    click("settings-open-wifi-diagnostics", cx);
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        ControlTab::Interconnect
    );
    assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_some());
    cx.condition(&view, |view, _| !view.is_wifi_self_test_running_for_test())
        .await;
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.snapshot(cx).p2p.self_test.steps.len(), 7);
    });
    assert!(cx.debug_bounds("diag-wifi-selftest-steps").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage1").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage2").is_some());

    // 点击遮罩空白处仅关闭自检弹窗，设置弹窗保持在原分页。
    let mask = cx.debug_bounds("diag-wifi-selftest-backdrop").unwrap();
    let dialog = cx.debug_bounds("diag-wifi-selftest-dialog").unwrap();
    let outside = point(mask.left() + px(8.), (mask.top() + dialog.top()) / 2.);
    cx.simulate_click(outside, Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_none());
    assert!(cx.debug_bounds("settings-panel").is_some());
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        ControlTab::Interconnect
    );
}

#[gpui::test]
fn diagnostics_wifi_card_renders_two_stage_self_test_controls(cx: &mut TestAppContext) {
    use crate::application_api::{
        SelfTestStepStatus, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
    };

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    click("ctrl-nav-diagnostics", cx);

    // 诊断页首屏即直接展示无线网卡兼容性自检入口与状态摘要，无需滚动且不内联展开步骤。
    assert!(cx.debug_bounds("diag-wifi-selftest-entry").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-grade").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_none());

    // 注入已有阶段 1 报告（含超长详情与多条步骤），打开弹窗时不再重复触发阶段 1 且支持内部滚动。
    let steps = (1..=10)
        .map(|index| WifiSelfTestStep {
            index,
            title: format!("检查步骤 {index}"),
            status: if index == 3 {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            detail: format!(
                "STA+GO=unsupported, STA+GC=unsupported, 同信道=unsupported, 跨信道=unsupported, 完整信息序号={index}"
            ),
        })
        .collect();
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.p2p.vendor = "Intel".into();
            snapshot.p2p.bus_type = "PCIe".into();
            snapshot.p2p.sta_go_state = "verified".into();
            snapshot.p2p.self_test = WifiSelfTestReport {
                phase: WifiSelfTestPhase::Stage1Ready,
                stage: 1,
                steps,
                verification_grade: "Stage1Ready".into(),
                primary_interruptions: 0,
                summary: "阶段 1 基础静态与环境检测完成（零断网风险）".into(),
            };
        });
        cx.notify();
    });
    cx.run_until_parked();

    click("diag-wifi-selftest-entry", cx);
    assert!(!view.read_with(cx, |view, _| view.is_wifi_self_test_running_for_test()));

    let mask = cx.debug_bounds("diag-wifi-selftest-backdrop").unwrap();
    let dialog = cx.debug_bounds("diag-wifi-selftest-dialog").unwrap();
    let title = cx.debug_bounds("diag-wifi-selftest-title").unwrap();
    let close = cx.debug_bounds("diag-wifi-selftest-close").unwrap();
    let steps_box = cx.debug_bounds("diag-wifi-selftest-steps").unwrap();
    let stage1 = cx.debug_bounds("diag-wifi-selftest-stage1").unwrap();
    let stage2 = cx.debug_bounds("diag-wifi-selftest-stage2").unwrap();
    assert!((dialog.center() - mask.center()).magnitude() <= 1.);
    assert!(dialog.top() >= mask.top() && dialog.bottom() <= minimum.height);
    assert!(close.left() > title.right());
    assert!(stage1.right() < stage2.left());
    assert!(stage2.top() > steps_box.bottom() && stage2.bottom() < dialog.bottom());
    assert!(cx.debug_bounds("diag-wifi-selftest-cancel").is_none());
    assert!(cx.debug_bounds("diag-wifi-selftest-step-last").unwrap().top() > steps_box.bottom());

    cx.simulate_event(ScrollEvent {
        position: steps_box.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-5000.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("diag-wifi-selftest-step-last").unwrap().bottom() <= steps_box.bottom()
    );
    assert_eq!(cx.debug_bounds("diag-wifi-selftest-close"), Some(close));
    assert_eq!(cx.debug_bounds("diag-wifi-selftest-stage2"), Some(stage2));

    // 模拟阶段 2 运行中：底部切换为「取消实测」；Esc 收起弹窗后后台状态保持且可重开查看。
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.p2p.self_test.phase = WifiSelfTestPhase::RunningStage2;
            snapshot.p2p.self_test.stage = 2;
            snapshot.p2p.self_test.verification_grade = "LocalGoVerified".into();
            snapshot.p2p.self_test.summary = "正在验证虚拟接口并发建组".into();
        });
        cx.notify();
    });
    cx.run_until_parked();

    assert!(cx.debug_bounds("diag-wifi-selftest-cancel").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage2").is_none());
    assert!(cx.debug_bounds("diag-wifi-selftest-modal-grade").is_some());

    let handled = cx.update(|window, app| {
        view.update(app, |view, cx| view.handle_escape(window, cx))
    });
    cx.run_until_parked();
    assert!(handled);
    assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_none());
    assert!(cx.debug_bounds("settings-panel").is_some());
    assert_eq!(
        view.read_with(cx, |view, cx| view.snapshot(cx).p2p.self_test.phase),
        WifiSelfTestPhase::RunningStage2
    );

    click("diag-wifi-selftest-entry", cx);
    assert!(cx.debug_bounds("diag-wifi-selftest-dialog").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-cancel").is_some());
}

#[gpui::test]
async fn language_switch_updates_settings_placeholder_and_bounds_live(cx: &mut TestAppContext) {
    use crate::i18n::{current_locale, set_language_preference, LanguagePreference, Locale};

    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    click("ctrl-nav-general", cx);
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let close = cx.debug_bounds("settings-close").unwrap();
    let lang = cx.debug_bounds("settings-language").unwrap();
    assert!(lang.right() <= close.right() && lang.bottom() < panel.bottom());

    // 点击右侧选项切换为 English。
    let en_point = point(lang.left() + lang.size.width * 0.85, lang.center().y);
    cx.simulate_click(en_point, Default::default());
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert_eq!(current_locale(), Locale::EnUs);
    assert_eq!(
        view.read_with(cx, |view, cx| view.snapshot(cx).language),
        LanguagePreference::EnUs
    );
    assert_eq!(
        view.read_with(cx, |view, cx| view.device_name_input.read(cx).placeholder_text()),
        "Enter device name"
    );
    let lang_en = cx.debug_bounds("settings-language").unwrap();
    assert!(lang_en.right() <= close.right());

    // 切回简体中文，避免影响后续状态。
    let zh_point = lang_en.center();
    cx.simulate_click(zh_point, Default::default());
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert_eq!(current_locale(), Locale::ZhCn);
    assert_eq!(
        view.read_with(cx, |view, cx| view.snapshot(cx).language),
        LanguagePreference::ZhCn
    );
    set_language_preference(LanguagePreference::System);
}

#[gpui::test]
async fn disable_clipboard_history_requires_switch_click_and_confirmation(
    cx: &mut TestAppContext,
) {
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    click("ctrl-nav-general", cx);
    scroll_to_clipboard_history(cx);
    let row = cx.debug_bounds("ctrl-persist-row").unwrap();
    let track = cx.debug_bounds("ctrl-persist-switch").unwrap();
    // 仅右侧开关滑轨可点击，左侧标题与风险副标题区域不响应点击。
    assert!(track.left() > row.left() + px(100.0));
    cx.simulate_click(point(row.left() + px(24.0), row.center().y), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_none());
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));

    // 点击右侧开关滑轨时弹出独立确认弹窗，不立即关闭历史记录。
    click("ctrl-persist-switch", cx);
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_some());
    assert!(cx.debug_bounds("ctrl-disable-history-cancel").is_some());
    assert!(cx.debug_bounds("ctrl-disable-history-confirm").is_some());
    assert!(view.read_with(cx, |view, _| view.has_submodal_open()));
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));

    // Esc 优先关闭确认弹窗而不关闭设置，且保留开启状态。
    let handled = cx.update(|window, app| {
        view.update(app, |view, cx| view.handle_escape(window, cx))
    });
    cx.run_until_parked();
    assert!(handled);
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_none());
    assert!(cx.debug_bounds("settings-panel").is_some());
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));

    // 点击「取消」同样保留开启状态。
    click("ctrl-persist-switch", cx);
    click("ctrl-disable-history-cancel", cx);
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_none());
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));

    // 点击「关闭并删除」后才真正关闭并落盘。
    click("ctrl-persist-switch", cx);
    click("ctrl-disable-history-confirm", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_none());
    assert!(!view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));

    // 从关闭切回开启无需弹窗确认，直接生效。
    click("ctrl-persist-switch", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_none());
    assert!(view.read_with(cx, |view, cx| view.snapshot(cx).history_persistence_enabled));
}

#[gpui::test]
fn diagnostics_shows_causes_and_contextual_actions_when_degraded(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.cross_device_flow_enabled = false;
            snapshot.device_profile.identity_ready = false;
        });
        view.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.ble.radio_on = Some(false);
        });
        cx.notify();
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    click("ctrl-nav-diagnostics", cx);
    assert!(cx.debug_bounds("diag-conclusion-card").is_some());
    assert!(cx.debug_bounds("diag-causes-card").is_some());
    assert!(cx.debug_bounds("diag-goto-interconnect").is_some());

    // 点击上下文修复入口直接切换到「设备互联」分页。
    click("diag-goto-interconnect", cx);
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        ControlTab::Interconnect
    );
}

#[gpui::test]
fn control_center_focus_trap_keeps_tab_inside_modal_and_confirm_submodal(
    cx: &mut TestAppContext,
) {
    struct ModalFocusHost {
        outside_input: Entity<TextInput>,
        modal: Entity<ControlCenterModal>,
    }

    impl Render for ModalFocusHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .size_full()
                .child(self.outside_input.clone())
                .child(self.modal.clone())
        }
    }

    cx.update(crate::gpui_app::components::focus::bind_keys);
    let backend = TestBackend::new();
    let (host, cx) = cx.add_window_view(|_, cx| {
        let outside_input =
            cx.new(|cx| TextInput::new(cx, "outside", false).with_tab_index(0));
        let modal = cx.new(|cx| settings(backend.client.clone(), cx));
        ModalFocusHost {
            outside_input,
            modal,
        }
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    let (outside_focus, modal, modal_focus, cancel_focus, confirm_focus, trap_focus) =
        host.read_with(cx, |host, cx| {
            let outside_focus = host.outside_input.read(cx).focus_handle(cx);
            let modal = host.modal.clone();
            let (modal_focus, cancel_focus, confirm_focus, trap_focus) =
                modal.read_with(cx, |m, _| {
                    (
                        m.focus_handle.clone(),
                        m.disable_history_cancel_focus.clone(),
                        m.disable_history_confirm_focus.clone(),
                        m.disable_history_focus.clone(),
                    )
                });
            (
                outside_focus,
                modal,
                modal_focus,
                cancel_focus,
                confirm_focus,
                trap_focus,
            )
        });

    // 焦点位于设置弹窗内时，连续按 Tab / Shift+Tab 不会逃逸到底层宿主输入框。
    cx.update(|window, app| window.focus(&modal_focus, app));
    cx.run_until_parked();
    for key in ["tab", "tab", "shift-tab", "shift-tab"] {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!outside_focus.is_focused(window), "{key} 逃逸到弹窗外");
            assert!(
                modal_focus.contains_focused(window, app),
                "{key} 未留在设置弹窗焦点陷阱内"
            );
        });
    }

    // 打开高危确认子弹窗后，Tab / Shift+Tab 仅在「取消」与「关闭并删除」间循环，不逃逸到设置底层。
    click("ctrl-nav-general", cx);
    scroll_to_clipboard_history(cx);
    click("ctrl-persist-switch", cx);
    assert!(cx.debug_bounds("ctrl-disable-history-dialog").is_some());
    cx.update(|window, app| {
        assert!(cancel_focus.is_focused(window));
        assert!(trap_focus.contains_focused(window, app));
    });

    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(confirm_focus.is_focused(window));
        assert!(!outside_focus.is_focused(window));
        assert!(trap_focus.contains_focused(window, app));
    });

    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(cancel_focus.is_focused(window));
        assert!(trap_focus.contains_focused(window, app));
    });

    cx.simulate_keystrokes("shift-tab");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(confirm_focus.is_focused(window));
        assert!(trap_focus.contains_focused(window, app));
    });

    // 避免未使用绑定告警。
    assert!(modal.read_with(cx, |m, _| m.has_submodal_open()));
}

#[gpui::test]
fn windows_shell_menu_section_renders_below_clipboard_history_and_aligns(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut modal = settings(backend.client.clone(), cx);
        modal.show_windows_shell_menu_for_test = true;
        modal
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    click("ctrl-nav-general", cx);
    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    let close = cx.debug_bounds("settings-close").unwrap();
    let theme = cx.debug_bounds("settings-theme").unwrap();
    let startup = cx.debug_bounds("ctrl-autostart-switch").unwrap();
    assert_eq!(header.left(), startup.left());
    assert_eq!(theme.right(), startup.right());
    assert!(theme.top() >= header.bottom() && theme.bottom() < startup.top());
    // 顶部四个通知分类开关不被底部新区块推挤出可视区。
    for selector in [
        "ctrl-clipboard-notification-switch",
        "ctrl-mishare-notification-switch",
        "ctrl-phone-notification-switch",
        "ctrl-ringfind-notification-switch",
    ] {
        let bounds = cx.debug_bounds(selector).unwrap();
        assert!(
            bounds.top() >= header.bottom() && bounds.bottom() <= panel.bottom(),
            "{selector} 应保持在首屏可视区域内: {bounds:?}"
        );
    }

    scroll_to_clipboard_history(cx);
    let retention = cx.debug_bounds("settings-retention").unwrap();
    let ctx_switch = cx.debug_bounds("ctrl-win-context-menu-switch").unwrap();
    let sendto_switch = cx.debug_bounds("ctrl-win-sendto-switch").unwrap();

    assert!(ctx_switch.top() > retention.bottom());
    assert!(sendto_switch.top() >= ctx_switch.bottom());
    assert!(sendto_switch.bottom() <= panel.bottom());
    assert_eq!(ctx_switch.left(), header.left());
    assert_eq!(sendto_switch.left(), header.left());
    assert!(ctx_switch.right() <= close.right());
    assert!(sendto_switch.right() <= close.right());
    assert_eq!(ctx_switch.right(), sendto_switch.right());
    assert!(!view.read_with(cx, |v, cx| v.snapshot(cx).windows_context_menu_enabled));
    assert!(!view.read_with(cx, |v, cx| v.snapshot(cx).windows_sendto_enabled));
}
