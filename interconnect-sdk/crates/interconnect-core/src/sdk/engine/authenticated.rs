//! 运行代次共享的本机认证身份、可信存储与发布属性；与任何单独的硬件介质解耦。

use super::{EngineInner, HostSnapshot};
use crate::{
    domain::peer::ShortDeviceId,
    driver_api::StopToken,
    identity::{bootstrap::BootstrapPaths, cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile},
    session::identity::{build_local_trusted_device_info, current_device_info_state_version, IdentityStores},
    util::lock_policy::CriticalMutex,
    wire::sync_frame::TrustedDeviceInfoFrame,
};
use anyhow::{ensure, Result};
use std::sync::Arc;

pub(super) struct AuthenticatedGeneration {
    pub(super) identity: DeviceIdentity,
    pub(super) profile: LinuxDeviceProfile,
    pub(super) paths: BootstrapPaths,
    adv_key: [u8; 32],
    pub(super) published: CriticalMutex<(String, TrustedDeviceInfoFrame)>,
    pub(super) stores: CriticalMutex<IdentityStores>,
}

impl AuthenticatedGeneration {
    pub(super) fn is_usable(&self) -> bool {
        !self.stores.is_poisoned() && !self.published.is_poisoned()
    }

    pub(super) fn advertising_key(&self) -> Option<&[u8; 32]> {
        self.is_usable().then_some(&self.adv_key)
    }

    pub(super) fn prepare(inner: &EngineInner, snapshot: &HostSnapshot, stop: &StopToken) -> Result<Option<Arc<Self>>> {
        if !inner.owns_native_authentication() { return Ok(None); }
        let Some(account) = snapshot.account.as_ref() else { return Ok(None); };
        ensure!(account.account_hash == crate::identity::profile::account_hash_for_uid(&account.user_id), "宿主账号哈希与当前账号不一致");
        let Some(identity) = inner.identity.available_enrolled_identity(account)? else { return Ok(None); };
        ensure!(identity.uid == account.user_id, "身份供应者返回了其他账号的证书");
        let root = inner.identity.identity_data_dir(&inner.config.data_dir, snapshot)?;
        let paths = BootstrapPaths::for_data_dir(&root);
        let profile = LinuxDeviceProfile::load(&paths.profile)?;
        ensure!(identity.did == profile.device_id_hash_base64(), "本机身份与实例数据目录不一致");
        ensure!(ShortDeviceId::from_hex(&profile.device_id_short_hex()) == Some(snapshot.local_device.local_ble_short_id), "宿主 BLE 短标识与实例证书身份不一致");
        let stores = IdentityStores::load_for_generation(paths.clone(), &identity, stop.clone())?;
        let adv_key = *stores.adv_keys.local_key();
        let mut info = build_local_trusted_device_info(inner.host.as_ref(), snapshot, &profile, &identity, &adv_key)?;
        // WLAN 未绑定前不能向 BLE 或其他介质声明可用的监听端口。
        info.kcp_port = 0;
        let device_name = info.device_name.clone();
        stop.check()?;
        Ok(Some(Arc::new(Self {
            identity,
            profile,
            paths,
            adv_key,
            published: CriticalMutex::new((device_name, info), "运行代次身份属性"),
            stores: CriticalMutex::new(stores, "运行代次可信存储"),
        })))
    }

    pub(super) fn build_info(&self, inner: &EngineInner, snapshot: &HostSnapshot, port: Option<u16>) -> Result<TrustedDeviceInfoFrame> {
        let mut info = build_local_trusted_device_info(inner.host.as_ref(), snapshot, &self.profile, &self.identity, &self.adv_key)?;
        info.kcp_port = port.map_or(0, u32::from);
        Ok(info)
    }

    pub(super) fn publish_info(&self, info: TrustedDeviceInfoFrame, stop: &StopToken) -> Result<()> {
        let mut published = self.published.lock()?;
        stop.check()?;
        *published = (info.device_name.clone(), info);
        Ok(())
    }

    pub(super) fn refresh_version(&self, stop: &StopToken) -> Result<()> {
        let mut published = self.published.lock()?;
        stop.check()?;
        let version = current_device_info_state_version();
        published.1.state_version = version;
        published.1.mdns_online_code = version;
        published.1.online_codes.values_mut().for_each(|code| *code = version);
        Ok(())
    }
}
