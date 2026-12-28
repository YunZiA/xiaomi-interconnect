//! 使用隔离的临时档案、内存凭据库和回环传输，禁止真实签发、广播和平台入组。

use super::*;
use crate::continuity::{
    identity::{account::ServiceToken, cert_enrol::local_test_identity::TestAuthority},
    sdk::identity_provider::IdentityProvider,
};
use crate::host::{config::AppConfig, storage::Database};
use interconnect_core::sdk::EngineConfig;

const ACCOUNT: &str = "fixture-account";

mod wlan;
mod services;

struct Fixture {
    root: PathBuf,
    authority: TestAuthority,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("fixture-profile-{}", uuid::Uuid::new_v4()));
        let mut config = AppConfig::load_readonly(&root);
        config.mishare_save_dir = Some(root.join("downloads").to_string_lossy().into_owned());
        config.save().unwrap();
        Self { root, authority: TestAuthority::new() }
    }

    fn prepare(&self, mode: DeviceMode, account: &str, kind: u32) -> LinuxDeviceProfile {
        let paths = BootstrapPaths::for_data_dir(&identity_root(&self.root, mode, account));
        let (profile, identity) = self.authority.identity_with_device_type(account, kind);
        profile.save(&paths.profile).unwrap();
        identity.save(&paths.identity).unwrap();
        profile
    }

    fn open(&self) -> Arc<Runtime> {
        self.open_with_engine(EngineConfig::new(self.root.clone()))
    }

    fn open_with_engine(&self, mut engine: EngineConfig) -> Arc<Runtime> {
        let config = AppConfig::load_readonly(&self.root);
        let db = Arc::new(Database::open(&config.db_path()).unwrap());
        engine.network.discovery_enabled = false;
        engine.network.bind_port = 0;
        let runtime = Runtime::from_parts_with_engine(config, db, None, engine, None).unwrap();
        runtime.install_credential(token(ACCOUNT), false).unwrap();
        if runtime.device_mode() == DeviceMode::XiaomiPc {
            let profile = runtime.existing_profile(DeviceMode::XiaomiPc, ACCOUNT).unwrap();
            runtime.bind_profile(&profile).unwrap();
            // 隔离环境跳过在线身份引导，按已绑定账号同步引导成功时的发现凭据。
            *runtime.account.same_account_hash.lock().unwrap() = Some(runtime.sdk_host.snapshot().account.unwrap().account_hash);
            runtime.transport.client.mark_identity_ready();
        }
        runtime
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn token(uid: &str) -> ServiceToken {
    ServiceToken {
        sid: crate::runtime::sync_state::XIAOMI_ACCOUNT_SID.into(),
        user_id: uid.into(),
        service_token: "fixture-token".into(),
        c_user_id: "fixture-encrypted-user".into(),
        ssecurity: "fixture-session".into(),
        pass_token: None,
        user_name: None,
    }
}

#[test]
fn single_batch_direct_grant_is_specific_to_the_current_outbound_identity() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let host = &runtime.sdk_host;
    let pc = DeviceMode::XiaomiPc.mishare().target;
    let mac = DeviceMode::MacBook.mishare().target;
    let revision = host.snapshot().identity_revision;
    assert!(host.allow_explicit_direct_send(pc, revision));
    assert!(!host.allow_p2p_upgrade(pc, true));
    for service in [mac, "pcmanager:miLyraShareTransfer", "fixture:miShareBasic",
        crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME] {
        assert!(!host.allow_explicit_direct_send(service, revision));
    }
    let policy = runtime.p2p_policy.for_explicit_direct_send(pc, revision).unwrap();
    let parent = interconnect_core::driver_api::StopToken::default();
    let queued = policy.register_active_p2p_session(&parent);
    runtime.set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly).unwrap();
    assert!(!policy.service_upgrade_allowed(pc, true));
    runtime.set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::ConcurrentOnly).unwrap();
    assert!(queued.is_stopped() && !parent.is_stopped());
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.set_wifi_direct_mode(DeviceMode::MacBook, WifiDirectMode::ConcurrentOnly).unwrap();
    assert!(!policy.service_upgrade_allowed(pc, false));
    assert!(!host.allow_explicit_direct_send(mac, revision));
    assert!(host.allow_explicit_direct_send(mac, host.snapshot().identity_revision));
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(!policy.service_upgrade_allowed(pc, false));
    assert!(host.allow_explicit_direct_send(pc, host.snapshot().identity_revision));
    assert_eq!(runtime.p2p_driver.join_stats(), (0, 0));
    runtime.shutdown_daemon_runtime();
}

#[test]
fn typed_profile_controls_and_readonly_snapshot_reject_stale_preferences_without_exposing_credentials() {
    use serde_json::json;
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let call = |method: &str, params| {
        runtime.dispatch_daemon_request(
            &json!({
                "version": crate::service_api::VERSION,
                "method": method,
                "params": params
            })
            .to_string(),
        )
    };

    // JSON v1 写命令与设备档案配置路由均已裁剪，统一返回 unsupported_method。
    for (method, params) in [
        ("config.device_mode.set", json!({"mode": "macbook"})),
        ("config.spoof_as_pad.set", json!({"enabled": false})),
        (
            "config.transfer_preferences.set",
            json!({"mode": "macbook", "preferences": {"prefer_lan": false}}),
        ),
        ("config.device_profile.get", json!({})),
    ] {
        let response = call(method, params);
        assert!(!response.ok, "{method}");
        assert_eq!(response.error.unwrap().code, "unsupported_method", "{method}");
    }

    // 强类型 Runtime 入口校验身份切换、过期偏好拒绝与只读快照脱敏。
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    let state = runtime.device_profile_state();
    assert_eq!(state.mode, DeviceMode::MacBook);
    assert_eq!(state.macbook_credentials, MacBookCredentials::Ready);
    assert!(state.preferences.prevent_wifi_switch);

    let snapshot = call("ui.full_snapshot", json!({})).result.unwrap();
    assert_eq!(snapshot["device_profile"]["mode"], "macbook");
    assert_eq!(snapshot["device_profile"]["macbook_credentials"], "ready");
    assert_eq!(
        snapshot["device_profile"]["preferences"]["prevent_wifi_switch"],
        true
    );
    assert!(!snapshot.to_string().contains(ACCOUNT));
    assert!(!snapshot["device_profile"].to_string().contains(mac.did()));

    runtime.set_spoof_as_pad(false).unwrap();
    assert!(runtime
        .set_transfer_preferences(DeviceMode::XiaomiPc, state.preferences)
        .is_err());
    assert_eq!(runtime.device_profile_state(), state);

    runtime
        .set_transfer_preferences(
            DeviceMode::MacBook,
            TransferPreferences {
                prefer_lan: true,
                prevent_wifi_switch: false,
                allow_cross_network: true,
            },
        )
        .unwrap();
    assert!(runtime.transfer_preferences().permits_p2p());
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    runtime.shutdown_daemon_runtime();
}

#[test]
fn invalid_credentials_never_change_running_identity_or_write_a_certificate() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let before = runtime.sdk_host.snapshot();
    let stop = runtime.engine.stop_token().unwrap();
    let mac = identity_root(&fixture.root, DeviceMode::MacBook, ACCOUNT);
    assert_eq!(runtime.device_profile_state().macbook_credentials, MacBookCredentials::Missing);
    assert!(runtime.set_device_mode(DeviceMode::MacBook).is_err());
    assert!(!mac.exists());
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 4);
    let paths = BootstrapPaths::for_data_dir(&mac);
    let wrong = std::fs::read(&paths.identity).unwrap();
    assert!(runtime.set_device_mode(DeviceMode::MacBook).is_err());
    assert_eq!(std::fs::read(&paths.identity).unwrap(), wrong);
    let (profile, other) = fixture.authority.identity_with_device_type("fixture-other", 14);
    profile.save(&paths.profile).unwrap();
    other.save(&paths.identity).unwrap();
    assert!(runtime.set_device_mode(DeviceMode::MacBook).is_err());
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    profile.save(&paths.profile).unwrap();
    assert!(runtime.set_device_mode(DeviceMode::MacBook).is_err());
    assert_eq!(runtime.sdk_host.snapshot().identity_revision, before.identity_revision);
    assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
    assert!(!stop.is_stopped());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn separate_enrolment_is_exclusive_and_never_overwrites_existing_material() {
    use super::enrolment::{IndependentIdentity::MacBook, Preparation};
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let pc = BootstrapPaths::for_data_dir(&fixture.root);
    let pc_bytes = std::fs::read(&pc.identity).unwrap();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let stop = runtime.engine.stop_token().unwrap();
    let generation = runtime.account_session_generation();
    assert!(Preparation::begin(&runtime, "other", generation, MacBook).is_err());
    assert!(Preparation::begin(&runtime, ACCOUNT, generation + 1, MacBook).is_err());
    let attempt = Preparation::begin(&runtime, ACCOUNT, generation, MacBook).unwrap();
    assert!(Preparation::begin(&runtime, ACCOUNT, generation, MacBook).is_err());
    let active = BootstrapPaths::for_data_dir(&identity_root(&fixture.root, DeviceMode::MacBook, ACCOUNT));
    let pending = BootstrapPaths::for_data_dir(&attempt.pending);
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, 14);
    profile.save(&pending.profile).unwrap();
    identity.save(&pending.identity).unwrap();
    let expected = std::fs::read(&pending.identity).unwrap();
    assert!(attempt.publish(&runtime, ACCOUNT, Some(token("fixture-other"))).is_err());
    assert_eq!(runtime.current_credential().unwrap().user_id, ACCOUNT);
    assert!(!active.identity.exists() && !active.profile.exists());
    runtime.account.bootstrap_epoch.invalidate();
    assert!(attempt.publish(&runtime, ACCOUNT, None).is_err());
    assert!(!active.identity.exists() && !active.profile.exists());
    drop(attempt);
    // 模拟签发后被中断，显式重试应直接校验并发布已有的测试链。
    let owner = runtime.clone();
    crate::host::async_rt::block_on(async move { owner.enrol_new_macbook(generation).await }).unwrap();
    assert!(Preparation::begin(&runtime, ACCOUNT, generation, MacBook).is_err());
    assert_eq!(std::fs::read(&active.identity).unwrap(), expected);
    assert_eq!(std::fs::read(&pc.identity).unwrap(), pc_bytes);
    assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
    assert!(!stop.is_stopped());
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert_eq!(runtime.local_application_id(), profile.did());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn pending_macbook_result_binds_only_the_current_account_and_resumes_requested_service() {
    use super::enrolment::{IndependentIdentity::MacBook, Preparation};
    let fixture = Fixture::new();
    let mut config = AppConfig::load_readonly(&fixture.root);
    config.device_mode = DeviceMode::MacBook;
    config.save().unwrap();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    assert!(runtime.engine.stop_token().is_none());
    assert_eq!(runtime.device_profile_state().macbook_credentials, MacBookCredentials::Missing);
    let first_generation = runtime.account_session_generation();
    let attempt = Preparation::begin(&runtime, ACCOUNT, first_generation, MacBook).unwrap();
    let pending = BootstrapPaths::for_data_dir(&attempt.pending);
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, 14);
    profile.save(&pending.profile).unwrap();
    identity.save(&pending.identity).unwrap();
    runtime.install_credential(token("fixture-other"), false).unwrap();
    assert!(attempt.publish(&runtime, ACCOUNT, None).is_err());
    drop(attempt);
    runtime.install_credential(token(ACCOUNT), false).unwrap();
    assert!(runtime.engine.stop_token().is_none());
    assert!(Preparation::begin(&runtime, ACCOUNT, first_generation, MacBook).is_err());
    let current_generation = runtime.account_session_generation();
    let owner = runtime.clone();
    crate::host::async_rt::block_on(async move { owner.enrol_new_macbook(current_generation).await }).unwrap();
    assert_eq!(runtime.device_profile_state().macbook_credentials, MacBookCredentials::Ready);
    assert_eq!(runtime.local_application_id(), profile.did());
    let revision = runtime.sdk_host.snapshot().identity_revision;
    let (bound, _) = runtime.engine.local_authenticated_identity(revision).unwrap();
    assert_eq!(bound.did, identity.did);
    assert!(!BootstrapPaths::for_data_dir(&fixture.root).identity.exists());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn failed_mac_generation_restores_pc_listener_and_saved_choice() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let original = runtime.sdk_host.snapshot().local_device;
    let stop = runtime.engine.stop_token().unwrap();
    let mac = identity_root(&fixture.root, DeviceMode::MacBook, ACCOUNT);
    let paths = BootstrapPaths::for_data_dir(&mac);
    std::fs::write(&paths.adv_keys, b"{invalid").unwrap();
    let error = runtime.set_device_mode(DeviceMode::MacBook).unwrap_err();
    assert!(error.to_string().contains("已恢复原身份"));
    assert!(stop.is_stopped());
    assert_eq!(AppConfig::load_readonly(&fixture.root).device_mode, DeviceMode::XiaomiPc);
    assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
    let host = runtime.sdk_host.snapshot();
    assert_eq!(host.local_device.device_id, original.device_id);
    assert_eq!(host.local_device.local_ble_short_id, original.local_ble_short_id);
    assert!(runtime.engine.snapshot().wlan_endpoint.is_some());
    let (identity, info) = runtime.engine.local_authenticated_identity(host.identity_revision).unwrap();
    assert_eq!((identity.device_type, info.device_type), (4, 4));
    assert_eq!(identity.did, pc.device_id_hash_base64());
    assert_eq!(std::fs::read(&paths.adv_keys).unwrap(), b"{invalid");
    runtime.shutdown_daemon_runtime();
}

#[test]
fn transfer_switch_requires_separate_confirmation_and_honors_revocation() {
    use crate::host::device_profile::{
        permits_p2p_for_path, requires_network_switch_confirmation,
    };
    use crate::runtime::host_adapter::ApplicationHostAdapter;
    use crate::services::file_transfer::confirmation::SameAccountReceivePolicy;
    use interconnect_core::driver_api::{
        wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState,
            WifiInterfaceInfo, WifiP2pDriver,
        },
        StopToken,
    };
    use std::sync::atomic::AtomicUsize;

    struct MockWifiStateDriver(WifiConnectionState);

    impl WifiP2pDriver for MockWifiStateDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities::default()
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: self.0,
                ..Default::default()
            })
        }

        fn join_group(
            &self,
            _config: &P2pJoinConfig,
            _stop: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("测试桩禁止实际入组")
        }
    }

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let host = &runtime.sdk_host;
    let transfer = "com.xiaomi.hyperConnect:miLyraShareTransfer";
    let cast = crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
    // 默认模式为 ConcurrentOnly + prefer_lan_when_concurrent = true，同网拒绝非强制 P2P 升级。
    assert!(!host.allow_p2p_upgrade(transfer, true));
    assert!(!host.allow_p2p_upgrade(cast, true));

    // 1. 显式开启「允许直连切换网络」（allow_cross_network && !prevent_wifi_switch）后，
    // 入组应立即放行且触发 0 次阻塞确认弹窗；撤销至 ConcurrentOnly / LanOnly 后按动作级门控生效。
    runtime.set_mirror_relay_enabled(true).unwrap();
    let allow_all = TransferPreferences {
        prefer_lan: false,
        prevent_wifi_switch: false,
        allow_cross_network: true,
    };
    runtime.set_transfer_preferences(DeviceMode::XiaomiPc, allow_all).unwrap();
    assert!(!runtime.device_profile_state().confirm_network_switch);
    assert!(host.allow_p2p_upgrade(cast, true));
    assert!(host.allow_p2p_upgrade(cast, false));
    let cast_prompts = Arc::new(AtomicUsize::new(0));
    let cast_prompts_seen = cast_prompts.clone();
    runtime.file_transfer.install_confirmation_handler(Arc::new(move |prompt| {
        cast_prompts_seen.fetch_add(1, Ordering::SeqCst);
        if let Some(reply) = prompt.reply {
            let _ = reply.decide(false);
        }
    }));
    let cast_active = || host.allow_p2p_upgrade(cast, true);
    assert!(host.authorize_p2p_join(cast, &cast_active));
    assert_eq!(cast_prompts.load(Ordering::SeqCst), 0);

    // 撤销 prevent_wifi_switch（置为 true -> ConcurrentOnly）：在已连主网的无并发驱动上立即拒绝切网动作。
    let connected_host = ApplicationHostAdapter::new(
        &runtime.settings.read().unwrap(),
        None,
        Arc::new(MockWifiStateDriver(WifiConnectionState::Connected)),
    )
    .with_transfer(runtime.settings.clone(), &runtime.file_transfer);
    runtime
        .set_transfer_preferences(
            DeviceMode::XiaomiPc,
            TransferPreferences {
                prefer_lan: false,
                prevent_wifi_switch: true,
                allow_cross_network: true,
            },
        )
        .unwrap();
    assert!(!connected_host.allow_p2p_upgrade(cast, true));
    assert!(!connected_host.allow_p2p_upgrade(cast, false));
    assert!(!connected_host.authorize_p2p_join(cast, &|| true));

    // 撤销 allow_cross_network（置为 false -> LanOnly）全路径拒绝。
    runtime
        .set_transfer_preferences(
            DeviceMode::XiaomiPc,
            TransferPreferences {
                prefer_lan: false,
                prevent_wifi_switch: false,
                allow_cross_network: false,
            },
        )
        .unwrap();
    assert!(!host.allow_p2p_upgrade(cast, true));
    assert!(!host.allow_p2p_upgrade(cast, false));
    assert!(!host.authorize_p2p_join(cast, &|| true));

    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    let mac_connected_host = ApplicationHostAdapter::new(
        &runtime.settings.read().unwrap(),
        None,
        Arc::new(MockWifiStateDriver(WifiConnectionState::Connected)),
    )
    .with_transfer(runtime.settings.clone(), &runtime.file_transfer);
    for alias in [
        transfer, "com.miui.mishare.connectivity:miShareBasic",
        "com.xiaomi.mirror:CrossFileShare", "pcmanager:miLyraShareTransfer",
        "miShareBasic", "miLyraShare", "miOneHopShareAdvance", "ExpressChannel", "00270525",
        "Transfer", "Share",
    ] {
        assert!(!mac_connected_host.allow_p2p_upgrade(alias, true));
        assert!(!mac_connected_host.allow_p2p_upgrade(alias, false));
    }
    for aux in [
        "com.xiaomi.hyperConnect:LyraAccountApService",
        "com.milink.service:NotificationTrans",
        "com.milink.service:UpgradeContinuityService",
        "com.xiaomi.trustservice:mitrustservice",
    ] {
        assert!(!host.allow_p2p_upgrade(aux, true));
        assert!(!host.allow_p2p_upgrade(aux, false));
        assert!(!host.authorize_p2p_join(aux, &|| true));
    }
    let mut preferences = TransferPreferences::defaults(DeviceMode::MacBook);
    preferences.allow_cross_network = true;
    runtime.set_transfer_preferences(DeviceMode::MacBook, preferences).unwrap();
    assert!(!mac_connected_host.allow_p2p_upgrade(transfer, false));
    preferences.prevent_wifi_switch = false;
    runtime.set_transfer_preferences(DeviceMode::MacBook, preferences).unwrap();
    assert!(!runtime.device_profile_state().confirm_network_switch);
    let active = || host.allow_p2p_upgrade(transfer, false);
    assert!(active());
    assert!(!host.allow_p2p_upgrade(transfer, true));
    runtime.file_transfer.install_same_account_receive_policy(Arc::new(|_| SameAccountReceivePolicy::Accept));
    let count = Arc::new(AtomicUsize::new(0));
    let prompts = count.clone();
    runtime.file_transfer.install_confirmation_handler(Arc::new(move |prompt| {
        prompts.fetch_add(1, Ordering::SeqCst);
        if let Some(reply) = prompt.reply {
            let _ = reply.decide(false);
        }
    }));
    // MacBook 显式开启直连切网后，入组直接放行且不弹出阻塞确认框。
    assert!(host.authorize_p2p_join(transfer, &active));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // 撤销偏好后立即拒绝升级与入组。
    runtime
        .set_transfer_preferences(
            DeviceMode::MacBook,
            TransferPreferences::defaults(DeviceMode::MacBook),
        )
        .unwrap();
    assert!(!active());
    assert!(!host.authorize_p2p_join(transfer, &|| true));
    assert_eq!(count.load(Ordering::SeqCst), 0);

    // 2. 非破坏性路径（switches_primary_wifi == false，例如纯有线联网且 Wi-Fi 空闲）：
    // 即使 prevent_wifi_switch == true，只要 allow_cross_network == true 仍应允许 P2P 且 0 弹窗；
    // allow_cross_network == false 时仍拒绝 P2P。
    let protected_but_cross = TransferPreferences {
        prefer_lan: true,
        prevent_wifi_switch: true,
        allow_cross_network: true,
    };
    assert!(permits_p2p_for_path(protected_but_cross, false));
    assert!(!permits_p2p_for_path(protected_but_cross, true));
    assert!(!requires_network_switch_confirmation(
        DeviceMode::MacBook,
        Some(protected_but_cross),
        false,
    ));
    assert!(!requires_network_switch_confirmation(
        DeviceMode::MacBook,
        None,
        false,
    ));
    let cross_disabled = TransferPreferences {
        prefer_lan: false,
        prevent_wifi_switch: false,
        allow_cross_network: false,
    };
    assert!(!permits_p2p_for_path(cross_disabled, false));

    let non_disruptive_host = ApplicationHostAdapter::new(
        &runtime.settings.read().unwrap(),
        None,
        Arc::new(MockWifiStateDriver(WifiConnectionState::Disconnected)),
    )
    .with_transfer(runtime.settings.clone(), &runtime.file_transfer);
    assert!(!non_disruptive_host.p2p_switches_primary_wifi());
    runtime
        .set_transfer_preferences(DeviceMode::MacBook, protected_but_cross)
        .unwrap();
    assert!(non_disruptive_host.allow_p2p_upgrade(transfer, false));
    assert!(non_disruptive_host.authorize_p2p_join(transfer, &|| true));
    assert_eq!(count.load(Ordering::SeqCst), 0);

    runtime
        .set_transfer_preferences(DeviceMode::MacBook, cross_disabled)
        .unwrap();
    assert!(!non_disruptive_host.allow_p2p_upgrade(transfer, false));
    assert!(!non_disruptive_host.authorize_p2p_join(transfer, &|| true));
    assert_eq!(count.load(Ordering::SeqCst), 0);

    runtime.shutdown_daemon_runtime();
}

#[test]
fn set_device_mode_returns_structured_precondition_command_errors() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();

    // 已登录但未申请 MacBook 独立证书 -> macbook_credentials_missing
    let missing_err = runtime.set_device_mode(DeviceMode::MacBook).unwrap_err();
    let missing_cmd = missing_err
        .downcast_ref::<crate::runtime::CommandError>()
        .expect("缺少 MacBook 证书应返回结构化 CommandError");
    assert_eq!(missing_cmd.code, "macbook_credentials_missing");
    assert_eq!(
        missing_cmd.message,
        "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换"
    );

    // 证书材料设备类型无效 -> identity_precondition_failed
    fixture.prepare(DeviceMode::MacBook, ACCOUNT, 4);
    let invalid_err = runtime.set_device_mode(DeviceMode::MacBook).unwrap_err();
    let invalid_cmd = invalid_err
        .downcast_ref::<crate::runtime::CommandError>()
        .expect("无效 MacBook 证书应返回结构化 CommandError");
    assert_eq!(invalid_cmd.code, "identity_precondition_failed");

    // 退出登录后切换 MacBook -> identity_precondition_failed
    assert_eq!(runtime.logout(), 0);
    let signed_out_err = runtime.set_device_mode(DeviceMode::MacBook).unwrap_err();
    let signed_out_cmd = signed_out_err
        .downcast_ref::<crate::runtime::CommandError>()
        .expect("未登录切换 MacBook 应返回结构化 CommandError");
    assert_eq!(signed_out_cmd.code, "identity_precondition_failed");

    runtime.shutdown_daemon_runtime();
}

#[test]
fn join_code_only_contains_live_discovery_fields_and_expires_with_its_generation() {
    use std::net::Ipv4Addr;
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    let lan = Ipv4Addr::new(10, 254, 253, 252);
    assert!(runtime.join_advertisement(lan).is_err());
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert!(runtime.join_advertisement(lan).is_err());
    runtime.start_unified_service().unwrap();
    assert!(runtime.join_advertisement(Ipv4Addr::LOCALHOST).is_err());
    assert!(runtime.join_advertisement(Ipv4Addr::UNSPECIFIED).is_err());
    let ad = runtime.join_advertisement(lan).unwrap();
    let port = runtime.engine.snapshot().wlan_endpoint.unwrap().port();
    assert!(ad.payload.contains(&format!("?deviceId={}&UID=", mac.device_id_short_hex())));
    assert!(ad.payload.ends_with(&format!(
        r#"&address=[{{"t":"ip","ip":"{lan}","port":{port}}}]&deviceType=14&as=1"#
    )));
    for private in [ACCOUNT, mac.did(), &mac.device_id_hash_base64()] {
        assert!(!ad.payload.contains(private));
    }
    let png = image::load_from_memory(&ad.png().unwrap()).unwrap().into_luma8();
    assert_eq!(png.width(), png.height());
    assert!(png.width() >= 200 && png.pixels().any(|p| p[0] == 0));
    assert!(png.rows().take(24).all(|mut row| row.all(|p| p[0] == 255)));
    let other = runtime.join_advertisement(Ipv4Addr::new(10, 254, 253, 251)).unwrap();
    assert_ne!(ad.scope, other.scope);
    runtime.stop_unified_service();
    assert!(runtime.join_advertisement(lan).is_err());
    runtime.start_unified_service().unwrap();
    assert_ne!(ad.scope, runtime.join_advertisement(lan).unwrap().scope);
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(runtime.join_advertisement(lan).is_err());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn switching_restarting_and_switching_back_preserves_stores_and_account() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let pc_paths = BootstrapPaths::for_data_dir(&fixture.root);
    let mac_root = identity_root(&fixture.root, DeviceMode::MacBook, ACCOUNT);
    let mac_paths = BootstrapPaths::for_data_dir(&mac_root);
    let original = std::fs::read(&pc_paths.identity).unwrap();
    let separate = std::fs::read(&mac_paths.identity).unwrap();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let account_generation = runtime.account_session_generation();
    let pc_business_id = runtime.local_application_id();
    runtime.plugin_host.kv_sync.put_and_push("fixture", "fixture-peer", "key", vec![1]);
    runtime.plugin_host.mirror_cast.set_peer_ip("fixture-peer", "192.0.2.1");
    let stop = runtime.engine.stop_token().unwrap();
    let downloads = runtime.file_transfer.download_dir();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    assert!(stop.is_stopped());
    assert_eq!(runtime.identity_data_dir(), mac_root);
    assert_eq!(runtime.account_session_generation(), account_generation);
    assert_eq!(runtime.file_transfer.download_dir(), downloads);
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), mac.device_id_short_hex());
    let host = runtime.sdk_host.snapshot();
    assert_eq!(host.local_device.device_id, mac.did());
    assert_eq!(runtime.plugin_host.kv_sync.local_device_id(), mac.did());
    assert!(runtime.plugin_host.kv_sync.drain_outbound_for("fixture-peer").is_empty());
    assert_eq!(runtime.plugin_host.mirror_cast.peer_ip("fixture-peer"), None);
    assert_eq!(runtime.plugin_host.miplay_signaling.local_miplay_id(),
        crate::services::mirror::lyra_adv::crc16_miplay_id(mac.did()));
    use crate::continuity::networking::{property::PropertyType, PropertyValue};
    assert!(matches!(runtime.plugin_host.properties.snapshot()[&PropertyType::PropOstype], PropertyValue::Int(5)));
    let (identity, info) = runtime.engine.local_authenticated_identity(host.identity_revision).unwrap();
    assert_eq!(identity.device_type, 14);
    assert_eq!(info.device_type, 14);
    assert_eq!(info.os_type, 5);
    assert_ne!(std::fs::read(&pc_paths.adv_keys).unwrap(), std::fs::read(&mac_paths.adv_keys).unwrap());
    assert_eq!(runtime.device_profile_state().macbook_credentials, MacBookCredentials::Ready);
    assert!(runtime.identity_provider.enrollment_credential(&host.account.unwrap()).is_err());
    assert!(runtime.set_transfer_preferences(DeviceMode::XiaomiPc,
        TransferPreferences::defaults(DeviceMode::XiaomiPc)).is_err());
    runtime.shutdown_daemon_runtime();
    drop(runtime);
    let runtime = fixture.open();
    assert_eq!(runtime.device_mode(), DeviceMode::MacBook);
    assert!(runtime.sdk_host.identity_enrolled());
    runtime.start_unified_service().unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPad).unwrap();
    assert_eq!(runtime.identity_data_dir(), fixture.root);
    assert_eq!(runtime.plugin_host.kv_sync.local_device_id(), pc_business_id);
    assert!(matches!(runtime.plugin_host.properties.snapshot()[&PropertyType::PropOstype], PropertyValue::Int(3)));
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), pc.device_id_short_hex());
    let revision = runtime.sdk_host.snapshot().identity_revision;
    let (identity, info) = runtime.engine.local_authenticated_identity(revision).unwrap();
    assert_eq!(identity.device_type, 4);
    assert_eq!(info.device_type, 2);
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    let revision = runtime.sdk_host.snapshot().identity_revision;
    let (_, info) = runtime.engine.local_authenticated_identity(revision).unwrap();
    assert_eq!((info.device_type, info.os_type), (4, 0));
    assert_eq!(std::fs::read(&pc_paths.identity).unwrap(), original);
    assert_eq!(std::fs::read(&mac_paths.identity).unwrap(), separate);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn mac_account_without_material_never_reuses_previous_authenticated_generation() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let mac = fixture.prepare(DeviceMode::MacBook, ACCOUNT, 14);
    let runtime = fixture.open();
    runtime.set_device_mode(DeviceMode::MacBook).unwrap();
    runtime.start_unified_service().unwrap();
    let before = runtime.engine.stop_token().unwrap();
    let original = runtime.identity_data_dir();
    runtime.install_credential(token("fixture-other"), false).unwrap();
    assert!(before.is_stopped());
    assert_ne!(original, runtime.identity_data_dir());
    assert_ne!(runtime.plugin_host.kv_sync.local_device_id(), mac.did());
    assert_ne!(runtime.plugin_host.kv_sync.local_device_id(), runtime.config.device_id);
    assert_eq!(runtime.plugin_host.kv_sync.local_device_id(), runtime.local_application_id());
    assert!(!runtime.sdk_host.identity_enrolled());
    assert!(runtime.engine.stop_token().is_none());
    assert!(!BootstrapPaths::for_data_dir(&runtime.identity_data_dir()).identity.exists());
    runtime.install_credential(token(ACCOUNT), false).unwrap();
    assert_eq!(original, runtime.identity_data_dir());
    assert!(runtime.engine.stop_token().is_some());
    assert_eq!(runtime.logout(), 0);
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), pc.device_id_short_hex());
    assert!(!runtime.sdk_host.identity_enrolled());
    runtime.shutdown_daemon_runtime();
}

#[test]
fn autonomous_go_driver_allows_non_disruptive_p2p_on_xiaomi_pc_without_confirmation() {
    use crate::runtime::host_adapter::ApplicationHostAdapter;
    use interconnect_core::driver_api::{
        wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pJoinConfig, WifiConnectionState,
            WifiInterfaceInfo, WifiP2pDriver,
        },
        StopToken,
    };
    use std::sync::atomic::AtomicUsize;

    struct AutonomousGoConnectedWifiDriver;

    impl WifiP2pDriver for AutonomousGoConnectedWifiDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }

        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                ..Default::default()
            })
        }

        fn join_group(
            &self,
            _config: &P2pJoinConfig,
            _stop: StopToken,
        ) -> anyhow::Result<P2pAssociation> {
            anyhow::bail!("测试桩禁止实际入组")
        }
    }

    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let transfer = "com.xiaomi.hyperConnect:miLyraShareTransfer";
    let prompts = Arc::new(AtomicUsize::new(0));
    let prompts_seen = prompts.clone();
    runtime.file_transfer.install_confirmation_handler(Arc::new(move |prompt| {
        prompts_seen.fetch_add(1, Ordering::SeqCst);
        if let Some(reply) = prompt.reply {
            let _ = reply.decide(false);
        }
    }));

    // 即便主 Wi-Fi 处于 Connected，支持独立虚拟网卡 Autonomous GO 的驱动不切主网。
    let host = ApplicationHostAdapter::new(
        &runtime.settings.read().unwrap(),
        None,
        Arc::new(AutonomousGoConnectedWifiDriver),
    )
    .with_transfer(runtime.settings.clone(), &runtime.file_transfer);
    assert!(!host.p2p_switches_primary_wifi());

    // XiaomiPc 开启防止切网（ConcurrentOnly）且允许跨网时，
    // 无损 HostAutonomousGo 放行，而破坏性 JoinLegacySwitchSta 严禁放行（§5.4 动作级门控）。
    use interconnect_core::driver_api::wifi_p2p::P2pAction;
    let pcmanager = "pcmanager:miLyraShareTransfer";
    let cast = crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::ConcurrentOnly)
        .unwrap();
    runtime
        .set_network_advanced_settings(
            DeviceMode::XiaomiPc,
            NetworkAdvancedSettings {
                prefer_lan_when_concurrent: true,
                ..NetworkAdvancedSettings::default()
            },
        )
        .unwrap();
    // 同网 pcmanager:miLyraShareTransfer：允许无损 HostAutonomousGo，严禁 JoinLegacySwitchSta。
    assert!(host.allow_p2p_action(pcmanager, true, P2pAction::HostAutonomousGo));
    assert!(!host.allow_p2p_action(pcmanager, true, P2pAction::JoinLegacySwitchSta));
    assert!(host.authorize_p2p_action(pcmanager, P2pAction::HostAutonomousGo, &|| true));
    assert!(!host.authorize_p2p_action(pcmanager, P2pAction::JoinLegacySwitchSta, &|| true));
    // 同网 com.xiaomi.mirror:cast：prefer_lan_when_concurrent=true 时拒绝 P2P 升级以便 52020 反向 WLAN 接管。
    assert!(!host.allow_p2p_action(cast, true, P2pAction::HostAutonomousGo));
    assert!(host.allow_p2p_action(cast, false, P2pAction::HostAutonomousGo));
    assert!(!host.allow_p2p_action(cast, false, P2pAction::JoinLegacySwitchSta));
    assert!(host.allow_p2p_upgrade(transfer, false));
    assert!(host.authorize_p2p_join(transfer, &|| true));
    assert!(!host.allow_p2p_action(transfer, false, P2pAction::JoinLegacySwitchSta),
        "虚拟建组许可不能转用于物理网卡入组");
    assert_eq!(prompts.load(Ordering::SeqCst), 0);

    // 切换至 LanOnly 后，即使是无损虚拟 GO 也必须全路径拒绝。
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly)
        .unwrap();
    assert!(!host.allow_p2p_action(pcmanager, true, P2pAction::HostAutonomousGo));
    assert!(!host.allow_p2p_action(cast, false, P2pAction::HostAutonomousGo));
    assert!(!host.authorize_p2p_action(pcmanager, P2pAction::HostAutonomousGo, &|| true));

    // 切换至 AllowSwitch 后，放行物理切网动作。
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::AllowSwitch)
        .unwrap();
    assert!(host.allow_p2p_action(pcmanager, true, P2pAction::JoinLegacySwitchSta));
    assert!(host.authorize_p2p_action(pcmanager, P2pAction::JoinLegacySwitchSta, &|| true));

    // 正在进行的 P2P 会话子令牌在用户切换至 LanOnly 时必须立即撤销，且不影响宿主主代次 StopToken。
    let parent_stop = interconnect_core::driver_api::StopToken::default();
    let active_p2p_session = runtime.p2p_policy.register_active_p2p_session(&parent_stop);
    assert!(!active_p2p_session.is_stopped());
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly)
        .unwrap();
    assert!(active_p2p_session.is_stopped());
    assert!(!parent_stop.is_stopped());

    // 桌面宿主在 ConcurrentOnly 模式下，若入组前 Wi-Fi 空闲（baseline_switches_wifi = false），
    // 即使入组连上手机 GO 后底层 Wi-Fi 变为 Connected，按入组前基线复核仍应放行，绝不自撤连接；
    // 但若中途切至 LanOnly，则必须立即拒绝。
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::ConcurrentOnly)
        .unwrap();
    assert!(host.allow_p2p_action_with_impact(
        transfer,
        false,
        P2pAction::JoinLegacySwitchSta,
        false,
    ));
    assert!(host.authorize_p2p_action_with_impact(
        transfer,
        P2pAction::JoinLegacySwitchSta,
        false,
        &|| true,
    ));
    assert!(!host.allow_p2p_action_with_impact(
        transfer,
        false,
        P2pAction::JoinLegacySwitchSta,
        true,
    ));
    runtime
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly)
        .unwrap();
    assert!(!host.allow_p2p_action_with_impact(
        transfer,
        false,
        P2pAction::JoinLegacySwitchSta,
        false,
    ));

    runtime.shutdown_daemon_runtime();
}
