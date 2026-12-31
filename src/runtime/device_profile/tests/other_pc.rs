//! 主、副身份共用同一份类型 21 档案，角色切换须先释放监听，并保留每个账号原有的选择。

use super::*;
use crate::host::device_profile::LanReceiverState;
use crate::runtime::device_profile::enrolment::{IndependentIdentity, Preparation};
use std::fs;

#[test]
fn other_pc_takes_over_the_existing_receiver_and_restores_both_roles_after_restart() {
    let fixture = Fixture::new();
    let pc = fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let other = fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let root = identity_root(&fixture.root, DeviceMode::OtherPc, ACCOUNT);
    let paths = BootstrapPaths::for_data_dir(&root);
    let original = fs::read(&paths.identity).unwrap();
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let generation = runtime.account_session_generation();
    runtime.set_lan_receiver(generation, true).unwrap();
    let receiver = runtime.lan_receiver.engine().unwrap();
    let prior = runtime.sdk_host.snapshot().local_device.capabilities;
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    assert!(receiver.stop_token().is_none());
    assert!(runtime.lan_receiver.engine().is_none());
    assert!(runtime.engine.stop_token().is_some());
    assert_eq!(runtime.account_session_generation(), generation);
    assert_eq!(runtime.identity_data_dir(), root);
    assert_eq!(runtime.local_application_id(), other.did());
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), other.device_id_short_hex());
    assert_eq!(runtime.device_profile_state().other_pc_credentials, IdentityCredentials::Ready);
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Waiting);
    assert!(runtime.set_lan_receiver(generation, true).is_err());
    assert_eq!(fs::read(root.join("enabled")).unwrap(), b"1");
    runtime.shutdown_daemon_runtime();
    drop(runtime);

    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    assert_eq!(runtime.device_mode(), DeviceMode::OtherPc);
    assert_eq!(runtime.local_application_id(), other.did());
    assert!(runtime.lan_receiver.engine().is_none());
    let stop = runtime.engine.stop_token().unwrap();
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert!(stop.is_stopped());
    assert_eq!(runtime.plugin_host.remote_file.local_device_id(), pc.device_id_short_hex());
    assert!(runtime.sdk_host.snapshot().local_device.capabilities == prior);
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Listening);
    assert_eq!(runtime.lan_receiver.engine().unwrap().config().data_dir, root);
    assert_eq!(fs::read(&paths.identity).unwrap(), original);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn other_pc_enrolment_is_explicit_and_never_enables_the_secondary_receiver() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    let runtime = fixture.open();
    runtime.start_unified_service().unwrap();
    let pc = runtime.engine.stop_token().unwrap();
    let root = identity_root(&fixture.root, DeviceMode::OtherPc, ACCOUNT);
    let generation = runtime.account_session_generation();
    assert!(runtime.set_device_mode(DeviceMode::OtherPc).is_err());
    assert!(!root.exists());
    assert!(Preparation::begin(&runtime, ACCOUNT, generation + 1, IndependentIdentity::OtherPc).is_err());

    let pending = BootstrapPaths::for_data_dir(&root.join("pending"));
    let (profile, identity) = fixture.authority.identity_with_device_type(ACCOUNT, 21);
    profile.save(&pending.profile).unwrap();
    identity.save(&pending.identity).unwrap();
    let owner = runtime.clone();
    crate::host::async_rt::block_on(async move { owner.enrol_other_pc(generation).await }).unwrap();
    assert_eq!(runtime.device_mode(), DeviceMode::XiaomiPc);
    assert!(!pc.is_stopped());
    assert_eq!(runtime.device_profile_state().other_pc_credentials, IdentityCredentials::Present);
    assert_eq!(runtime.device_profile_state().lan_receiver, LanReceiverState::Disabled);
    assert!(!root.join("enabled").exists());
    assert!(Preparation::begin(&runtime, ACCOUNT, generation, IndependentIdentity::LanReceiver).is_err());
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    assert_eq!(runtime.local_application_id(), profile.did());
    runtime.install_credential(token("example-alternate-account"), false).unwrap();
    assert_ne!(runtime.local_application_id(), profile.did());
    assert_eq!(runtime.device_profile_state().other_pc_credentials, IdentityCredentials::Missing);
    assert!(runtime.engine.stop_token().is_none());
    assert!(!runtime.identity_data_dir().starts_with(&root));
    assert!(!BootstrapPaths::for_data_dir(&runtime.identity_data_dir()).identity.exists());
    runtime.logout();
    assert_eq!(runtime.device_profile_state().other_pc_credentials, IdentityCredentials::SignedOut);
    runtime.shutdown_daemon_runtime();
}

#[test]
fn other_pc_uses_only_wlan_and_the_selected_services_even_after_configuration_changes() {
    let fixture = Fixture::new();
    fixture.prepare(DeviceMode::XiaomiPc, ACCOUNT, 4);
    fixture.prepare(DeviceMode::OtherPc, ACCOUNT, 21);
    let runtime = fixture.open();
    runtime.set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::AllowSwitch).unwrap();
    runtime.set_device_mode(DeviceMode::OtherPc).unwrap();
    runtime.start_unified_service().unwrap();
    let registry = runtime.engine.registry();
    assert_eq!(runtime.wifi_direct_mode(), WifiDirectMode::LanOnly);
    runtime.set_spoof_as_pad(false).unwrap();
    assert_eq!(runtime.device_mode(), DeviceMode::OtherPc);
    assert!(!runtime.engine.p2p_policy().p2p_advertise_medium());
    assert!(runtime.engine.ble_sessions().is_none());
    assert!(runtime.set_wifi_direct_mode(DeviceMode::OtherPc, WifiDirectMode::AllowSwitch).is_err());
    let local = runtime.sdk_host.snapshot().local_device;
    assert_eq!(local.device_name, runtime.device_name());
    assert!(local.capabilities.mdns_extensions.is_empty());
    assert_eq!(local.capabilities.business_services.len(), 2);
    assert!(registry.is_enabled("universalClipboard"));
    assert!(registry.is_enabled("miShareBasic"));
    assert!(registry.is_enabled("DistributedFile"));
    assert!(registry.is_enabled("com.milink.service:DistributedFileServer"));
    assert!(!DeviceMode::OtherPc.supports_phone_unlock());
    assert!(!registry.is_enabled(crate::services::trust_service::SERVICE));
    assert_eq!(
        runtime.unlock_phone("nonexistent-device").unwrap_err().code,
        "mirror_relay_disabled"
    );
    assert_eq!(registry.specifications().len(), 4);
    let capabilities = |method| runtime.dispatch_daemon_value(method, serde_json::json!({})).result.unwrap();
    let services = capabilities("plugin.capabilities");
    let names = services["services"].as_array().unwrap();
    assert_eq!(names.len(), 5);
    assert!(names.iter().any(|s| s == "pcmanager:miLyraShareTransfer"));
    assert!(names.iter().any(|s| s == "com.milink.service:universalClipboard"));
    assert!(names.iter().any(|s| s == "com.milink.service:DistributedFileServer"));
    assert_eq!(services["shared_channel_handlers"], 0);
    let features = capabilities("service.capabilities");
    let features = features["features"].as_array().unwrap();
    assert!(features.iter().any(|s| s == "remote_file_management"));
    assert!(!features.iter().any(|s| s == "screen_mirror_cast"));
    runtime.set_clipboard_sync_enabled(false).unwrap();
    assert!(!registry.is_enabled("universalClipboard"));
    assert_eq!(capabilities("plugin.capabilities")["services"].as_array().unwrap().len(), 4);
    let capabilities = runtime.sdk_host.snapshot().local_device.capabilities;
    assert_eq!(capabilities.business_services.len(), 1);
    assert_eq!(capabilities.business_services[0].service_name, "miLyraShare");
    runtime.set_clipboard_sync_enabled(true).unwrap();
    assert!(registry.is_enabled("universalClipboard"));
    assert!(!registry.is_enabled("CrossFileShare"));
    runtime.set_device_mode(DeviceMode::XiaomiPc).unwrap();
    assert_eq!(runtime.wifi_direct_mode(), WifiDirectMode::AllowSwitch);
    assert!(registry.is_enabled("CrossFileShare"));
    assert!(registry.is_enabled("shared_channel"));
    assert!(runtime.lan_receiver.engine().is_none());
    runtime.shutdown_daemon_runtime();
}
