//! Stable Linux identity material and Xiaomi-compatible identity hashes.
//!
//! Xiaomi's Android implementation hashes a stable device identifier followed
//! by four hardware strings with SHA-256, then encodes the digest as URL-safe
//! base64 without padding.  A signed-in account replaces only the first byte of
//! that hardware hash with the first ASCII byte of the account hash.  The
//! resulting byte strings are discovery hints, not authentication credentials.
//!
//! Linux does not pretend to be an Android product.  We create one random,
//! app-owned device id, combine it once with stable Linux/DMI descriptors, and
//! persist the resulting `hardware_data`.  Persisting the input is important:
//! BIOS updates or a changed DMI string must not silently create a new Xiaomi
//! device identity.

use anyhow::{bail, Context};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const PROFILE_VERSION: u32 = 1;
const MAX_IDENTITY_COMPONENT_LEN: usize = 256;

/// Account-hash behavior selected by Xiaomi's regional build flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountHashRegion {
    /// Mainland builds use lowercase hexadecimal SHA-1 for the aggregate hash.
    China,
    /// Global builds use lowercase hexadecimal SHA-256.
    Global,
}

/// Stable source strings used in the same positions as Android's
/// `Build.HARDWARE`, `BRAND`, `PRODUCT`, and `MODEL` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxHardwareDescriptor {
    pub hardware: String,
    pub brand: String,
    pub product: String,
    pub model: String,
}

impl LinuxHardwareDescriptor {
    /// Detect best-effort, non-secret Linux platform descriptors. Missing DMI
    /// data is expected on ARM boards, containers, and virtual machines.
    pub fn detect() -> Self {
        let architecture = std::env::consts::ARCH.to_string();
        let board_name = read_stable_text("/sys/class/dmi/id/board_name");
        let board_vendor = read_stable_text("/sys/class/dmi/id/board_vendor");
        let product_name = read_stable_text("/sys/class/dmi/id/product_name");
        let product_version = read_stable_text("/sys/class/dmi/id/product_version");
        let sys_vendor = read_stable_text("/sys/class/dmi/id/sys_vendor");

        Self {
            hardware: board_name.unwrap_or_else(|| architecture.clone()),
            brand: sys_vendor
                .or(board_vendor)
                .unwrap_or_else(|| "Linux".into()),
            product: product_name.unwrap_or_else(|| "PC".into()),
            model: product_version.unwrap_or(architecture),
        }
        .normalized()
    }

    fn normalized(mut self) -> Self {
        self.hardware = normalize_component(&self.hardware);
        self.brand = normalize_component(&self.brand);
        self.product = normalize_component(&self.product);
        self.model = normalize_component(&self.model);
        self
    }
}

/// App-owned persistent identity seed. This contains no Xiaomi account secret.
/// It intentionally has no `Debug` implementation to reduce accidental device
/// fingerprint logging.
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

        // This mirrors Xiaomi's concatenation order while retaining truthful
        // Linux-specific values instead of spoofing an Android model.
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

    /// Load an existing profile or create it once. The caller controls the
    /// storage path so application code can place it under its private data dir.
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

    /// Xiaomi native `DeviceModuleImpl::GetDeviceIdHashBase64()` value.
    ///
    /// The implementation hashes the raw DeviceId only, then uses URL-safe
    /// base64 without padding. This value is the `did` embedded in Lyra's
    /// certificate subject and submitted to `common/getCert`.
    pub fn device_id_hash_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.did.as_bytes()))
    }

    /// Raw SHA-256 of the raw DeviceId (first four bytes are the Lyra
    /// advertising short id, hex-uppercased as the 8-character instance id).
    pub fn device_id_hash_bytes(&self) -> [u8; 32] {
        Sha256::digest(self.did.as_bytes()).into()
    }

    /// Xiaomi's canonical short device ID used by Lyra discovery and trusted
    /// device routing: the first four bytes of `SHA-256(raw DeviceId)`, encoded
    /// as eight uppercase hexadecimal characters.
    pub fn device_id_short_hex(&self) -> String {
        let digest = self.device_id_hash_bytes();
        hex::encode_upper(&digest[..4])
    }

    pub fn hardware_data(&self) -> &str {
        &self.hardware_data
    }

    pub fn hashes(
        &self,
        mi_account: Option<&str>,
        region: AccountHashRegion,
    ) -> anyhow::Result<XiaomiIdentityHashes> {
        XiaomiIdentityHashes::derive(&self.did, mi_account, region)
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

/// Byte-exact identity hints generated by Xiaomi's `MiIdentityInfo` logic.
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

impl XiaomiIdentityHashes {
    pub fn derive(
        hardware_data: &str,
        mi_account: Option<&str>,
        region: AccountHashRegion,
    ) -> anyhow::Result<Self> {
        if hardware_data.is_empty() || hardware_data.len() > 4096 {
            bail!("invalid Xiaomi hardware data")
        }

        let hardware_digest = Sha256::digest(hardware_data.as_bytes());
        let hardware_hash = URL_SAFE_NO_PAD.encode(hardware_digest).into_bytes();
        debug_assert_eq!(hardware_hash.len(), 43);
        let short_hardware_hash = [hardware_hash[0], hardware_hash[1]];

        let (mi_account_hash, mi_account_hash256, short_mi_account_hash256, id_hash) =
            match mi_account {
                None => (None, None, None, hardware_hash.clone()),
                Some(account) => {
                    if account.is_empty() || account.len() > 512 {
                        bail!("invalid Xiaomi account identifier")
                    }
                    let account_sha256: [u8; 32] = Sha256::digest(account.as_bytes()).into();
                    let account_hash = match region {
                        AccountHashRegion::China => {
                            hex::encode(Sha1::digest(account.as_bytes())).into_bytes()
                        }
                        AccountHashRegion::Global => hex::encode(account_sha256).into_bytes(),
                    };
                    let mut aggregate = vec![0u8; hardware_hash.len()];
                    aggregate[0] = account_hash[0];
                    aggregate[1..].copy_from_slice(&hardware_hash[..hardware_hash.len() - 1]);
                    (
                        Some(account_hash),
                        Some(account_sha256),
                        Some([account_sha256[0], account_sha256[1]]),
                        aggregate,
                    )
                }
            };

        let short_id_hash = [id_hash[0], id_hash[1], id_hash[2]];
        Ok(Self {
            hardware_hash,
            short_hardware_hash,
            mi_account_hash,
            mi_account_hash256,
            short_mi_account_hash256,
            id_hash,
            short_id_hash,
        })
    }

    /// Hardware identity hash used by Xiaomi discovery identity hints.
    ///
    /// This is deliberately distinct from
    /// [`LinuxDeviceProfile::device_id_hash_base64`], which hashes only the raw
    /// DeviceId and is used by device certificates.
    pub fn did_hash(&self) -> &str {
        // URL_SAFE_NO_PAD always emits ASCII.
        std::str::from_utf8(&self.hardware_hash).expect("base64 is valid UTF-8")
    }

    pub fn hardware_hash(&self) -> &[u8] {
        &self.hardware_hash
    }

    pub fn short_hardware_hash(&self) -> [u8; 2] {
        self.short_hardware_hash
    }

    pub fn mi_account_hash(&self) -> Option<&[u8]> {
        self.mi_account_hash.as_deref()
    }

    pub fn mi_account_hash256(&self) -> Option<[u8; 32]> {
        self.mi_account_hash256
    }

    pub fn short_mi_account_hash256(&self) -> Option<[u8; 2]> {
        self.short_mi_account_hash256
    }

    pub fn id_hash(&self) -> &[u8] {
        &self.id_hash
    }

    pub fn short_id_hash(&self) -> [u8; 3] {
        self.short_id_hash
    }
}

fn read_stable_text(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let normalized = normalize_component(&text);
    (!normalized.is_empty()).then_some(normalized)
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("create Xiaomi identity directory")?;
    }
    let temporary = temporary_path(path);
    std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)
        .context("write temporary Xiaomi identity")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi identity file")?;
    }
    std::fs::rename(&temporary, path).context("commit Xiaomi identity file")?;
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("xiaomi-identity");
    path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> LinuxHardwareDescriptor {
        LinuxHardwareDescriptor {
            hardware: "x86_64".into(),
            brand: "ACME".into(),
            product: "Widget".into(),
            model: "Board".into(),
        }
    }

    #[test]
    fn certificate_did_hashes_only_the_raw_device_id() {
        let profile =
            LinuxDeviceProfile::from_parts("linux-device-01".into(), &descriptor()).unwrap();
        assert_eq!(
            profile.device_id_hash_base64(),
            "w8EYeZS8-dxY6rCLcRstjJqErCU00xuqgXWBiQG-MFY"
        );
        assert_eq!(
            profile.device_id_hash_base64(),
            profile
                .hashes(None, AccountHashRegion::China)
                .unwrap()
                .did_hash()
        );
    }

    #[test]
    fn derives_native_short_device_id_from_raw_device_id() {
        let profile =
            LinuxDeviceProfile::from_parts("linux-device-01".into(), &descriptor()).unwrap();

        assert_eq!(profile.device_id_short_hex(), "C3C11879");
        assert_eq!(profile.device_id_short_hex().len(), 8);
    }

    #[test]
    fn matches_china_identity_hash_vector() {
        let hashes = XiaomiIdentityHashes::derive(
            "linux-device-01x86_64ACMEWidgetBoard",
            Some("1234567890"),
            AccountHashRegion::China,
        )
        .unwrap();

        assert_eq!(
            hashes.did_hash(),
            "EXosVaeUo7-ImW8vNVYsHQtp-DLXiQrQH3kWkqEKHBU"
        );
        assert_eq!(
            hashes.mi_account_hash().unwrap(),
            b"01b307acba4f54f55aafc33bb06bbbf6ca803e9a"
        );
        assert_eq!(
            hex::encode(hashes.mi_account_hash256().unwrap()),
            "c775e7b757ede630cd0aa1113bd102661ab38829ca52a6422ab782862f268646"
        );
        assert_eq!(hashes.short_mi_account_hash256(), Some([0xc7, 0x75]));
        assert_eq!(
            hashes.id_hash(),
            b"0EXosVaeUo7-ImW8vNVYsHQtp-DLXiQrQH3kWkqEKHB"
        );
        assert_eq!(hashes.short_id_hash(), *b"0EX");
    }

    #[test]
    fn matches_global_and_logged_out_behavior() {
        let global = XiaomiIdentityHashes::derive(
            "linux-device-01x86_64ACMEWidgetBoard",
            Some("1234567890"),
            AccountHashRegion::Global,
        )
        .unwrap();
        assert_eq!(
            global.mi_account_hash().unwrap(),
            b"c775e7b757ede630cd0aa1113bd102661ab38829ca52a6422ab782862f268646"
        );
        assert_eq!(
            global.id_hash(),
            b"cEXosVaeUo7-ImW8vNVYsHQtp-DLXiQrQH3kWkqEKHB"
        );

        let logged_out = XiaomiIdentityHashes::derive(
            "linux-device-01x86_64ACMEWidgetBoard",
            None,
            AccountHashRegion::China,
        )
        .unwrap();
        assert_eq!(logged_out.id_hash(), logged_out.hardware_hash());
        assert_eq!(logged_out.short_hardware_hash(), *b"EX");
        assert_eq!(logged_out.short_id_hash(), *b"EXo");
        assert!(logged_out.mi_account_hash().is_none());
        assert!(logged_out.mi_account_hash256().is_none());
    }

    #[test]
    fn profile_is_created_once_and_hardware_input_stays_stable() {
        let directory = std::env::temp_dir().join(format!("xiaomi-profile-{}", Uuid::new_v4()));
        let path = directory.join("device.json");
        let first = LinuxDeviceProfile::load_or_create(&path, &descriptor()).unwrap();

        let changed = LinuxHardwareDescriptor {
            hardware: "changed".into(),
            brand: "changed".into(),
            product: "changed".into(),
            model: "changed".into(),
        };
        let second = LinuxDeviceProfile::load_or_create(&path, &changed).unwrap();

        assert_eq!(first.did(), second.did());
        assert_eq!(first.hardware_data(), second.hardware_data());
        assert!(first.hardware_data().contains("x86_64ACMEWidgetBoard"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn profile_rejects_an_unsafe_persisted_device_id() {
        let value = serde_json::json!({
            "version": PROFILE_VERSION,
            "did": "bad did",
            "hardware_data": "something"
        });
        let profile: LinuxDeviceProfile = serde_json::from_value(value).unwrap();
        assert!(profile.validate().is_err());
    }
}

/// Two-byte SHA-256 prefix of the Xiaomi account UID carried in Lyra mDNS records.
pub fn account_hash_for_uid(account_uid: &str) -> [u8; 2] {
    let digest = Sha256::digest(account_uid.as_bytes());
    [digest[0], digest[1]]
}
