//! 应用配置向 SDK 一致快照的单向适配，不暴露 Runtime 对象。

use crate::continuity::{
    identity::profile::account_hash_for_uid,
    netbus::peer::ShortDeviceId,
    sdk::host_adapter::*,
};
use crate::host::config::AppConfig;
use crate::host::device_profile::{
    permits_p2p_for_path, requires_network_switch_confirmation, DeviceMode, TransferPreferences,
};
use crate::services::file_transfer::FileTransferEngine;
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
    transfer: Option<(Arc<super::configuration::Configuration>, std::sync::Weak<FileTransferEngine>)>,
}

fn is_file_transfer(service: &str) -> bool {
    use crate::continuity::netbus::service::{supported_logical_service, SupportedLogicalService::*};
    matches!(supported_logical_service(service), Some(MiShare | CrossFileShare))
}

fn pc_short_id(config: &AppConfig, lyra_id: Option<&str>) -> ShortDeviceId {
    lyra_id.and_then(ShortDeviceId::from_hex).unwrap_or_else(|| {
        let digest = Sha256::digest(lyra_id.unwrap_or(&config.device_id).as_bytes());
        ShortDeviceId::from_bytes([digest[0], digest[1], digest[2], digest[3]])
    })
}

fn local_descriptor(config: &AppConfig, short_id: ShortDeviceId) -> LocalDeviceDescriptor {
    LocalDeviceDescriptor {
        device_id: config.device_id.clone(),
        device_name: config.device_name.clone(),
        device_type: config.device_mode.device_type(),
        local_ble_short_id: short_id,
        model_name: match config.device_mode {
            DeviceMode::MacBook => "MacBook",
            _ => crate::paths::default_device_name(),
        }.into(),
        capabilities: LocalCapabilities {
            business_services: super::service_registration::business_services(config),
            mdns_extensions: super::service_registration::legacy_mdns_extensions(),
        },
    }
}

impl ApplicationHostAdapter {
    pub(super) fn new(config: &AppConfig, lyra_id: Option<&str>, wifi: Arc<dyn WifiP2pDriver>) -> Self {
        let mut local_device = local_descriptor(config, pc_short_id(config, lyra_id));
        if config.device_mode == DeviceMode::MacBook {
            Self::unbind_macbook(&mut local_device);
        }
        let initial = HostSnapshot { revision: 1, identity_revision: 1, local_device, account: None };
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
            transfer: None,
        }
    }

    pub(super) fn with_transfer(
        mut self,
        settings: Arc<super::configuration::Configuration>,
        transfer: &Arc<FileTransferEngine>,
    ) -> Self {
        self.transfer = Some((settings, Arc::downgrade(transfer)));
        self
    }

    pub(super) fn update_config(&self, config: &AppConfig) -> anyhow::Result<()> {
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        let mut next = local_descriptor(config, state.local_device.local_ble_short_id);
        if config.device_mode == DeviceMode::MacBook {
            if next.device_type == state.local_device.device_type {
                next.device_id.clone_from(&state.local_device.device_id);
            } else {
                Self::unbind_macbook(&mut next);
            }
        } else if state.local_device.device_type == DeviceMode::MacBook.device_type() {
            // 退出账号后切回电脑时没有证书绑定步骤，仍须恢复电脑原来的发现标识。
            use crate::continuity::identity::{bootstrap::BootstrapPaths, profile::LinuxDeviceProfile};
            let paths = BootstrapPaths::for_data_dir(&config.data_dir);
            let id = LinuxDeviceProfile::load(&paths.profile).ok().map(|p| p.device_id_short_hex());
            next.local_ble_short_id = pc_short_id(config, id.as_deref());
        }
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

    /// 无绑定时只使用当前进程的临时标识，禁止沿用电脑或其他账号的身份。
    fn unbind_macbook(device: &mut LocalDeviceDescriptor) {
        device.device_id = uuid::Uuid::new_v4().to_string();
        device.local_ble_short_id = ShortDeviceId::from_bytes(rand::random());
    }

    /// 账号授权上下文更换后，旧快照中的认证代次立即失效。
    pub(super) fn replace_account(&self, user_id: Option<&str>) -> anyhow::Result<()> {
        self.enrolled.store(false, std::sync::atomic::Ordering::Release);
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        if state.local_device.device_type == DeviceMode::MacBook.device_type() {
            Self::unbind_macbook(&mut state.local_device);
        }
        state.account = user_id.map(|uid| AccountIdentity {
            user_id: uid.to_owned(),
            account_hash: account_hash_for_uid(uid),
        });
        state.revision += 1;
        state.identity_revision += 1;
        Ok(())
    }

    pub(super) fn bind_profile(&self, profile: &crate::continuity::identity::profile::LinuxDeviceProfile) -> anyhow::Result<()> {
        let mut state = lock_required(&self.state, "宿主身份快照")?;
        if state.local_device.device_type == DeviceMode::MacBook.device_type() {
            state.local_device.device_id = profile.did().to_owned();
        }
        state.local_device.local_ble_short_id = ShortDeviceId::from_hex(&profile.device_id_short_hex())
            .ok_or_else(|| anyhow::anyhow!("设备档案缺少有效短标识"))?;
        state.revision += 1;
        state.identity_revision += 1;
        self.enrolled.store(true, std::sync::atomic::Ordering::Release);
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

    /// 判断当前 P2P 升级是否会打断本机主 Wi-Fi 连接。
    /// 支持独立虚拟网卡 Autonomous GO 或无线接口未连接时返回 `false`；
    /// 已连接且需切网或无法探测状态时按保守策略视为会切换主 Wi-Fi。
    pub(crate) fn p2p_switches_primary_wifi(&self) -> bool {
        self.wifi.switches_primary_wifi()
    }
}

impl HostAdapter for ApplicationHostAdapter {
    fn allow_p2p_upgrade(&self, service: &str, peer_on_lan: bool) -> bool {
        use crate::services::mirror::protocol::{
            MIRROR_CAR_CAST_SERVICE_ID, MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE,
            MIRROR_CAST_SERVICE_ID,
        };
        let switches_primary_wifi = self.p2p_switches_primary_wifi();
        if matches!(
            service.rsplit(':').next(),
            Some(MIRROR_CAST_SERVICE_ID | MIRROR_CAR_CAST_SERVICE_ID)
        ) {
            // 投屏与文件互传共用同一份网络与切网偏好；仅小米电脑身份的规范 cast 线路可按策略协商 P2P。
            let local = self.snapshot().local_device;
            let advertised = service == MIRROR_CAST_FULL_SERVICE_NAME
                && local.device_type == DeviceMode::XiaomiPc.device_type()
                && local.capabilities.business_services.iter().any(|entry| {
                    entry.package_name == MIRROR_CAST_PACKAGE
                        && entry.service_name == MIRROR_CAST_SERVICE_ID
                });
            if !advertised {
                return false;
            }
            let Some((settings, _)) = &self.transfer else {
                return !peer_on_lan;
            };
            let Ok(config) = settings.read() else { return false };
            let preferences = config.transfer_settings.get(config.device_mode);
            return config.cross_device_flow_enabled
                && config.mirror_relay_enabled
                && permits_p2p_for_path(preferences, switches_primary_wifi)
                && !(peer_on_lan && preferences.prefer_lan)
                && local.device_type == config.device_mode.device_type();
        }
        if !is_file_transfer(service) {
            // 仅显式白名单内的投屏与文件互传线路允许按策略协商 P2P 升级；
            // 所有官方辅助线路及未知服务默认拒绝，严守不入组策略。
            return false;
        }
        let Some((settings, _)) = &self.transfer else { return false };
        let Ok(config) = settings.read() else { return false };
        let preferences = config.transfer_settings.get(config.device_mode);
        config.cross_device_flow_enabled
            && permits_p2p_for_path(preferences, switches_primary_wifi)
            && !(peer_on_lan && preferences.prefer_lan)
            && self.snapshot().local_device.device_type == config.device_mode.device_type()
    }

    fn allow_p2p_client_join(&self) -> bool {
        use interconnect_core::driver_api::wifi_p2p::WifiConnectionState;
        // Windows 虚拟建组失败后会走物理网卡入组，此时不能沿用建组时的免切网判断。
        let Some((settings, _)) = &self.transfer else { return true };
        let protected = {
            let Ok(config) = settings.read() else { return false };
            config.transfer_settings.get(config.device_mode).prevent_wifi_switch
        };
        !protected || !self.wifi.capabilities().host_autonomous_go || self.wifi.local_wifi_info()
            .is_some_and(|info| info.state == WifiConnectionState::Disconnected)
    }

    fn authorize_p2p_join(&self, service: &str, active: &dyn Fn() -> bool) -> bool {
        use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
        let is_cast = service == MIRROR_CAST_FULL_SERVICE_NAME;
        if !is_cast && !is_file_transfer(service) {
            return false;
        }
        let Some((settings, transfer)) = &self.transfer else {
            return is_cast && active();
        };
        let revision = self.snapshot().identity_revision;
        let switches_primary_wifi = self.p2p_switches_primary_wifi();
        let (permitted, needs_prompt) = {
            let Ok(config) = settings.read() else { return false };
            let explicit = config.transfer_settings.explicit(config.device_mode);
            let preferences =
                explicit.unwrap_or_else(|| TransferPreferences::defaults(config.device_mode));
            let p2p_allowed = permits_p2p_for_path(preferences, switches_primary_wifi);
            let allowed = if is_cast {
                config.device_mode == DeviceMode::XiaomiPc
                    && config.cross_device_flow_enabled
                    && config.mirror_relay_enabled
                    && p2p_allowed
            } else {
                config.cross_device_flow_enabled && p2p_allowed
            };
            let prompt = requires_network_switch_confirmation(
                config.device_mode,
                explicit,
                switches_primary_wifi,
            );
            (allowed, prompt)
        };
        if !permitted {
            return false;
        }
        let current = || active() && self.snapshot().identity_revision == revision;
        if !needs_prompt {
            return current();
        }
        transfer.upgrade().is_some_and(|engine| engine.confirm_network_switch(current))
    }

    fn local_os_type(&self, device: &LocalDeviceDescriptor) -> i32 {
        DeviceMode::from_device_type(device.device_type).map_or(0, DeviceMode::os_type)
    }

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
        config.device_mode = DeviceMode::XiaomiPad;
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

    #[test]
    fn p2p_upgrade_and_join_reject_auxiliary_and_unknown_services() {
        let root = std::env::temp_dir().join(format!("host-p2p-gate-{}", uuid::Uuid::new_v4()));
        let config = AppConfig::load_readonly(&root);
        let host = ApplicationHostAdapter::new(
            &config,
            None,
            Arc::new(interconnect_core::driver_api::wifi_p2p::NoWifiP2pDriver),
        );
        for service in crate::services::OFFICIAL_AUXILIARY_SERVICES
            .iter()
            .copied()
            .chain(["fixture.pkg:unknownService", "unknownService"])
        {
            assert!(
                !host.allow_p2p_upgrade(service, true),
                "{service} 同网不得允许 P2P 升级"
            );
            assert!(
                !host.allow_p2p_upgrade(service, false),
                "{service} 异网亦不得允许 P2P 升级"
            );
            assert!(
                !host.authorize_p2p_join(service, &|| true),
                "{service} 不得获准 P2P 入组"
            );
        }
    }
}
