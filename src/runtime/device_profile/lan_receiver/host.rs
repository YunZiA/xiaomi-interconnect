//! 局域网副身份只有只读证书供应和当前网卡信息，不持有账号令牌或主引擎的业务注册表。

use super::{AccountIdentity, BootstrapPaths, HostAdapter, Runtime, ShortDeviceId, DEVICE_TYPE};
use crate::{host::device_profile::WifiDirectMode, runtime::host_adapter::ApplicationHostAdapter};
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    host_adapter::{HostSnapshot, LocalCapabilities, LocalDeviceDescriptor, LocalInterfaceInfo, LocalNetworkIdentity, NetworkInterfaceInfo},
    identity_provider::{DeviceIdentity, IdentityProvider, ServiceToken},
    BusinessServiceInfo, HardwareDescriptor, PeerIdentity,
};
use std::{path::Path, sync::Arc};

pub(super) struct ReceiverHost {
    snapshot: HostSnapshot,
    identity: DeviceIdentity,
    primary: Arc<ApplicationHostAdapter>,
    primary_id: ShortDeviceId,
}

impl ReceiverHost {
    pub(super) fn load(runtime: &Runtime, dir: &Path, account: &AccountIdentity) -> Result<Self> {
        let (profile, identity) = BootstrapPaths::for_data_dir(dir).load_bound_identity(&account.user_id, DEVICE_TYPE)?;
        let id = ShortDeviceId::from_cert_did(&identity.did).context("接收档案标识无效")?;
        let primary = runtime.sdk_host.snapshot();
        let primary_id = primary.local_device.local_ble_short_id;
        ensure!(primary.account.as_ref() == Some(account) && id != primary_id, "账号已变化或接收档案与电脑冲突");
        let mut name = runtime.device_name();
        const SUFFIX: &str = "（局域网）";
        while name.len() + SUFFIX.len() > 64 { name.pop(); }
        name.push_str(SUFFIX);
        let local_device = LocalDeviceDescriptor {
            device_id: profile.did().into(),
            device_name: name,
            device_type: DEVICE_TYPE,
            local_ble_short_id: id,
            model_name: primary.local_device.model_name,
            capabilities: LocalCapabilities {
                // 发现项与可接入的两个 Transfer 服务名分开，避免沿用电脑的 P2P 能力缓存。
                business_services: vec![BusinessServiceInfo {
                    package_name: "com.miui.mishare.connectivity".into(),
                    service_name: "miLyraShare".into(),
                    flag: 1,
                    ..Default::default()
                }],
                mdns_extensions: Vec::new(),
            },
        };
        Ok(Self {
            snapshot: HostSnapshot { revision: 1, identity_revision: 1, local_device, account: Some(account.clone()) },
            identity, primary: runtime.sdk_host.clone(), primary_id,
        })
    }
}

impl IdentityProvider for ReceiverHost {
    fn enrolled_identity(&self, account: &AccountIdentity) -> Result<DeviceIdentity> {
        ensure!(self.primary.snapshot().account.as_ref() == Some(account) && self.identity.uid == account.user_id,
            "局域网接收所属账号已变化");
        Ok(self.identity.clone())
    }

    fn enrollment_credential(&self, _: &AccountIdentity) -> Result<ServiceToken> {
        anyhow::bail!("接收引擎不得申请或续签证书")
    }
}

impl HostAdapter for ReceiverHost {
    fn snapshot(&self) -> HostSnapshot { self.snapshot.clone() }
    fn hardware_descriptor(&self) -> HardwareDescriptor { self.primary.hardware_descriptor() }
    fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> { self.primary.local_interfaces() }
    fn network_interfaces(&self) -> Vec<NetworkInterfaceInfo> { self.primary.network_interfaces() }
    fn local_network_identity(&self) -> LocalNetworkIdentity {
        let mut network = self.primary.local_network_identity();
        network.bluetooth_mac.clear();
        network
    }
    fn allow_peer_connect(&self, peer: &PeerIdentity) -> bool {
        peer.short_id != self.primary_id && peer.short_id != self.snapshot.local_device.local_ble_short_id
            && self.primary.snapshot().account == self.snapshot.account
    }
    fn wifi_direct_mode(&self) -> WifiDirectMode { WifiDirectMode::LanOnly }
    fn allow_p2p_upgrade(&self, _: &str, _: bool) -> bool { false }
    fn authorize_p2p_join(&self, _: &str, _: &dyn Fn() -> bool) -> bool { false }
}
