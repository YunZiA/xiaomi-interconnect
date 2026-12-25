//! 小米互联身份引导：从宿主提供的描述与授权上下文构造账号身份。
//!
//! 本模块将已明确的协议环节串接为一条保守的引导流程：
//! 1. 创建稳定的 Linux 设备档案；
//! 2. 为已登录账号派生兼容小米的身份哈希；
//! 3. 加载或生成绑定账号的 P-256 设备密钥；
//! 4. 按需申请小米二级/三级证书。
//!
//! 此流程刻意暂不调用 `updateDevice`：云端 `deviceInfo` 载荷由原生 Lyra 身份层生成且安全敏感，
//! 推送猜测的 JSON 对象会污染设备记录。

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::{account::ServiceToken, cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile};
#[cfg(feature = "account-enrol")]
use super::{
    account::refresh_token,
    bootstrap_epoch::BootstrapTicket,
    cert_enrol::{IdmCertClient, XIAOMI_DEVICE_TYPE_PC},
    idm_http::{is_refreshable_auth_error, PassportAuth},
    profile::HardwareDescriptor,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootstrapStage {
    LoadingLocalIdentity,
    EnrollingCertificate,
    RefreshingCredential,
}

#[derive(Clone)]
pub struct BootstrapResult {
    pub certificate_enrolled: bool,
    /// 由已申请证书的小米账号派生的 mDNS 发现预过滤哈希；绝不作为认证依据。
    pub account_hash: [u8; 2],
    /// 遇到 401 鉴权失败后刷新得到的替代 miconnect 凭据；绝不序列化到日志或经 FFI 暴露。
    pub refreshed_credential: Option<ServiceToken>,
}

#[derive(Clone)]
pub struct BootstrapPaths {
    pub directory: PathBuf,
    pub profile: PathBuf,
    pub identity: PathBuf,
    pub trusted_peers: PathBuf,
    pub adv_keys: PathBuf,
    pub d2d_keys: PathBuf,
}

impl BootstrapPaths {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let directory = data_dir.join("xiaomi");
        Self {
            profile: directory.join("linux-device-profile.json"),
            identity: directory.join("device-identity.json"),
            trusted_peers: directory.join("trusted-peers.json"),
            adv_keys: directory.join("adv-keys.json"),
            d2d_keys: directory.join("d2d-keys.json"),
            directory,
        }
    }

    /// 仅加载已有资料并核对证书链、有效期、账号、类型和档案。缺失或不匹配时禁止静默迁移或申请。
    pub fn load_bound_identity(
        &self,
        uid: &str,
        certificate_type: u32,
    ) -> anyhow::Result<(LinuxDeviceProfile, DeviceIdentity)> {
        let profile = LinuxDeviceProfile::load(&self.profile)?;
        let identity = DeviceIdentity::load(&self.identity).context("读取设备身份")?;
        anyhow::ensure!(identity.uid == uid, "设备身份与当前账号不匹配");
        anyhow::ensure!(identity.device_type == certificate_type, "设备证书类型不匹配");
        anyhow::ensure!(identity.did == profile.device_id_hash_base64(), "设备证书与档案不匹配");
        identity.verified_enrolled_material()?;
        Ok((profile, identity))
    }
}

/// 为本地 Linux 参与方执行小米 IDM 证书申请引导。
///
/// `progress` 仅接收粗粒度、不含秘密信息的阶段枚举；调用方绝不可记录账号标识、
/// Cookie、证书、云端载荷或私钥。
#[cfg(feature = "account-enrol")]
pub async fn bootstrap_account<F>(
    token: &ServiceToken,
    data_dir: &Path,
    device_name: &str,
    descriptor: &HardwareDescriptor,
    ticket: &BootstrapTicket,
    progress: F,
) -> anyhow::Result<BootstrapResult>
where
    F: FnMut(BootstrapStage),
{
    bootstrap_account_for_device(token, data_dir, device_name, descriptor,
        XIAOMI_DEVICE_TYPE_PC, ticket, progress).await
}

/// 在线引导入口。宿主须已取得签发授权，并为不同证书类型指定互不重叠的实例目录。
#[cfg(feature = "account-enrol")]
pub async fn bootstrap_account_for_device<F>(
    token: &ServiceToken,
    data_dir: &Path,
    device_name: &str,
    descriptor: &HardwareDescriptor,
    certificate_type: u32,
    ticket: &BootstrapTicket,
    mut progress: F,
) -> anyhow::Result<BootstrapResult>
where
    F: FnMut(BootstrapStage),
{
    validate_token(token)?;
    validate_device_name(device_name)?;
    anyhow::ensure!(certificate_type != 0, "缺少证书设备类型");

    let paths = BootstrapPaths::for_data_dir(data_dir);
    progress(BootstrapStage::LoadingLocalIdentity);
    let mut identity = ticket.persist(|| {
        create_private_directory(&paths.directory)?;
        remove_legacy_cloud_device_cache(&paths.directory)?;
        let profile = LinuxDeviceProfile::load_or_create(&paths.profile, descriptor)
            .context("prepare Linux Xiaomi device profile")?;
        let certificate_did = profile.device_id_hash_base64();
        load_or_create_account_identity(&paths.identity, &token.user_id, &certificate_did, certificate_type)
            .context("prepare Xiaomi certificate identity")
    })?;
    let mut active_token = token.clone();
    let mut refreshed_credential = None;

    let now_epoch_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    if !identity.is_valid_for_enrolment_reuse(now_epoch_secs) {
        progress(BootstrapStage::EnrollingCertificate);
        if let Err(error) = enroll_certificate(&active_token, &mut identity).await {
            if !is_refreshable_auth_error(&error) {
                return Err(error).context("enrol Xiaomi device certificate");
            }

            progress(BootstrapStage::RefreshingCredential);
            active_token = refresh_token(&active_token).await.context(
                "refresh Xiaomi miconnect credential after certificate authentication failure",
            )?;
            validate_token(&active_token).context("validate refreshed Xiaomi credential")?;
            refreshed_credential = Some(active_token.clone());

            progress(BootstrapStage::EnrollingCertificate);
            enroll_certificate(&active_token, &mut identity)
                .await
                .context("enrol Xiaomi device certificate after credential refresh")?;
        }

        // 仅在两级证书请求均成功后提交证书链；私钥在请求前已落盘，
        // 因此重试时会继续沿用同一 CSR 身份。
        ticket.persist(|| identity.save(&paths.identity)
            .context("persist enrolled Xiaomi identity"))?;
    }

    Ok(BootstrapResult {
        certificate_enrolled: identity.is_enrolled(),
        account_hash: crate::identity::profile::account_hash_for_uid(&identity.uid),
        refreshed_credential,
    })
}

#[cfg(feature = "account-enrol")]
async fn enroll_certificate(
    token: &ServiceToken,
    identity: &mut DeviceIdentity,
) -> anyhow::Result<()> {
    let certificate_client = IdmCertClient::online(PassportAuth::from_token(token))?;
    certificate_client.enroll(identity).await
}

/// 为传输层加载本地已申请的密钥与证书材料。
pub fn load_enrolled_identity(data_dir: &Path) -> anyhow::Result<DeviceIdentity> {
    let path = BootstrapPaths::for_data_dir(data_dir).identity;
    let identity = DeviceIdentity::load(&path).context("load Xiaomi device identity")?;
    if !identity.is_enrolled() {
        bail!("Xiaomi device identity is not enrolled")
    }
    Ok(identity)
}

#[cfg(feature = "account-enrol")]
fn load_or_create_account_identity(
    path: &Path,
    uid: &str,
    did: &str,
    certificate_type: u32,
) -> anyhow::Result<DeviceIdentity> {
    match std::fs::metadata(path) {
        Ok(_) => {
            let mut identity = DeviceIdentity::load_for_subject_migration(path)?;
            anyhow::ensure!(identity.device_type == certificate_type, "拒绝覆盖其他类型的设备身份");
            if certificate_type != XIAOMI_DEVICE_TYPE_PC {
                anyhow::ensure!(identity.uid == uid && identity.did == did, "拒绝覆盖其他账号或档案的独立身份");
                anyhow::ensure!(!identity.is_enrolled(), "已签发的独立身份只允许通过只读入口加载");
                return Ok(identity);
            }
            if identity.uid == uid
                && identity.did == did
            {
                if identity.migrate_certificate_subject()? {
                    identity
                        .save(path)
                        .context("persist migrated Xiaomi certificate identity")?;
                }
                return Ok(identity);
            }
            // 小米证书绑定到 UID + DID + 设备类型。当账号或档案变更时，
            // 重新生成密钥对，避免跨主体复用旧身份。
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect Xiaomi identity file"),
    }

    let identity = DeviceIdentity::generate(uid, did, certificate_type)?;
    identity
        .save(path)
        .context("persist Xiaomi device private key")?;
    Ok(identity)
}

#[cfg(feature = "account-enrol")]
fn validate_token(token: &ServiceToken) -> anyhow::Result<()> {
    token.validate_credential()
}

#[cfg(feature = "account-enrol")]
fn validate_device_name(device_name: &str) -> anyhow::Result<()> {
    if device_name.trim().is_empty()
        || device_name.len() > 256
        || device_name.chars().any(char::is_control)
    {
        bail!("invalid Xiaomi device name")
    }
    Ok(())
}

#[cfg(feature = "account-enrol")]
fn create_private_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).context("create Xiaomi identity directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .context("protect Xiaomi identity directory")?;
    }
    Ok(())
}

/// 此前仅为了构建本地 mDNS 索引而保留云端设备记录；
/// 现发现阶段直接使用广播携带的账号哈希，因此在下次身份引导时清理该过期缓存。
#[cfg(feature = "account-enrol")]
fn remove_legacy_cloud_device_cache(directory: &Path) -> anyhow::Result<()> {
    let path = directory.join("cloud-devices.json");
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("remove obsolete Xiaomi cloud-device cache"),
    }
}

