//! 持久化设备身份档案与小米线路身份哈希。
//!
//! 小米的 Android 实现将稳定设备标识与四段硬件字符串拼接后计算 SHA-256，
//! 再编码为无填充 URL-safe Base64；已登录账号仅将该硬件哈希的首字节替换为账号哈希的首个 ASCII 字节。
//! 所得字节串仅作发现提示，而非认证凭据。
//!
//! Linux 不伪装成 Android 产品：本端生成一个归应用所有的随机设备 ID，
//! 仅在首次创建时与稳定的 Linux/DMI 描述拼接并持久化为 `hardware_data`。
//! 持久化输入至关重要，可防止 BIOS 升级或 DMI 字段变动静默产生新的小米设备身份。

use anyhow::{bail, Context};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

const PROFILE_VERSION: u32 = 1;
const MAX_IDENTITY_COMPONENT_LEN: usize = 256;

/// 对应 Android `Build.HARDWARE`、`BRAND`、`PRODUCT`、`MODEL` 位置使用的稳定源字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxHardwareDescriptor {
    pub hardware: String,
    pub brand: String,
    pub product: String,
    pub model: String,
}

impl LinuxHardwareDescriptor {
    fn normalized(mut self) -> Self {
        self.hardware = normalize_component(&self.hardware);
        self.brand = normalize_component(&self.brand);
        self.product = normalize_component(&self.product);
        self.model = normalize_component(&self.model);
        self
    }
}

impl From<[String; 4]> for LinuxHardwareDescriptor {
    fn from([hardware, brand, product, model]: [String; 4]) -> Self {
        Self { hardware, brand, product, model }.normalized()
    }
}

/// 应用持有的持久化身份种子，不包含小米账号密钥。
/// 刻意不实现 `Debug`，以减少意外记录设备指纹日志的风险。
#[derive(Clone, Serialize, Deserialize)]
pub struct LinuxDeviceProfile {
    version: u32,
    did: String,
    hardware_data: String,
}

impl LinuxDeviceProfile {
    pub fn create(descriptor: &LinuxHardwareDescriptor) -> anyhow::Result<Self> {
        let did = Uuid::new_v4().to_string();
        Self::from_parts(did, descriptor)
    }

    fn from_parts(did: String, descriptor: &LinuxHardwareDescriptor) -> anyhow::Result<Self> {
        validate_did(&did)?;
        let descriptor = descriptor.clone().normalized();

        // 保持与小米一致的拼接顺序，同时使用真实的 Linux 字段而非伪造 Android 机型。
        let hardware_data = format!(
            "{}{}{}{}{}",
            did, descriptor.hardware, descriptor.brand, descriptor.product, descriptor.model
        );
        if hardware_data.is_empty() || hardware_data.len() > 4096 {
            bail!("invalid Linux Xiaomi hardware identity data")
        }

        Ok(Self {
            version: PROFILE_VERSION,
            did,
            hardware_data,
        })
    }

    /// 加载已有档案或首次创建；由调用方指定存储路径以便置于应用私有数据目录中。
    pub fn load_or_create(
        path: &Path,
        descriptor: &LinuxHardwareDescriptor,
    ) -> anyhow::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let profile: Self =
                    serde_json::from_slice(&bytes).context("parse Linux Xiaomi device profile")?;
                profile.validate()?;
                Ok(profile)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let profile = Self::create(descriptor)?;
                profile.save(path)?;
                Ok(profile)
            }
            Err(error) => Err(error).context("read Linux Xiaomi device profile"),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        write_private_json(path, self)
    }

    pub fn did(&self) -> &str {
        &self.did
    }

    /// 对应小米原生 `DeviceModuleImpl::GetDeviceIdHashBase64()`。
    ///
    /// 仅对原始 DeviceId 计算 SHA-256 并编码为无填充 URL-safe Base64；
    /// 该值即为写入 Lyra 证书主体并提交给 `common/lyra/getCert` 的 `did`。
    pub fn device_id_hash_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.did.as_bytes()))
    }

    /// 原始 DeviceId 的 32 字节 SHA-256 摘要（前 4 字节大写十六进制即 8 位 Lyra 广播短 ID）。
    pub fn device_id_hash_bytes(&self) -> [u8; 32] {
        Sha256::digest(self.did.as_bytes()).into()
    }

    /// Lyra 发现与可信设备路由使用的规范短设备 ID：`SHA-256(raw DeviceId)` 前 4 字节的大写十六进制（8 字符）。
    pub fn device_id_short_hex(&self) -> String {
        let digest = self.device_id_hash_bytes();
        hex::encode_upper(&digest[..4])
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.version != PROFILE_VERSION {
            bail!("unsupported Linux Xiaomi device profile version")
        }
        validate_did(&self.did)?;
        if self.hardware_data.is_empty() || self.hardware_data.len() > 4096 {
            bail!("invalid Linux Xiaomi hardware identity data")
        }
        Ok(())
    }
}

/// 按小米 `MiIdentityInfo` 逻辑生成的字节精确身份提示集合。
#[cfg(target_os = "linux")]
#[derive(Clone, PartialEq, Eq)]
pub struct XiaomiIdentityHashes {
    hardware_hash: Vec<u8>,
    short_hardware_hash: [u8; 2],
    mi_account_hash: Option<Vec<u8>>,
    mi_account_hash256: Option<[u8; 32]>,
    short_mi_account_hash256: Option<[u8; 2]>,
    id_hash: Vec<u8>,
    short_id_hash: [u8; 3],
}

fn normalize_component(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_IDENTITY_COMPONENT_LEN)
        .collect()
}

fn validate_did(did: &str) -> anyhow::Result<()> {
    if did.is_empty()
        || did.len() > MAX_IDENTITY_COMPONENT_LEN
        || did
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    {
        bail!("invalid Linux Xiaomi device id")
    }
    Ok(())
}

fn write_private_json(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    crate::util::atomic_file::write(path, &serde_json::to_vec_pretty(value)?)
        .context("commit Xiaomi identity file")?;
    Ok(())
}

/// Lyra mDNS 记录携带的小米账号 UID 的两字节 SHA-256 前缀。
pub fn account_hash_for_uid(account_uid: &str) -> [u8; 2] {
    let digest = Sha256::digest(account_uid.as_bytes());
    [digest[0], digest[1]]
}
