//! 应用已有身份和凭据供应。读取前后检查代次，旧账号不能借用新账号证书。

use super::host_adapter::ApplicationHostAdapter;
use super::device_profile::snapshot_root;
use crate::host::device_profile::DeviceMode;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::sdk::host_adapter::HostSnapshot;
use crate::continuity::{
    identity::{account::ServiceToken, cert_enrol::DeviceIdentity},
    sdk::{host_adapter::{AccountIdentity, HostAdapter}, identity_provider::IdentityProvider},
};
use crate::host::lock_policy::CriticalMutex;
use std::{path::PathBuf, sync::Arc};

pub(super) struct ApplicationIdentityProvider {
    pub(super) data_dir: PathBuf,
    pub(super) host: Arc<ApplicationHostAdapter>,
    pub(super) credential: Arc<CriticalMutex<Option<ServiceToken>>>,
}

impl ApplicationIdentityProvider {
    fn read_bound_identity(&self, snapshot: &HostSnapshot, account: &AccountIdentity) -> anyhow::Result<DeviceIdentity> {
        let mode = DeviceMode::from_device_type(snapshot.local_device.device_type)
            .ok_or_else(|| anyhow::anyhow!("不支持的设备身份"))?;
        let root = snapshot_root(&self.data_dir, snapshot)?;
        let (profile, identity) = BootstrapPaths::for_data_dir(&root)
            .load_bound_identity(&account.user_id, mode.certificate_type())?;
        anyhow::ensure!(profile.device_id_short_hex() == snapshot.local_device.local_ble_short_id.to_string(),
            "设备档案与当前广播身份不一致");
        if mode == DeviceMode::MacBook {
            anyhow::ensure!(profile.did() == snapshot.local_device.device_id, "MacBook 身份档案已变化");
        }
        Ok(identity)
    }

    fn with_current_account<T>(
        &self,
        account: &AccountIdentity,
        read: impl FnOnce(&HostSnapshot) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let before = self.host.snapshot();
        anyhow::ensure!(before.account.as_ref() == Some(account), "账号供应上下文已变更");
        let value = read(&before)?;
        let after = self.host.snapshot();
        anyhow::ensure!(
            after.identity_revision == before.identity_revision,
            "读取身份材料时宿主身份代次已变更"
        );
        Ok(value)
    }
}

impl IdentityProvider for ApplicationIdentityProvider {
    fn identity_data_dir(&self, root: &std::path::Path, snapshot: &HostSnapshot) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(root == self.data_dir, "认证资料与引擎根目录不一致");
        snapshot_root(root, snapshot)
    }

    fn available_enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<Option<DeviceIdentity>> {
        self.with_current_account(account, |snapshot| {
            if !self.host.identity_enrolled() { return Ok(None); }
            match self.read_bound_identity(snapshot, account) {
                Ok(identity) => Ok(Some(identity)),
                Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
                Err(error) => Err(error),
            }
        })
    }

    fn enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<DeviceIdentity> {
        self.with_current_account(account, |snapshot| self.read_bound_identity(snapshot, account))
    }

    fn enrollment_credential(&self, account: &AccountIdentity) -> anyhow::Result<ServiceToken> {
        let snapshot = self.host.snapshot();
        anyhow::ensure!(snapshot.account.as_ref() == Some(account), "账号授权上下文已变更");
        anyhow::ensure!(DeviceMode::from_device_type(snapshot.local_device.device_type)
            .is_some_and(|mode| mode.certificate_type() == DeviceMode::XiaomiPc.certificate_type()),
            "独立设备身份尚未授权在线签发");
        let credential = self.credential.lock()?
            .as_ref().filter(|token| token.user_id == account.user_id).cloned()
            .ok_or_else(|| anyhow::anyhow!("当前账号没有可用凭据"))?;
        credential.validate_credential()?;
        Ok(credential)
    }
}

impl crate::host::credential_vault::StoredCredential for ServiceToken {
    fn is_valid_credential(&self) -> bool {
        self.has_required_credential_fields()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ApplicationIdentityProvider {
        let root = std::env::temp_dir().join(format!("identity-fixture-{}", uuid::Uuid::new_v4()));
        let config = crate::host::config::AppConfig::load_readonly(&root);
        let host = Arc::new(ApplicationHostAdapter::new(&config, None, Arc::new(interconnect_core::driver_api::wifi_p2p::NoWifiP2pDriver)));
        host.replace_account(Some("fixture-account-a")).unwrap();
        let credential = ServiceToken {
            sid: "miconnect".into(),
            service_token: "fixture-token".into(),
            user_id: "fixture-account-a".into(),
            c_user_id: "fixture-encrypted-uid".into(),
            ssecurity: "fixture-security".into(),
            pass_token: None,
            user_name: None,
        };
        ApplicationIdentityProvider { data_dir: root, host, credential: Arc::new(CriticalMutex::new(Some(credential), "账号授权凭据")) }
    }

    #[test]
    fn only_current_account_can_request_enrolment_credential() {
        let provider = provider();
        let account = provider.host.snapshot().account.unwrap();
        assert!(provider.enrollment_credential(&account).is_ok());
        provider.host.replace_account(Some("fixture-account-b")).unwrap();
        assert!(provider.enrollment_credential(&account).is_err());
        let replacement = provider.host.snapshot().account.unwrap();
        assert!(provider.enrollment_credential(&replacement).is_err());
    }

    #[test]
    fn identity_material_read_across_a_revision_change_is_rejected() {
        let provider = provider();
        let account = provider.host.snapshot().account.unwrap();
        let outcome = provider.with_current_account(&account, |_| {
            provider.host.replace_account(Some("fixture-account-b")).unwrap();
            Ok(())
        });
        assert!(outcome.is_err());
    }
}
