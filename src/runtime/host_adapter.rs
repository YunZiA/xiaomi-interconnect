//! 应用配置向 SDK 一致快照的单向适配，不暴露 Runtime 对象。

use crate::continuity::{
    identity::profile::account_hash_for_uid,
    netbus::peer::ShortDeviceId,
    sdk::host_adapter::*,
};
use crate::host::config::AppConfig;
use crate::host::device_profile::{Business, DeviceMode, IdentityPlan, NetworkAdvancedSettings, WifiDirectMode};
use crate::host::lock_policy::LatchMutex;
use crate::services::file_transfer::FileTransferEngine;
use crate::host::lock_policy::CriticalMutex;
use sha2::{Digest, Sha256};

const PCMANAGER_TRANSFER_SERVICE: &str = "pcmanager:miLyraShareTransfer";
use std::path::PathBuf;
use std::sync::Arc;
use interconnect_core::driver_api::wifi_p2p::{
    AdapterCompatibilityRecord, P2pAction, WifiP2pDriver,
};


fn direct_mode_permits_action(mode: WifiDirectMode, switches_primary_wifi: bool) -> bool {
    match mode {
        WifiDirectMode::LanOnly => false,
        WifiDirectMode::ConcurrentOnly => !switches_primary_wifi,
        WifiDirectMode::AllowSwitch => true,
    }
}

pub(super) struct ApplicationHostAdapter {
    assignment: LatchMutex<Option<IdentityPlan>>,
    // 仅自定义方案按开关收窄电脑的剪贴板声明。读取快照时不能反向获取设置锁。
    advertise_clipboard: std::sync::atomic::AtomicBool,
    local_aliases: LatchMutex<Vec<ShortDeviceId>>,
    state: CriticalMutex<HostSnapshot>,
    // 不读取中毒的身份快照；隔离快照永久撤销账号及能力声明，版本号使旧代次失效。
    quarantined: HostSnapshot,
    enrolled: std::sync::atomic::AtomicBool,
    bluetooth_identity: crate::platform::bluetooth_identity::LocalBluetoothIdentity,
    wifi: Arc<dyn WifiP2pDriver>,
    compatibility_cache_path: PathBuf,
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

pub(super) fn local_descriptor(config: &AppConfig, short_id: ShortDeviceId) -> LocalDeviceDescriptor {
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
            mdns_extensions: if config.device_mode == DeviceMode::OtherPc {
                Vec::new()
            } else {
                super::service_registration::legacy_mdns_extensions()
            },
        },
    }
}

impl ApplicationHostAdapter {
    pub(super) fn new(config: &AppConfig, lyra_id: Option<&str>, wifi: Arc<dyn WifiP2pDriver>) -> Self {
        let mut local_device = local_descriptor(config, pc_short_id(config, lyra_id));
        if config.device_mode.is_independent() {
            Self::unbind_identity(&mut local_device);
        }
        let initial = HostSnapshot { revision: 1, identity_revision: 1, local_device, account: None };
        let mut quarantined = initial.clone();
        quarantined.revision = u64::MAX;
        quarantined.identity_revision = u64::MAX;
        quarantined.local_device.capabilities.business_services.clear();
        quarantined.local_device.capabilities.mdns_extensions.clear();
        Self {
            assignment: Default::default(),
            advertise_clipboard: std::sync::atomic::AtomicBool::new(
                config.cross_device_flow_enabled && config.clipboard_sync_enabled),
            local_aliases: Default::default(),
            enrolled: std::sync::atomic::AtomicBool::new(false),
            state: CriticalMutex::new(initial, "宿主身份快照"),
            quarantined,
            bluetooth_identity: Default::default(),
            wifi,
            compatibility_cache_path: config
                .data_dir
                .join("hardware")
                .join("wifi_compatibility.json"),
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

    pub(super) fn assignment(&self) -> Option<IdentityPlan> {
        self.assignment.with(|p| *p)
    }

    pub(super) fn routing(&self) -> (DeviceMode, Option<IdentityPlan>) {
        let Ok(state) = self.state.lock() else { return (DeviceMode::OtherPc, None) };
        (DeviceMode::from_device_type(state.local_device.device_type).unwrap_or_default(), self.assignment())
    }

    /// SDK 的普通直连策略由入站和出站共用。主身份仅发件时只保留它向手机拨号的完整线路，
    /// 入站则在 WLAN 升级配置和蓝牙交接前按接收归属独立拦截。
    fn permits_transfer_p2p(&self, service: &str, expected: DeviceMode) -> bool {
        let (mode, plan) = self.routing();
        let plan = plan.unwrap_or_default();
        mode == expected && mode != DeviceMode::OtherPc
            && (plan.owner(mode, Business::Receive) == Some(mode)
                || ((service == mode.mishare().target || service == mode.mishare_wlan_send_target())
                    && plan.owner(mode, Business::Send) == Some(mode)))
    }

    pub(super) fn set_assignment(&self, next: Option<IdentityPlan>) -> anyhow::Result<()> {
        let mut state = self.state.lock()?;
        if self.assignment() != next {
            self.assignment.with(|p| *p = next);
            state.identity_revision += 1;
            state.revision += 1;
        }
        Ok(())
    }

    pub(super) fn exclude_local(&self, id: ShortDeviceId) {
        self.local_aliases.with(|ids| {
            if !ids.contains(&id) {
                ids.push(id);
                if ids.len() > 8 { ids.remove(0); }
            }
        });
    }

    /// 身份下线后，旧的 mDNS 记录可能仍在发现缓存中。
    pub(super) fn known_local_id(&self, id: ShortDeviceId) -> bool {
        self.local_aliases.with(|ids| ids.contains(&id))
    }

    pub(super) fn update_config(&self, config: &AppConfig) -> anyhow::Result<()> {
        let mut state = self.state.lock()?;
        let mut next = local_descriptor(config, state.local_device.local_ble_short_id);
        if config.device_mode.is_independent() {
            if next.device_type == state.local_device.device_type {
                next.device_id.clone_from(&state.local_device.device_id);
            } else {
                Self::unbind_identity(&mut next);
            }
        } else if DeviceMode::from_device_type(state.local_device.device_type).is_some_and(DeviceMode::is_independent) {
            // 退出账号后切回电脑时没有证书绑定步骤，仍须恢复电脑原来的发现标识。
            use crate::continuity::identity::{bootstrap::BootstrapPaths, profile::LinuxDeviceProfile};
            let paths = BootstrapPaths::for_data_dir(&config.data_dir);
            let id = LinuxDeviceProfile::load(&paths.profile).ok().map(|p| p.device_id_short_hex());
            next.local_ble_short_id = pc_short_id(config, id.as_deref());
        }
        let clipboard = config.cross_device_flow_enabled && config.clipboard_sync_enabled;
        let clipboard_changed = self.advertise_clipboard.swap(clipboard, std::sync::atomic::Ordering::Relaxed) != clipboard;
        if next == state.local_device && !(clipboard_changed && self.assignment().is_some()) {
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
    fn unbind_identity(device: &mut LocalDeviceDescriptor) {
        device.device_id = uuid::Uuid::new_v4().to_string();
        device.local_ble_short_id = ShortDeviceId::from_bytes(rand::random());
    }

    /// 账号授权上下文更换后，旧快照中的认证代次立即失效。
    pub(super) fn replace_account(&self, user_id: Option<&str>) -> anyhow::Result<()> {
        self.enrolled.store(false, std::sync::atomic::Ordering::Release);
        let mut state = self.state.lock()?;
        if DeviceMode::from_device_type(state.local_device.device_type).is_some_and(DeviceMode::is_independent) {
            Self::unbind_identity(&mut state.local_device);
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
        let mut state = self.state.lock()?;
        if DeviceMode::from_device_type(state.local_device.device_type).is_some_and(DeviceMode::is_independent) {
            state.local_device.device_id = profile.did().to_owned();
        }
        state.local_device.local_ble_short_id = ShortDeviceId::from_hex(&profile.device_id_short_hex())
            .ok_or_else(|| anyhow::anyhow!("设备档案缺少有效短标识"))?;
        self.exclude_local(state.local_device.local_ble_short_id);
        state.revision += 1;
        state.identity_revision += 1;
        self.enrolled.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// 证书引导成功后，已有证书材料及信任密钥可能已换代，旧任务须重新读取。
    pub(super) fn identity_ready(&self, short_id: Option<ShortDeviceId>) -> anyhow::Result<()> {
        let mut state = self.state.lock()?;
        if let Some(short_id) = short_id { state.local_device.local_ble_short_id = short_id; }
        self.exclude_local(state.local_device.local_ble_short_id);
        state.revision += 1;
        state.identity_revision += 1;
        self.enrolled.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub(super) fn identity_enrolled(&self) -> bool {
        !self.state.is_poisoned() && self.enrolled.load(std::sync::atomic::Ordering::Acquire)
    }

    /// 按具体物理动作判断当前 P2P 动作是否会打断本机主 Wi-Fi 连接。
    pub(crate) fn p2p_switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        self.wifi.switches_primary_wifi_for(action)
    }

    /// 兼容旧调用的驱动级切网判定。
    pub(crate) fn p2p_switches_primary_wifi(&self) -> bool {
        self.wifi.switches_primary_wifi()
    }
}

impl HostAdapter for ApplicationHostAdapter {
    fn wlan_only_identity(&self) -> bool {
        self.state.lock().map_or(true, |state| {
            state.local_device.device_type == DeviceMode::OtherPc.device_type()
        })
    }

    fn wifi_direct_mode(&self) -> WifiDirectMode {
        if self.wlan_only_identity() {
            return WifiDirectMode::LanOnly;
        }
        self.transfer
            .as_ref()
            .and_then(|(settings, _)| {
                settings
                    .read()
                    .ok()
                    .map(|config| config.network_direct.wifi_direct_mode(config.device_mode))
            })
            .unwrap_or(WifiDirectMode::ConcurrentOnly)
    }

    fn network_advanced_settings(&self) -> NetworkAdvancedSettings {
        self.transfer
            .as_ref()
            .and_then(|(settings, _)| {
                settings
                    .read()
                    .ok()
                    .map(|config| config.network_direct.network_advanced(config.device_mode))
            })
            .unwrap_or_default()
    }

    fn allow_p2p_upgrade(&self, service: &str, peer_on_lan: bool) -> bool {
        self.allow_p2p_action(service, peer_on_lan, P2pAction::HostAutonomousGo)
            || self.allow_p2p_action(service, peer_on_lan, P2pAction::JoinConcurrentGc)
            || self.allow_p2p_action(service, peer_on_lan, P2pAction::JoinLegacySwitchSta)
    }

    fn allow_explicit_direct_send(&self, service: &str, identity_revision: u64) -> bool {
        let Some((settings, _)) = &self.transfer else { return false };
        let Ok(config) = settings.read() else { return false };
        // 仅授权本身份电脑发往手机的互传线路，投屏、入站和服务别名不能借用。
        config.cross_device_flow_enabled
            && config.device_mode != DeviceMode::OtherPc
            && config.network_direct.wifi_direct_mode(config.device_mode) != WifiDirectMode::LanOnly
            && service == config.device_mode.mishare().target
            && self.state.lock().is_ok_and(|state| {
                state.identity_revision == identity_revision && state.account.is_some()
                    && state.local_device.device_type == config.device_mode.device_type()
                    && self.assignment().unwrap_or_default().owner(config.device_mode, Business::Send)
                        == Some(config.device_mode)
            })
    }

    fn allow_p2p_action(&self, service: &str, peer_on_lan: bool, action: P2pAction) -> bool {
        let switches_primary_wifi = self.p2p_switches_primary_wifi_for(action);
        self.allow_p2p_action_with_impact(service, peer_on_lan, action, switches_primary_wifi)
    }

    fn allow_p2p_action_with_impact(
        &self,
        service: &str,
        peer_on_lan: bool,
        _action: P2pAction,
        switches_primary_wifi: bool,
    ) -> bool {
        use crate::services::mirror::protocol::{
            MIRROR_CAR_CAST_SERVICE_ID, MIRROR_CAST_FULL_SERVICE_NAME, MIRROR_CAST_PACKAGE,
            MIRROR_CAST_SERVICE_ID,
        };
        if matches!(
            service.rsplit(':').next(),
            Some(MIRROR_CAST_SERVICE_ID | MIRROR_CAR_CAST_SERVICE_ID)
        ) {
            // 仅小米电脑身份的规范 cast 线路可按单源直连策略协商 P2P。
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
            let direct_mode = config.network_direct.wifi_direct_mode(config.device_mode);
            let advanced = config.network_direct.network_advanced(config.device_mode);
            // 同网 com.xiaomi.mirror:cast 在 LanOnly 或 prefer_lan_when_concurrent 时拒绝 P2P 升级，
            // 以便回复 52020 并由桌面端触发反向 WLAN (128) 接管。
            return config.cross_device_flow_enabled
                && config.mirror_relay_enabled
                && direct_mode_permits_action(direct_mode, switches_primary_wifi)
                && !(peer_on_lan && advanced.prefer_lan_when_concurrent)
                && local.device_type == config.device_mode.device_type();
        }
        if !is_file_transfer(service) {
            // 仅显式白名单内的投屏与文件互传线路允许按策略协商 P2P 升级；
            // 所有官方辅助线路及未知服务默认拒绝，严守不入组策略。
            return false;
        }
        let Some((settings, _)) = &self.transfer else { return false };
        let Ok(config) = settings.read() else { return false };
        let direct_mode = config.network_direct.wifi_direct_mode(config.device_mode);
        let advanced = config.network_direct.network_advanced(config.device_mode);
        if !config.cross_device_flow_enabled
            || !direct_mode_permits_action(direct_mode, switches_primary_wifi)
            || !self.permits_transfer_p2p(service, config.device_mode)
        {
            return false;
        }
        // 小米电脑互传的手机端协议没有可靠的同网 WLAN 回退，保留原有的无损 P2P 线路。
        // MacBook 使用完整的 com.miui.mishare.connectivity 线路，不命中此兼容分支。
        if service == PCMANAGER_TRANSFER_SERVICE && config.device_mode == DeviceMode::XiaomiPc {
            return true;
        }
        !(peer_on_lan && advanced.prefer_lan_when_concurrent)
    }

    fn authorize_p2p_join(&self, service: &str, active: &dyn Fn() -> bool) -> bool {
        let action = if !self.p2p_switches_primary_wifi_for(P2pAction::HostAutonomousGo) {
            P2pAction::HostAutonomousGo
        } else if !self.p2p_switches_primary_wifi_for(P2pAction::JoinConcurrentGc) {
            P2pAction::JoinConcurrentGc
        } else {
            P2pAction::JoinLegacySwitchSta
        };
        self.authorize_p2p_action(service, action, active)
    }

    fn authorize_p2p_action(
        &self,
        service: &str,
        action: P2pAction,
        active: &dyn Fn() -> bool,
    ) -> bool {
        let switches_primary_wifi = self.p2p_switches_primary_wifi_for(action);
        self.authorize_p2p_action_with_impact(service, action, switches_primary_wifi, active)
    }

    fn authorize_p2p_action_with_impact(
        &self,
        service: &str,
        _action: P2pAction,
        switches_primary_wifi: bool,
        active: &dyn Fn() -> bool,
    ) -> bool {
        use crate::services::mirror::protocol::MIRROR_CAST_FULL_SERVICE_NAME;
        let is_cast = service == MIRROR_CAST_FULL_SERVICE_NAME;
        if !is_cast && !is_file_transfer(service) {
            return false;
        }
        let Some((settings, _transfer)) = &self.transfer else {
            return is_cast && active();
        };
        let revision = self.snapshot().identity_revision;
        let permitted = {
            let Ok(config) = settings.read() else { return false };
            let direct_mode = config.network_direct.wifi_direct_mode(config.device_mode);
            let p2p_allowed = direct_mode_permits_action(direct_mode, switches_primary_wifi);
            if is_cast {
                config.device_mode == DeviceMode::XiaomiPc
                    && config.cross_device_flow_enabled
                    && config.mirror_relay_enabled
                    && p2p_allowed
            } else {
                config.cross_device_flow_enabled && p2p_allowed
                    && self.permits_transfer_p2p(service, config.device_mode)
            }
        };
        if !permitted {
            return false;
        }
        active() && self.snapshot().identity_revision == revision
    }

    fn load_wifi_compatibility_records(&self) -> Vec<AdapterCompatibilityRecord> {
        std::fs::read(&self.compatibility_cache_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_wifi_compatibility_records(&self, records: &[AdapterCompatibilityRecord]) {
        if let Some(parent) = self.compatibility_cache_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(records) {
            if let Err(err) = crate::host::atomic_file::write(&self.compatibility_cache_path, &bytes)
            {
                tracing::warn!(%err, "保存无线网卡兼容性脱敏缓存失败");
            }
        }
    }

    fn local_os_type(&self, device: &LocalDeviceDescriptor) -> i32 {
        DeviceMode::from_device_type(device.device_type).map_or(0, DeviceMode::os_type)
    }

    fn snapshot(&self) -> HostSnapshot {
        match self.state.lock() {
            Ok(state) => {
                let mut snapshot = state.clone();
                if let Some(plan) = self.assignment() {
                    let primary = DeviceMode::from_device_type(snapshot.local_device.device_type).unwrap_or_default();
                    super::identities::filter_advertisement(&mut snapshot.local_device, primary, plan,
                        self.advertise_clipboard.load(std::sync::atomic::Ordering::Relaxed));
                }
                snapshot
            }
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
        let wifi_mac = self.wifi.passive_wifi_info().unwrap_or_default().mac_addr;
        LocalNetworkIdentity {
            bluetooth_mac: if self.wlan_only_identity() { String::new() } else { self.bluetooth_identity.address() },
            wifi_mac,
            ip: crate::continuity::discovery::lan_ip::preferred_lan_ipv4().unwrap_or_default(),
            ssid: crate::continuity::discovery::lan_ip::preferred_lan_ssid().unwrap_or_default(),
        }
    }

    fn allow_peer_connect(&self, peer: &interconnect_core::sdk::PeerIdentity) -> bool {
        !self.state.is_poisoned() && !self.known_local_id(peer.short_id)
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
