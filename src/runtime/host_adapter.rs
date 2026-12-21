//! 应用配置向 SDK 一致快照的单向适配，不暴露 Runtime 对象。

use crate::continuity::{
    identity::profile::account_hash_for_uid,
    netbus::peer::ShortDeviceId,
    sdk::host_adapter::*,
};
use crate::host::config::AppConfig;
use crate::host::lock_policy::lock_required;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use interconnect_core::driver_api::wifi_p2p::WifiP2pDriver;

pub(super) struct ApplicationHostAdapter {
    state: Mutex<HostSnapshot>,
    // 不读取中毒的身份快照；隔离快照永久撤销账号及能力声明，版本号使旧代次失效。
    quarantined: HostSnapshot,
    enrolled: std::sync::atomic::AtomicBool,
    bluetooth_identity: crate::bluetooth::local_identity::LocalBluetoothIdentity,
    wifi: Arc<dyn WifiP2pDriver>,
}

fn local_descriptor(config: &AppConfig, short_id: ShortDeviceId) -> LocalDeviceDescriptor {
    LocalDeviceDescriptor {
        device_id: config.device_id.clone(),
        device_name: config.device_name.clone(),
        device_type: if config.spoof_as_pad { 2 } else { 4 },
        local_ble_short_id: short_id,
        model_name: crate::paths::default_device_name().into(),
        capabilities: LocalCapabilities {
            business_services: super::service_registration::linux_pc_business_services_for(
                config.cross_device_flow_enabled && config.notification_relay_enabled,
                config.cross_device_flow_enabled && config.mirror_relay_enabled,
            ),
            mdns_extensions: super::service_registration::legacy_mdns_extensions(),
        },
    }
}

impl ApplicationHostAdapter {
    pub(super) fn new(config: &AppConfig, lyra_id: Option<&str>, wifi: Arc<dyn WifiP2pDriver>) -> Self {
        let short_id = lyra_id.and_then(ShortDeviceId::from_hex).unwrap_or_else(|| {
            let digest = Sha256::digest(lyra_id.unwrap_or(&config.device_id).as_bytes());
            ShortDeviceId::from_bytes([digest[0], digest[1], digest[2], digest[3]])
        });
        let initial = HostSnapshot { revision: 1, identity_revision: 1, local_device: local_descriptor(config, short_id), account: None };
        let mut quarantined = initial.clone();
        quarantined.revision = u64::MAX;
        quarantined.identity_revision = u64::MAX;
        quarantined.local_device.capabilities.business_services.clear();
        quarantined.local_device.capabilities.mdns_extensions.clear();
        Self {
            enrolled: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(initial),
            quarantined,
            bluetooth_identity: Default::default(),
            wifi,
        }
    }

    pub(super) fn update_config(&self, config: &AppConfig) -> anyhow::Result<()> {
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        let next = local_descriptor(config, state.local_device.local_ble_short_id);
        if next == state.local_device {
            return Ok(());
        }
        if next.device_id != state.local_device.device_id
            || next.device_type != state.local_device.device_type
        {
            state.identity_revision += 1;
        }
        state.revision += 1;
        state.local_device = next;
        Ok(())
    }

    /// 账号授权上下文更换后，旧快照中的认证代次立即失效。
    pub(super) fn replace_account(&self, user_id: Option<&str>) -> anyhow::Result<()> {
        self.enrolled.store(false, std::sync::atomic::Ordering::Release);
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        state.account = user_id.map(|uid| AccountIdentity {
            user_id: uid.to_owned(),
            account_hash: account_hash_for_uid(uid),
        });
        state.revision += 1;
        state.identity_revision += 1;
        Ok(())
    }

    /// 证书引导成功后，已有证书材料及信任密钥可能已换代，旧任务须重新读取。
    pub(super) fn identity_ready(&self, short_id: Option<ShortDeviceId>) -> anyhow::Result<()> {
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        if let Some(short_id) = short_id { state.local_device.local_ble_short_id = short_id; }
        state.revision += 1;
        state.identity_revision += 1;
        self.enrolled.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(super) fn identity_enrolled(&self) -> bool {
        !self.state.is_poisoned() && self.enrolled.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl HostAdapter for ApplicationHostAdapter {
    fn snapshot(&self) -> HostSnapshot {
        match self.state.lock() {
            Ok(state) => state.clone(),
            Err(_) => self.quarantined.clone(),
        }
    }

    fn hardware_descriptor(&self) -> crate::continuity::identity::profile::HardwareDescriptor {
        crate::host::device_descriptor::hardware_identity_strings().into()
    }

    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
        crate::platform::net_interfaces::ipv4_interfaces().unwrap_or_default()
    }

    fn network_interfaces(&self) -> Vec<NetworkInterfaceInfo> {
        crate::platform::net_interfaces::network_interfaces().unwrap_or_default()
    }

    fn local_network_identity(&self) -> LocalNetworkIdentity {
        let wifi_mac = self.wifi.local_wifi_info().unwrap_or_default().mac_addr;
        LocalNetworkIdentity {
            bluetooth_mac: self.bluetooth_identity.address(),
            wifi_mac,
            ip: crate::continuity::discovery::lan_ip::preferred_lan_ipv4().unwrap_or_default(),
            ssid: crate::continuity::discovery::lan_ip::preferred_lan_ssid().unwrap_or_default(),
        }
    }

    fn allow_peer_connect(&self, _: &interconnect_core::sdk::PeerIdentity) -> bool {
        !self.state.is_poisoned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_revisions_are_instance_local_and_only_change_for_identity() {
        let root = std::env::temp_dir().join(format!("host-fixture-{}", uuid::Uuid::new_v4()));
        let mut config = AppConfig::load_readonly(&root);
        let a = ApplicationHostAdapter::new(&config, None, Arc::new(interconnect_core::driver_api::wifi_p2p::NoWifiP2pDriver));
        let b = ApplicationHostAdapter::new(&config, None, Arc::new(interconnect_core::driver_api::wifi_p2p::NoWifiP2pDriver));
        let initial = a.snapshot();
        config.device_name = "示例设备".into();
        a.update_config(&config).unwrap();
        assert!(a.snapshot().revision > initial.revision);
        assert_eq!(a.snapshot().identity_revision, initial.identity_revision);
        config.mirror_relay_enabled = !config.mirror_relay_enabled;
        a.update_config(&config).unwrap();
        assert_eq!(a.snapshot().identity_revision, initial.identity_revision);
        config.spoof_as_pad = !config.spoof_as_pad;
        a.update_config(&config).unwrap();
        assert!(a.snapshot().identity_revision > initial.identity_revision);
        a.replace_account(Some("fixture-account-a")).unwrap();
        assert_eq!(a.snapshot().account.unwrap().user_id, "fixture-account-a");
        assert!(b.snapshot().account.is_none());
        assert_eq!(b.snapshot().identity_revision, initial.identity_revision);
        assert_eq!(
            b.snapshot().local_device.capabilities.business_services,
            initial.local_device.capabilities.business_services
        );
    }

    #[test]
    fn poisoned_identity_snapshot_removes_authority_and_rejects_updates() {
        let config = AppConfig::load_readonly(std::path::Path::new("fixture-host"));
        let host = ApplicationHostAdapter::new(&config, None, Arc::new(interconnect_core::driver_api::wifi_p2p::NoWifiP2pDriver));
        host.replace_account(Some("fixture-account")).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = host.state.lock().unwrap();
            panic!("模拟身份更新中断");
        }));
        assert!(result.is_err());
        let snapshot = host.snapshot();
        assert!(snapshot.account.is_none());
        assert!(snapshot.local_device.capabilities.business_services.is_empty());
        assert_eq!(snapshot.identity_revision, u64::MAX);
        assert!(!host.identity_enrolled());
        assert!(host.replace_account(Some("fixture-next")).is_err());
    }
}
