//! 每个额外身份使用独立的 SDK 和只读证书。主身份独占无线电，副身份只监听当前 WLAN。
//! 引擎停止必须在实例表锁外等待。超时的实例保留到下一次清理成功，禁止抢占凭据。

use super::*;
use crate::host::config::AppConfig;
use crate::runtime::{
    device_profile::identity_root, host_adapter::{local_descriptor, ApplicationHostAdapter},
};
use crate::continuity::identity::bootstrap::BootstrapPaths;
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    host_adapter::{HostSnapshot, LocalInterfaceInfo, LocalNetworkIdentity, LocalDeviceDescriptor, AccountIdentity, NetworkInterfaceInfo},
    identity_provider::{DeviceIdentity, IdentityProvider, ServiceToken},
    DriverSet, EngineConfig, HardwareDescriptor, P2pPreference, ServiceRegistry,
};

struct InstanceHost {
    parent: Arc<ApplicationHostAdapter>,
    parent_revision: u64,
    identity: DeviceIdentity,
    snapshot: LatchMutex<HostSnapshot>,
    mode: DeviceMode,
    plan: IdentityPlan,
}

impl InstanceHost {
    fn descriptor(config: &AppConfig, mode: DeviceMode, plan: IdentityPlan, identity: &DeviceIdentity) -> Result<LocalDeviceDescriptor> {
        let mut options = config.clone();
        options.device_mode = mode;
        let short = ShortDeviceId::from_cert_did(&identity.did).context("副身份设备标识无效")?;
        let mut local = local_descriptor(&options, short);
        if mode.is_independent() { local.device_id.clone_from(&identity.did); }
        let suffix = match mode {
            DeviceMode::XiaomiPc => "（小米电脑）",
            DeviceMode::MacBook => "（MacBook）",
            DeviceMode::OtherPc => "（局域网）",
            DeviceMode::XiaomiPad => anyhow::bail!("平板不能作为副身份"),
        };
        while local.device_name.len() + suffix.len() > 64 { local.device_name.pop(); }
        local.device_name.push_str(suffix);
        admission::filter_advertisement(&mut local, config.device_mode, plan,
            config.cross_device_flow_enabled && config.clipboard_sync_enabled);
        Ok(local)
    }

    fn current(&self) -> bool {
        let main = self.parent.snapshot();
        main.identity_revision == self.parent_revision
            && main.account.as_ref().is_some_and(|a| a.user_id == self.identity.uid)
    }
}

impl IdentityProvider for InstanceHost {
    fn enrolled_identity(&self, account: &AccountIdentity) -> Result<DeviceIdentity> {
        ensure!(self.current() && account.user_id == self.identity.uid, "副身份所属账号已变化");
        Ok(self.identity.clone())
    }

    fn enrollment_credential(&self, _: &AccountIdentity) -> Result<ServiceToken> {
        anyhow::bail!("副身份不能自行申请证书")
    }
}

impl HostAdapter for InstanceHost {
    fn snapshot(&self) -> HostSnapshot { self.snapshot.with(|state| state.clone()) }
    fn local_os_type(&self, _: &LocalDeviceDescriptor) -> i32 { self.mode.os_type() }
    fn hardware_descriptor(&self) -> HardwareDescriptor { self.parent.hardware_descriptor() }
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { self.parent.local_interfaces() }
    fn network_interfaces(&self) -> Vec<NetworkInterfaceInfo> { self.parent.network_interfaces() }
    fn local_network_identity(&self) -> LocalNetworkIdentity {
        let mut network = self.parent.local_network_identity();
        network.bluetooth_mac.clear();
        network
    }
    fn allow_peer_connect(&self, peer: &PeerIdentity) -> bool {
        self.current() && peer.short_id != self.parent.snapshot().local_device.local_ble_short_id
            && self.parent.allow_peer_connect(peer)
    }
    fn wlan_only_identity(&self) -> bool { true }
    fn wifi_direct_mode(&self) -> crate::host::device_profile::WifiDirectMode {
        crate::host::device_profile::WifiDirectMode::LanOnly
    }
    fn allow_p2p_upgrade(&self, _: &str, _: bool) -> bool { false }
    fn authorize_p2p_join(&self, _: &str, _: &dyn Fn() -> bool) -> bool { false }
}

pub(super) struct Instance {
    engine: Arc<InterconnectEngine>,
    host: Arc<InstanceHost>,
    stopping: bool,
}

impl IdentityManager {
    /// 启停与订阅操作可能等待引擎回调，只能对释放实例锁后的快照执行。
    pub(in crate::runtime) fn active_engines(&self) -> Vec<Arc<InterconnectEngine>> {
        let engines: Vec<_> = self.instances.with(|all| all.iter().filter(|i| !i.stopping)
            .map(|i| i.engine.clone()).collect());
        engines.into_iter().filter(|engine| engine.stop_token().is_some_and(|s| !s.is_stopped())).collect()
    }

    pub(in crate::runtime) fn engine(&self, mode: DeviceMode) -> Option<Arc<InterconnectEngine>> {
        let engine = self.instances.with(|all| all.iter()
            .find(|i| i.host.mode == mode && !i.stopping).map(|i| i.engine.clone()))?;
        engine.stop_token().is_some_and(|s| !s.is_stopped()).then_some(engine)
    }

    pub(super) fn is_local(&self, id: &str) -> bool {
        let Some(id) = ShortDeviceId::from_hex(id) else { return false };
        self.instances.with(|all| all.iter().any(|i| i.host.snapshot().local_device.local_ble_short_id == id))
    }

    pub(in crate::runtime) fn stop_all(&self) -> Result<()> {
        let pending: Vec<_> = self.instances.with(|all| all.iter_mut().map(|i| {
            i.stopping = true;
            i.engine.clone()
        }).collect());
        for engine in &pending { engine.request_stop(); }
        for engine in pending {
            engine.stop().context("副身份仍在停止，请稍后重试")?;
            self.instances.with(|all| all.retain(|i| !Arc::ptr_eq(&i.engine, &engine)));
        }
        Ok(())
    }

    pub(super) fn refresh_descriptors(&self, config: &AppConfig) -> Result<()> {
        let running: Vec<_> = self.instances.with(|all| all.iter().filter(|i| !i.stopping)
            .map(|i| (i.host.clone(), i.engine.clone())).collect());
        for (host, engine) in running {
            let next = InstanceHost::descriptor(config, host.mode, host.plan, &host.identity)?;
            let changed = host.snapshot.with(|state| {
                if state.local_device == next { return false; }
                state.local_device = next;
                state.revision += 1;
                true
            });
            if changed { engine.notify_host_changed()?; }
        }
        Ok(())
    }
}

impl Runtime {
    pub(in crate::runtime) fn assigned_descriptor(&self, mode: DeviceMode) -> Option<LocalDeviceDescriptor> {
        self.identities.instances.with(|all| all.iter()
            .find(|i| i.host.mode == mode && !i.stopping)
            .map(|i| i.host.snapshot().local_device))
    }

    pub(crate) fn business_device_name(&self, business: Business) -> Option<String> {
        let mode = self.business_mode(business)?;
        if mode == self.device_mode() { return Some(self.device_name()); }
        self.assigned_descriptor(mode).map(|local| local.device_name)
    }

    /// 在新引擎开始监听前订阅不可从快照恢复的业务事件。重用已有引擎时也为新业务线程建立订阅。
    pub(in crate::runtime) fn start_assigned_identities(
        self: &Arc<Self>, mut subscribe: impl FnMut(DeviceMode, &Arc<InterconnectEngine>),
    ) -> Result<()> {
        let plan = self.identity_plan();
        if !self.sdk_host.identity_enrolled() {
            return Ok(());
        }
        let running: Option<Vec<_>> = plan.additional_modes()
            .map(|mode| self.identities.engine(mode).map(|engine| (mode, engine)))
            .collect();
        if let Some(running) = running {
            for (mode, engine) in running {
                subscribe(mode, &engine);
            }
            return Ok(());
        }
        self.lan_receiver.stop()?;
        self.identities.stop_all()?;
        for mode in plan.additional_modes() {
            if let Err(error) = self.start_identity_instance(plan, mode, &mut subscribe) {
                self.identities.stop_all()?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn start_identity_instance(
        self: &Arc<Self>, plan: IdentityPlan, mode: DeviceMode,
        subscribe: &mut impl FnMut(DeviceMode, &Arc<InterconnectEngine>),
    ) -> Result<()> {
        let main = self.sdk_host.snapshot();
        let account = main.account.context("未登录")?;
        let dir = identity_root(&self.config.data_dir, mode, &account.user_id);
        let (_, identity) = BootstrapPaths::for_data_dir(&dir)
            .load_bound_identity(&account.user_id, mode.certificate_type())?;
        let config = self.settings.read()?.clone();
        let local = InstanceHost::descriptor(&config, mode, plan, &identity)?;
        ensure!(local.local_ble_short_id != main.local_device.local_ble_short_id
            && !self.identities.is_local(&local.local_ble_short_id.to_string()), "本机身份短标识冲突");
        self.sdk_host.exclude_local(local.local_ble_short_id);
        let host = Arc::new(InstanceHost {
            parent: self.sdk_host.clone(), parent_revision: main.identity_revision,
            mode, plan, identity,
            snapshot: LatchMutex::new(HostSnapshot {
                revision: 1, identity_revision: 1, local_device: local.clone(), account: Some(account.clone()),
            }),
        });
        let registry = Arc::new(ServiceRegistry::default());
        admission::register(self, &registry, &config, mode)?;
        let mut options = EngineConfig::new(dir);
        options.shutdown_timeout = self.engine.config().shutdown_timeout;
        options.network.discovery_enabled = self.engine.config().network.discovery_enabled;
        options.network.bind_port = 0;
        options.network.p2p_preference = P2pPreference::Never;
        let engine = Arc::new(InterconnectEngine::with_registry(
            options, host.clone(), host.clone(), DriverSet::default(), registry, self.plugin_host.route_policy(),
        )?);
        let owns = |b| plan.owner(config.device_mode, b) == Some(mode);
        if owns(Business::Clipboard) { self.register_secondary_clipboard(&engine)?; }
        if owns(Business::RemoteFile) {
            self.plugin_host.remote_file.set_local_device_id(local.local_ble_short_id.to_string());
        }
        if owns(Business::Notification) {
            // 小米电脑的旧目录不按账号分区。复用它前先核对上次会话，避免载入其他账号的密钥。
            let root = &engine.config().data_dir;
            let uid = &account.user_id;
            if !mode.is_independent()
                && crate::continuity::discovery::endpoint_cache::account_cache_owner(root).as_ref() != Some(uid)
            {
                crate::services::notify_trans::mipush_cloud::clear_account_session(
                    &self.plugin_host.notify_trans.cloud, root);
            }
            crate::continuity::discovery::endpoint_cache::set_account_cache_owner(root, uid)?;
            self.plugin_host.set_notification_id(local.local_ble_short_id.to_string());
            crate::services::notify_trans::topic_handler::register(&engine, self.plugin_host.notify_trans.clone())?;
        }
        if owns(Business::Mirror) {
            self.bind_mirror_identity(&local);
            self.plugin_host.trust_service.update_identity(
                Some(account.user_id.clone()),
                &local.device_id,
                engine.config().data_dir.clone(),
            );
        }
        self.identities.instances.with(|all| all.push(Instance { engine: engine.clone(), host: host.clone(), stopping: false }));
        subscribe(mode, &engine);
        engine.start()?;
        ensure!(host.current() && engine.snapshot().wlan_endpoint.is_some()
            && self.engine.stop_token().is_some_and(|s| !s.is_stopped()), "副身份未能监听");
        self.plugin_host.bind_secondary(&engine);
        if owns(Business::Notification) { self.activate_notification_session(&account.user_id); }
        Ok(())
    }
}
