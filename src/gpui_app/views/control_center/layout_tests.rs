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
            ("ctrl-nav-about", ControlTab::About, "settings-check-update"),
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
    let close = cx.debug_bounds("settings-close").unwrap();
    let logs_entry = cx.debug_bounds("diag-logs").unwrap();
    let export_entry = cx.debug_bounds("diag-export").unwrap();
    let ble = cx.debug_bounds("settings-copy-ble").unwrap();
    let panel = cx.debug_bounds("settings-panel").unwrap();
    assert!(logs_entry.bottom() <= export_entry.top());
    assert!(export_entry.bottom() < panel.bottom());
    assert!(ble.bottom() < panel.bottom());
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
    click("ctrl-nav-interconnect", cx);
    click("ctrl-nav-diagnostics", cx);
    assert_eq!(cx.debug_bounds("settings-copy-ble"), Some(ble));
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
    use crate::application_api::{NetworkAdvancedSettings, WifiDirectMode};

    // 设置命令使用共享阻塞池，允许停放并等待写入完成后再校验界面与后端。
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.run_until_parked();
    click("ctrl-nav-interconnect", cx);

    let panel = cx.debug_bounds("settings-panel").unwrap();
    let header = cx.debug_bounds("settings-title").unwrap();
    // 先滚动到「网络与直连」三档单选区可见范围，避免滚到底部导致上方单选行被顶栏裁切。
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-340.))),
        ..Default::default()
    });
    cx.run_until_parked();

    let concurrent = cx.debug_bounds("settings-wifi-mode-concurrent").unwrap();
    let lan_only = cx.debug_bounds("settings-wifi-mode-lan-only").unwrap();
    let allow_switch = cx.debug_bounds("settings-wifi-mode-allow-switch").unwrap();
    assert!(concurrent.top() >= header.bottom());
    assert!(concurrent.bottom() <= lan_only.top());
    assert!(lan_only.bottom() <= allow_switch.top());
    assert!(allow_switch.bottom() <= panel.bottom());

    click("settings-wifi-mode-lan-only", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, cx| view.snapshot(cx).device_profile.wifi_direct_mode),
        WifiDirectMode::LanOnly
    );

    click("settings-wifi-mode-allow-switch", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, cx| view.snapshot(cx).device_profile.wifi_direct_mode),
        WifiDirectMode::AllowSwitch
    );

    click("settings-wifi-mode-concurrent", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    }).await;
    cx.run_until_parked();

    // 再继续向下滚动到「高级网络设置」卡片与诊断跳转入口可见。
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-600.))),
        ..Default::default()
    });
    cx.run_until_parked();

    // 验证正交高级开关渲染并支持独立切换。
    let initial_adv = NetworkAdvancedSettings {
        prefer_lan_when_concurrent: true,
        adaptive_rate_limit: true,
        prioritize_mirror: true,
    };
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.network_advanced = initial_adv;
        });
        cx.notify();
    });
    cx.run_until_parked();

    let adaptive = cx.debug_bounds("ctrl-adaptive-rate-limit").unwrap();
    let mirror = cx.debug_bounds("ctrl-prioritize-mirror").unwrap();
    let diag_entry = cx.debug_bounds("settings-open-wifi-diagnostics").unwrap();
    assert!(adaptive.top() >= header.bottom());
    assert!(mirror.bottom() <= diag_entry.top());
    assert!(diag_entry.bottom() <= panel.bottom());

    click("ctrl-prefer-lan-concurrent", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    }).await;
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        let profile = view.snapshot(cx).device_profile;
        assert!(!profile.network_advanced.prefer_lan_when_concurrent);
        assert_eq!(profile.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
        assert!(profile.preferences.prevent_wifi_switch);
    });

    click("ctrl-adaptive-rate-limit", cx);
    click("ctrl-prioritize-mirror", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert!(
        !view.read_with(cx, |view, cx| {
            view.snapshot(cx).device_profile.network_advanced.adaptive_rate_limit
        })
    );
    assert!(
        !view.read_with(cx, |view, cx| {
            view.snapshot(cx).device_profile.network_advanced.prioritize_mirror
        })
    );

    // 点击「无线网卡兼容性诊断」入口应切换到诊断页。
    click("settings-open-wifi-diagnostics", cx);
    assert_eq!(
        view.read_with(cx, |view, _| view.tab()),
        ControlTab::Diagnostics
    );
}

#[gpui::test]
fn diagnostics_wifi_card_renders_two_stage_self_test_controls(cx: &mut TestAppContext) {
    use crate::application_api::{SelfTestStepStatus, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep};

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.run_until_parked();
    click("ctrl-nav-diagnostics", cx);

    let panel = cx.debug_bounds("settings-panel").unwrap();
    cx.simulate_event(ScrollEvent {
        position: panel.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
        ..Default::default()
    });
    cx.run_until_parked();

    assert!(cx.debug_bounds("diag-wifi-selftest-panel").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage1").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage2").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-cancel").is_none());

    // 模拟阶段 2 运行中，按钮应切换为「取消实测」并展示步骤列表。
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.p2p.vendor = "Intel".into();
            snapshot.p2p.bus_type = "PCIe".into();
            snapshot.p2p.sta_go_state = "verified".into();
            snapshot.p2p.self_test = WifiSelfTestReport {
                phase: WifiSelfTestPhase::RunningStage2,
                stage: 2,
                steps: vec![WifiSelfTestStep {
                    index: 1,
                    title: "主网基线快照".into(),
                    status: SelfTestStepStatus::Passed,
                    detail: "主网已连接".into(),
                }],
                verification_grade: "LocalGoVerified".into(),
                primary_interruptions: 0,
                summary: "正在验证虚拟接口并发建组".into(),
            };
        });
        cx.notify();
    });
    cx.run_until_parked();

    assert!(cx.debug_bounds("diag-wifi-selftest-cancel").is_some());
    assert!(cx.debug_bounds("diag-wifi-selftest-stage2").is_none());
    assert!(cx.debug_bounds("diag-wifi-selftest-grade").is_some());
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
