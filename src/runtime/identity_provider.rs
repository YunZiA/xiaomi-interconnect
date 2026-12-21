//! 应用已有身份和凭据供应。读取前后检查代次，旧账号不能借用新账号证书。

use super::host_adapter::ApplicationHostAdapter;
use crate::continuity::{
    identity::{account::ServiceToken, cert_enrol::DeviceIdentity},
    sdk::{host_adapter::{AccountIdentity, HostAdapter}, identity_provider::IdentityProvider},
};
use std::{path::PathBuf, sync::{Arc, Mutex}};

pub(super) struct ApplicationIdentityProvider {
    pub(super) data_dir: PathBuf,
    pub(super) host: Arc<ApplicationHostAdapter>,
    pub(super) credential: Arc<Mutex<Option<ServiceToken>>>,
}

impl ApplicationIdentityProvider {
    fn with_current_account<T>(
        &self,
        account: &AccountIdentity,
        read: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let before = self.host.snapshot();
        anyhow::ensure!(before.account.as_ref() == Some(account), "账号供应上下文已变更");
        let value = read()?;
        let after = self.host.snapshot();
        anyhow::ensure!(
            after.identity_revision == before.identity_revision,
            "读取身份材料时宿主身份代次已变更"
        );
        Ok(value)
    }
}

impl IdentityProvider for ApplicationIdentityProvider {
    fn available_enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<Option<DeviceIdentity>> {
        self.with_current_account(account, || {
            if !self.host.identity_enrolled() { return Ok(None); }
            let path = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(&self.data_dir).identity;
            let identity = match DeviceIdentity::load(&path) {
                Ok(identity) => identity,
                Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            };
            if identity.uid != account.user_id || !identity.is_enrolled() { return Ok(None); }
            Ok(Some(identity))
        })
    }

    fn enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<DeviceIdentity> {
        self.with_current_account(account, || {
            let identity = crate::continuity::identity::bootstrap::load_enrolled_identity(&self.data_dir)?;
            anyhow::ensure!(identity.uid == account.user_id, "已注册证书不属于当前账号");
            Ok(identity)
        })
    }

    fn enrollment_credential(&self, account: &AccountIdentity) -> anyhow::Result<ServiceToken> {
        // 应用在账号更新锁内请求引导凭据；仅设备类型变化不应中止账号引导。
        anyhow::ensure!(self.host.snapshot().account.as_ref() == Some(account), "账号授权上下文已变更");
        let credential = crate::host::lock_policy::lock_required(&self.credential, "账号授权凭据")?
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
        ApplicationIdentityProvider { data_dir: root, host, credential: Arc::new(Mutex::new(Some(credential))) }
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
        let outcome = provider.with_current_account(&account, || {
            provider.host.replace_account(Some("fixture-account-b")).unwrap();
            Ok(())
        });
        assert!(outcome.is_err());
    }
}
