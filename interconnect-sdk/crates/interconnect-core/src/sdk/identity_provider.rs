//! 宿主供应已部署的证书和合法账号凭据，线路认证仍由协议内核完成。

use super::host_adapter::AccountIdentity;
pub use crate::identity::{account::ServiceToken, cert_enrol::DeviceIdentity};

/// 宿主凭据与已签发设备身份的供应契约。
pub trait IdentityProvider: Send + Sync + 'static {
    /// 启动时按同一宿主快照解析认证目录。运行中的所有介质固定使用该目录，直到代次结束。
    fn identity_data_dir(
        &self,
        root: &std::path::Path,
        _snapshot: &super::host_adapter::HostSnapshot,
    ) -> anyhow::Result<std::path::PathBuf> {
        Ok(root.to_owned())
    }

    /// 获取指定账号已签发并落盘的设备证书身份；返回的证书 `uid` 必须与入参账号一致。
    fn enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<DeviceIdentity>;
    /// 未完成登记时显式返回 `None`，引擎仅运行发现角色。
    /// 证书损坏、存储读取失败等实际错误不能被隐式当作已就绪身份。
    fn available_enrolled_identity(&self, account: &AccountIdentity) -> anyhow::Result<Option<DeviceIdentity>> {
        self.enrolled_identity(account).map(Some)
    }
    /// 获取用于向云端注册设备证书的账号服务令牌。
    fn enrollment_credential(&self, account: &AccountIdentity) -> anyhow::Result<ServiceToken>;
}
