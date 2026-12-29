//! 在隔离设置面板验证主副身份的互斥、证书确认与业务可选范围。

use super::*;
use crate::application_api::{
    Business, DeviceMode, IdentityCredentials, IdentityPlan, LanReceiverState, WifiDirectMode,
};

#[gpui::test]
fn secondary_certificate_needs_its_own_confirmation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            let profile = &mut snapshot.device_profile;
            profile.identity_ready = true;
            profile.macbook_credentials = IdentityCredentials::Ready;
            profile.other_pc_credentials = IdentityCredentials::Missing;
            profile.lan_receiver = LanReceiverState::Missing;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();
    reveal("settings-secondary-mode", cx);
    for _ in 0..2 {
        let selector = cx.debug_bounds("settings-secondary-mode").unwrap();
        cx.simulate_click(point(selector.right() - px(24.), selector.center().y), Default::default());
        cx.run_until_parked();
        let confirm = cx.debug_bounds("settings-enrol-other-pc").unwrap();
        assert!(confirm.top() >= selector.bottom());
        assert!(confirm.bottom() <= cx.debug_bounds("settings-panel").unwrap().bottom());
        assert!(cx.debug_bounds("settings-enrol-lan").is_none());
        view.read_with(cx, |view, cx| {
            assert!(view.confirm.as_deref().is_some_and(|s| s.starts_with("other-pc-enrol-secondary-")));
            let profile = view.snapshot(cx).device_profile;
            assert!(!profile.custom_identities);
            assert_eq!(profile.identity_plan.secondary, None);
            assert_eq!(profile.lan_receiver, LanReceiverState::Missing);
            assert!(!view.setting_in_progress && view.pending_settings.is_empty());
        });
    }
    click("ctrl-nav-account", cx);
    assert!(view.read_with(cx, |view, _| view.confirm.as_deref().is_none()));
}

#[gpui::test]
async fn restore_default_does_not_require_the_missing_secondary_certificate(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();
    let backend = TestBackend::with_cloud_account("example-restore-user");
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    // 模拟上次保存了双身份、本次打开设置时副证书已丢失。隔离后台没有签发材料，
    // 因此提交显式单身份会预检失败，只有请求恢复默认才能成功。
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            let profile = &mut snapshot.device_profile;
            profile.custom_identities = true;
            profile.identity_plan = IdentityPlan::pair(profile.mode, DeviceMode::OtherPc);
            profile.identity_plan.assign(Business::Receive, DeviceMode::OtherPc);
            profile.other_pc_credentials = IdentityCredentials::Missing;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("ctrl-lan-receiver").is_none());
    reveal("settings-secondary-mode", cx);
    let selector = cx.debug_bounds("settings-secondary-mode").unwrap();
    cx.simulate_click(point(selector.left() + px(16.), selector.center().y), Default::default());
    cx.run_until_parked();
    cx.condition(&view, |view, _| !view.setting_in_progress && view.pending_settings.is_empty()).await;
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert!(view.confirm.as_deref().is_none());
        assert_eq!(
            view.feedback.read(cx).message().as_deref(),
            Some(crate::i18n::tr("已恢复默认身份方案", "Default identity settings restored")),
        );
        // 隔离快照没有订阅后台，按生产路径取回命令后的配置再绘制。
        let saved = backend.client.settings().snapshot().device_profile;
        view.update_snapshot(Domain::Settings, cx, |snapshot| snapshot.device_profile = saved);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-owner-2").is_none());
    assert!(cx.debug_bounds("settings-enrol-other-pc").is_none());
    assert!(cx.debug_bounds("ctrl-lan-receiver").is_some());
}

#[gpui::test]
fn secondary_settings_distinguish_default_single_pair_and_tablet(cx: &mut TestAppContext) {
    use DeviceMode::{MacBook, OtherPc, XiaomiPad, XiaomiPc};

    let backend = TestBackend::new();
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click("ctrl-nav-interconnect", cx);
    for (primary, custom, secondary) in [
        (XiaomiPc, false, None),
        (XiaomiPc, true, None),
        (MacBook, false, None),
        (OtherPc, false, None),
        (XiaomiPc, true, Some(OtherPc)),
        (XiaomiPc, true, Some(MacBook)),
        (MacBook, true, Some(OtherPc)),
        (MacBook, true, Some(XiaomiPc)),
        (OtherPc, true, Some(XiaomiPc)),
        (OtherPc, true, Some(MacBook)),
        (XiaomiPad, false, None),
    ] {
        view.update(cx, |view, cx| {
            view.update_snapshot(Domain::Settings, cx, |snapshot| {
                snapshot.p2p.state = "ready".into();
                let profile = &mut snapshot.device_profile;
                profile.mode = primary;
                profile.custom_identities = custom;
                profile.lan_receiver = LanReceiverState::Listening;
                profile.pc_credentials = IdentityCredentials::Ready;
                profile.other_pc_credentials = IdentityCredentials::Ready;
                profile.macbook_credentials = IdentityCredentials::Ready;
                profile.identity_ready = true;
                profile.secondary_ready = secondary.is_some();
                profile.identity_plan = secondary.map(|mode| IdentityPlan::pair(primary, mode))
                    .unwrap_or_default();
                if let Some(mode) = secondary {
                    profile.identity_plan.assign(Business::Send, mode);
                }
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("settings-secondary-mode").is_some(), primary != XiaomiPad);
        assert_eq!(cx.debug_bounds("ctrl-lan-receiver").is_some(), primary == XiaomiPc && !custom);
        for id in [
            "settings-wifi-mode-concurrent",
            "settings-wifi-mode-lan-only",
            "settings-wifi-mode-allow-switch",
            "ctrl-prefer-lan-concurrent",
        ] {
            assert_eq!(
                cx.debug_bounds(id).is_some(),
                primary != OtherPc,
                "主身份 {primary:?}，副身份 {secondary:?}，控件 {id}",
            );
        }
        let supports_relay = primary != OtherPc || secondary.is_some();
        assert_eq!(cx.debug_bounds("ctrl-mirror-relay-switch").is_some(), supports_relay);
        assert_eq!(cx.debug_bounds("ctrl-notification-relay-switch").is_some(), supports_relay);
        if primary != OtherPc {
            reveal("settings-wifi-mode-concurrent", cx);
        }
        let Some(secondary) = secondary else {
            assert!(cx.debug_bounds("settings-owner-0").is_none());
            continue;
        };
        reveal("settings-secondary-mode", cx);
        let selector = cx.debug_bounds("settings-secondary-mode").unwrap();
        for id in ["settings-owner-0", "settings-owner-1", "settings-owner-2", "settings-owner-3"] {
            let row = cx.debug_bounds(id).unwrap();
            assert!(row.top() > selector.bottom() && row.right() <= selector.right());
        }
        let restricted = primary == OtherPc || secondary == OtherPc;
        assert_eq!(cx.debug_bounds("settings-owner-4").is_none(), restricted);
        assert_eq!(cx.debug_bounds("settings-fixed-owner-4").is_some(), restricted);
        reveal(if restricted { "settings-fixed-owner-7" } else { "settings-owner-7" }, cx);
        // 已选项重复点击不可重写或重置当前分配。
        reveal("settings-owner-1", cx);
        let send = cx.debug_bounds("settings-owner-1").unwrap();
        cx.simulate_click(point(send.right() - px(16.), send.center().y), Default::default());
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let profile = view.snapshot(cx).device_profile;
            assert_eq!(profile.identity_plan.owner(primary, Business::Send), Some(secondary));
            assert!(!view.setting_in_progress && view.pending_settings.is_empty());
        });
    }
}

#[gpui::test]
async fn primary_network_modes_apply_to_primary_even_for_secondary_sender(
    cx: &mut TestAppContext,
) {
    cx.background_executor.allow_parking();
    let backend = TestBackend::new();
    let initial = backend.client.settings().snapshot().device_profile;
    let mut plan = IdentityPlan::pair(DeviceMode::XiaomiPc, DeviceMode::MacBook);
    plan.assign(Business::Send, DeviceMode::MacBook);
    let (view, cx) = cx.add_window_view(|_, cx| settings(backend.client.clone(), cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    view.update(cx, |view, cx| {
        view.update_snapshot(Domain::Settings, cx, |snapshot| {
            let profile = &mut snapshot.device_profile;
            *profile = initial;
            profile.identity_ready = true;
            profile.custom_identities = true;
            profile.identity_plan = plan;
            profile.secondary_ready = true;
            profile.macbook_credentials = IdentityCredentials::Ready;
            snapshot.cross_device_flow_enabled = true;
            snapshot.p2p.state = "ready".into();
            snapshot.p2p.wifi_direct_mode = initial.wifi_direct_mode;
        });
        view.select_tab(ControlTab::Interconnect, cx);
    });
    cx.run_until_parked();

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
        assert_eq!(saved.mode, DeviceMode::XiaomiPc);
        assert_eq!(saved.wifi_direct_mode, expected);
        view.read_with(cx, |view, cx| {
            let profile = view.snapshot(cx).device_profile;
            assert_eq!(profile.wifi_direct_mode, expected);
            assert_eq!(profile.identity_plan, plan);
            assert!(profile.custom_identities && profile.secondary_ready);
        });
    }

    reveal("ctrl-prefer-lan-concurrent", cx);
    click("ctrl-prefer-lan-concurrent", cx);
    cx.condition(&view, |view, _| {
        !view.setting_in_progress && view.pending_settings.is_empty()
    })
    .await;
    cx.run_until_parked();
    let saved = backend.client.settings().snapshot().device_profile;
    assert_eq!(saved.mode, DeviceMode::XiaomiPc);
    assert_eq!(
        saved.network_advanced.prefer_lan_when_concurrent,
        !initial.network_advanced.prefer_lan_when_concurrent
    );
    assert_eq!(saved.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
    view.read_with(cx, |view, cx| {
        let profile = view.snapshot(cx).device_profile;
        assert_eq!(profile.identity_plan, plan);
        assert!(profile.custom_identities && profile.secondary_ready);
    });
}
