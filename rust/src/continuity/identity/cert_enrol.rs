//! Xiaomi Mi Connect device certificate enrolment.
//!
//! The Android service requests a level-2 certificate with `{}`, then creates a
//! `prime256v1` key pair and submits a PKCS#10 CSR to `common/getCert`.
//! The CSR subject follows Xiaomi Lyra's pairwise account identity:
//! `CN=lyra.<Base64UrlNoPad(SHA256(cloudDid || rawAccountUid))>.<cloudDid>.<deviceType>`.
//! The CSR is signed with ECDSA/SHA-256. Both
//! HTTPS calls use the encrypted form transport in [`super::idm_http`].

use anyhow::{anyhow, bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use p256::{
    ecdsa::{signature::Signer, Signature, SigningKey},
    SecretKey,
};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

use super::{
    idm_http::{PassportAuth, RequestProfile, XiaomiHttpClient},
    x509::{decode_pem_certificate, verify_xiaomi_leaf, XiaomiCertificateSubject},
};

pub const LV2_CERT_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert";
pub const GET_CERT_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert";

/// Linux participates as Xiaomi Continuity's generic PC type.
pub const XIAOMI_DEVICE_TYPE_PC: u32 = 4;

/// Persistent P-256 identity used by the trusted-device handshake.
///
/// The private key file is written with mode `0600` on Unix.  The structure has
/// no custom `Debug` output in order to avoid accidentally logging key bytes.
#[derive(Clone, Serialize)]
pub struct DeviceIdentity {
    pub private_key_hex: String,
    pub public_key_hex: String,
    pub subject_cn: String,
    pub level2_cert_pem: Option<String>,
    /// The leaf certificate matching `public_key_hex`.
    pub level3_cert_pem: Option<String>,
    pub uid: String,
    pub did: String,
    pub device_type: u32,
}

#[derive(Deserialize)]
struct DeviceIdentityFile {
    private_key_hex: String,
    public_key_hex: String,
    subject_cn: String,
    #[serde(default)]
    level2_cert_pem: Option<String>,
    #[serde(default)]
    level3_cert_pem: Option<String>,
    #[serde(default)]
    cert_pem: Option<String>,
    uid: String,
    did: String,
    #[serde(default)]
    device_type: Option<u32>,
    // Older experimental builds persisted an unrelated packet sequence as
    // `seq`.  It must never be interpreted as Xiaomi's device type. Unknown
    // fields are intentionally ignored by serde.
}

impl<'de> Deserialize<'de> for DeviceIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let file = DeviceIdentityFile::deserialize(deserializer)?;
        Ok(Self {
            private_key_hex: file.private_key_hex,
            public_key_hex: file.public_key_hex,
            subject_cn: file.subject_cn,
            level2_cert_pem: file.level2_cert_pem,
            level3_cert_pem: file.level3_cert_pem.or(file.cert_pem),
            uid: file.uid,
            did: file.did,
            device_type: file.device_type.unwrap_or_else(default_pc_device_type),
        })
    }
}

const fn default_pc_device_type() -> u32 {
    XIAOMI_DEVICE_TYPE_PC
}

impl DeviceIdentity {
    pub fn generate(uid: &str, did: &str, device_type: u32) -> anyhow::Result<Self> {
        validate_subject_component("uid", uid)?;
        validate_subject_component("did", did)?;
        if device_type == 0 {
            bail!("Xiaomi device type must not be zero")
        }

        let signing_key = SigningKey::random(&mut OsRng);
        let private_key_hex = hex::encode(signing_key.to_bytes());
        let public_key_hex = hex::encode(
            signing_key
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes(),
        );
        let subject_cn =
            XiaomiCertificateSubject::for_account(uid, did, device_type)?.common_name();

        Ok(Self {
            private_key_hex,
            public_key_hex,
            subject_cn,
            level2_cert_pem: None,
            level3_cert_pem: None,
            uid: uid.to_string(),
            did: did.to_string(),
            device_type,
        })
    }

    pub fn generate_pc(uid: &str, did: &str) -> anyhow::Result<Self> {
        Self::generate(uid, did, XIAOMI_DEVICE_TYPE_PC)
    }

    fn signing_key(&self) -> anyhow::Result<SigningKey> {
        let private = hex::decode(&self.private_key_hex).context("decode device private key")?;
        let secret = SecretKey::from_slice(&private).context("parse P-256 device private key")?;
        Ok(SigningKey::from(secret))
    }

    /// Sign a Xiaomi handshake transcript with the enrolled device key and
    /// return the ASN.1 DER ECDSA signature expected by AccountPair.
    ///
    /// The private scalar is deliberately not exposed to protocol callers.
    pub(crate) fn sign_der(&self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
        let signature: Signature = self.signing_key()?.sign(message);
        Ok(signature.to_der().as_bytes().to_vec())
    }

    pub(crate) fn public_key_bytes(&self) -> anyhow::Result<Vec<u8>> {
        hex::decode(&self.public_key_hex).context("decode device public key")
    }

    pub(crate) fn level2_certificate_der(&self) -> anyhow::Result<Vec<u8>> {
        let pem = self
            .level2_cert_pem
            .as_deref()
            .ok_or_else(|| anyhow!("Xiaomi identity is missing its level-2 certificate"))?;
        super::x509::decode_pem_certificate(pem).context("decode Xiaomi level-2 certificate")
    }

    pub(crate) fn leaf_certificate_der(&self) -> anyhow::Result<Vec<u8>> {
        let pem = self
            .level3_cert_pem
            .as_deref()
            .ok_or_else(|| anyhow!("Xiaomi identity is missing its leaf certificate"))?;
        super::x509::decode_pem_certificate(pem).context("decode Xiaomi leaf certificate")
    }

    pub fn public_key_b64(&self) -> anyhow::Result<String> {
        let bytes = hex::decode(&self.public_key_hex).context("decode device public key")?;
        Ok(BASE64.encode(bytes))
    }

    /// Generate the exact PKCS#10 request accepted by Xiaomi `common/getCert`.
    pub fn csr_pem(&self) -> anyhow::Result<String> {
        let signing_key = self.signing_key()?;
        let actual_public = signing_key.verifying_key().to_encoded_point(false);
        let stored_public =
            hex::decode(&self.public_key_hex).context("decode stored public key")?;
        if actual_public.as_bytes() != stored_public {
            bail!("stored Xiaomi public key does not match private key")
        }
        build_pkcs10_csr(&self.subject_cn, &signing_key)
    }

    pub fn is_enrolled(&self) -> bool {
        self.level2_cert_pem
            .as_deref()
            .is_some_and(|cert| !cert.trim().is_empty())
            && self
                .level3_cert_pem
                .as_deref()
                .is_some_and(|cert| !cert.trim().is_empty())
    }

    pub fn is_valid_for_enrolment_reuse(&self, now_epoch_secs: u64) -> bool {
        if !self.is_enrolled() {
            return false;
        }
        let Ok(now_i64) = i64::try_from(now_epoch_secs) else {
            return false;
        };
        let (Some(level2_pem), Some(level3_pem)) =
            (self.level2_cert_pem.as_deref(), self.level3_cert_pem.as_deref())
        else {
            return false;
        };
        let Ok(level2) = crate::continuity::identity::x509::XiaomiCertificate::from_pem(level2_pem)
        else {
            return false;
        };
        let Ok(level3) = crate::continuity::identity::x509::XiaomiCertificate::from_pem(level3_pem)
        else {
            return false;
        };
        if !level2.is_valid_at(now_i64) || !level3.is_valid_at(now_i64) {
            return false;
        }
        let (not_before, not_after) = level3.validity();
        let (Ok(not_before_epoch_secs), Ok(not_after_epoch_secs)) =
            (u64::try_from(not_before), u64::try_from(not_after))
        else {
            return false;
        };
        let total = not_after_epoch_secs.saturating_sub(not_before_epoch_secs);
        now_epoch_secs.saturating_add(total / 3) < not_after_epoch_secs
    }

    pub fn save(&self, path: &std::path::Path) -> anyhow::Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("xiaomi-device-identity");
        let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path)?;
        let identity: Self = serde_json::from_slice(&bytes)?;
        identity.validate()?;
        Ok(identity)
    }

    /// Read key material without accepting the persisted certificate subject.
    ///
    /// This is intentionally crate-private and exists only for the one-time
    /// migration from the early, incorrect `idm.<rawUid>.<did>.<type>` CSR to
    /// Xiaomi's `lyra.<pairwiseUid>.<did>.<type>` subject. It still validates
    /// all local identifiers and the private/public key pair.
    pub(crate) fn load_for_subject_migration(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path)?;
        let identity: Self = serde_json::from_slice(&bytes)?;
        identity.validate_local_material()?;
        Ok(identity)
    }

    pub fn certificate_subject(&self) -> anyhow::Result<XiaomiCertificateSubject> {
        XiaomiCertificateSubject::parse(&self.subject_cn)
    }

    /// Replace a legacy or stale certificate subject while preserving the P-256
    /// key pair. Existing certificates are discarded because the leaf embeds
    /// the old CN and must be re-enrolled before any handshake can use it.
    pub(crate) fn migrate_certificate_subject(&mut self) -> anyhow::Result<bool> {
        let expected =
            XiaomiCertificateSubject::for_account(&self.uid, &self.did, self.device_type)?
                .common_name();
        if self.subject_cn == expected {
            self.validate()?;
            return Ok(false);
        }
        self.subject_cn = expected;
        self.level2_cert_pem = None;
        self.level3_cert_pem = None;
        self.validate()?;
        Ok(true)
    }

    fn validate(&self) -> anyhow::Result<()> {
        self.validate_local_material()?;
        let subject = self.certificate_subject()?;
        if !subject.matches_account(&self.uid)
            || subject.did != self.did
            || subject.device_type != self.device_type
        {
            bail!("Xiaomi certificate subject does not match persisted identity")
        }
        // Also validates that the CSR can be generated with this exact subject.
        let _ = self.csr_pem()?;
        Ok(())
    }

    fn validate_local_material(&self) -> anyhow::Result<()> {
        validate_subject_component("uid", &self.uid)?;
        validate_subject_component("did", &self.did)?;
        if self.device_type == 0 {
            bail!("Xiaomi device type must not be zero")
        }
        let signing_key = self.signing_key()?;
        let actual_public = signing_key.verifying_key().to_encoded_point(false);
        let stored_public =
            hex::decode(&self.public_key_hex).context("decode stored public key")?;
        if actual_public.as_bytes() != stored_public {
            bail!("stored Xiaomi public key does not match private key")
        }
        Ok(())
    }
}

fn validate_subject_component(label: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 256
        || value
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    {
        bail!("invalid Xiaomi certificate {label}")
    }
    Ok(())
}

/// Certificate API client.  No account secret or private key leaves the
/// encrypted request fields defined by Xiaomi's own client.
pub struct IdmCertClient {
    auth: PassportAuth,
    http: XiaomiHttpClient,
}

impl IdmCertClient {
    pub fn online(auth: PassportAuth) -> anyhow::Result<Self> {
        Ok(Self {
            auth,
            http: XiaomiHttpClient::online()?,
        })
    }

    pub async fn request_level2_cert(&self) -> anyhow::Result<String> {
        let response = self
            .http
            .post_json(
                &self.auth,
                LV2_CERT_PATH,
                &serde_json::json!({}),
                RequestProfile::Certificate,
            )
            .await?;
        extract_cert(response, "level-2")
    }

    pub async fn request_level3_cert(&self, identity: &DeviceIdentity) -> anyhow::Result<String> {
        // Native `NetworkApiManager::GetMiJiaThirdClassCert` posts exactly these
        // three fields through the `get_cert3` route. `HttpChannel::GetPath`
        // maps that route to `common/lyra/getCert`; the similarly named legacy
        // `common/getCert` endpoint accepts the old `idm.*` CSR and must not be
        // used for a Lyra certificate.
        //
        // `identity.did` is DeviceModule::GetDeviceIdHashBase64(): the canonical
        // Base64URL-no-pad SHA-256 device identifier used in the Lyra leaf CN,
        // not the short physical/discovery identifier.
        let payload = serde_json::json!({
            "did": identity.did,
            "deviceType": identity.device_type,
            "csr": identity.csr_pem()?,
        });
        let response = self
            .http
            .post_json(
                &self.auth,
                GET_CERT_PATH,
                &payload,
                RequestProfile::Certificate,
            )
            .await?;
        extract_cert(response, "level-3")
    }

    /// Obtain, authenticate, and attach Xiaomi's certificate chain to a freshly
    /// generated or previously persisted identity. No remote certificate is
    /// committed until its issuer signature, subject identity, and P-256 public
    /// key all match the local request.
    pub async fn enroll(&self, identity: &mut DeviceIdentity) -> anyhow::Result<()> {
        let level2 = self
            .request_level2_cert()
            .await
            .context("request Xiaomi level-2 certificate")?;
        let level3 = self
            .request_level3_cert(identity)
            .await
            .context("request Xiaomi level-3 certificate")?;
        validate_enrolled_chain(identity, &level2, &level3)
            .context("validate enrolled Xiaomi certificate chain")?;
        identity.level2_cert_pem = Some(level2);
        identity.level3_cert_pem = Some(level3);
        Ok(())
    }
}

fn validate_enrolled_chain(
    identity: &DeviceIdentity,
    level2_pem: &str,
    level3_pem: &str,
) -> anyhow::Result<()> {
    let level2_der =
        decode_pem_certificate(level2_pem).context("decode enrolled Xiaomi level-2 certificate")?;
    let level3_der =
        decode_pem_certificate(level3_pem).context("decode enrolled Xiaomi level-3 certificate")?;
    let verified = verify_xiaomi_leaf(&level3_der, &level2_der)
        .context("verify enrolled Xiaomi level-3 certificate")?;
    if verified.public_key.as_slice() != identity.public_key_bytes()?.as_slice() {
        bail!("enrolled Xiaomi certificate public key does not match local key")
    }
    if !verified.subject.matches_account(&identity.uid)
        || verified.subject.did != identity.did
        || verified.subject.device_type != identity.device_type
    {
        bail!("enrolled Xiaomi certificate subject does not match local identity")
    }
    Ok(())
}

fn extract_cert(response: serde_json::Value, label: &str) -> anyhow::Result<String> {
    if let Some(code) = response.get("code").and_then(serde_json::Value::as_i64) {
        if code != 0 {
            bail!("Xiaomi {label} certificate request returned code {code}")
        }
    }
    let cert = response
        .get("result")
        .and_then(|result| result.get("cert"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("Xiaomi {label} response is missing result.cert"))?;
    if !looks_like_certificate(cert) {
        bail!("Xiaomi {label} response contains an invalid certificate envelope")
    }
    Ok(cert.to_string())
}

fn looks_like_certificate(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("-----BEGIN CERTIFICATE-----")
        && trimmed.ends_with("-----END CERTIFICATE-----")
}

// Minimal DER writer for the small, fixed PKCS#10 structure.  Keeping this
// local avoids introducing a large X.509 dependency into the native library.
fn build_pkcs10_csr(subject_cn: &str, signing_key: &SigningKey) -> anyhow::Result<String> {
    if subject_cn.is_empty() || !subject_cn.is_ascii() || subject_cn.len() > 512 {
        bail!("invalid CSR common name")
    }

    // Name ::= SEQUENCE { SET { SEQUENCE { commonName OID, UTF8String } } }
    let common_name = der_sequence(&[
        der_tlv(0x06, &[0x55, 0x04, 0x03]), // 2.5.4.3
        der_tlv(0x0c, subject_cn.as_bytes()),
    ]);
    let subject = der_sequence(&[der_tlv(0x31, &common_name)]);

    // SubjectPublicKeyInfo for id-ecPublicKey / prime256v1.
    let algorithm = der_sequence(&[
        der_tlv(
            0x06,
            &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01], // 1.2.840.10045.2.1
        ),
        der_tlv(
            0x06,
            &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07], // prime256v1
        ),
    ]);
    let public_key = signing_key.verifying_key().to_encoded_point(false);
    let mut public_bit_string = Vec::with_capacity(public_key.as_bytes().len() + 1);
    public_bit_string.push(0); // zero unused bits
    public_bit_string.extend_from_slice(public_key.as_bytes());
    let subject_public_key_info = der_sequence(&[algorithm, der_tlv(0x03, &public_bit_string)]);

    let certification_request_info = der_sequence(&[
        der_tlv(0x02, &[0]), // version v1
        subject,
        subject_public_key_info,
        der_tlv(0xa0, &[]), // attributes [0] IMPLICIT, empty
    ]);

    let signature: Signature = signing_key.sign(&certification_request_info);
    let signature_algorithm = der_sequence(&[der_tlv(
        0x06,
        &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02], // ecdsa-with-SHA256
    )]);
    let signature_der = signature.to_der();
    let mut signature_bit_string = Vec::with_capacity(signature_der.as_bytes().len() + 1);
    signature_bit_string.push(0);
    signature_bit_string.extend_from_slice(signature_der.as_bytes());

    let request = der_sequence(&[
        certification_request_info,
        signature_algorithm,
        der_tlv(0x03, &signature_bit_string),
    ]);
    Ok(pem("CERTIFICATE REQUEST", &request))
}

fn der_sequence(parts: &[Vec<u8>]) -> Vec<u8> {
    let size = parts.iter().map(Vec::len).sum();
    let mut content = Vec::with_capacity(size);
    for part in parts {
        content.extend_from_slice(part);
    }
    der_tlv(0x30, &content)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(content.len() + 6);
    encoded.push(tag);
    encode_der_length(content.len(), &mut encoded);
    encoded.extend_from_slice(content);
    encoded
}

fn encode_der_length(length: usize, output: &mut Vec<u8>) {
    if length < 128 {
        output.push(length as u8);
        return;
    }
    let bytes = length.to_be_bytes();
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    output.push(0x80 | significant.len() as u8);
    output.extend_from_slice(significant);
}

fn pem(label: &str, der: &[u8]) -> String {
    let encoded = BASE64.encode(der);
    let mut output = format!("-----BEGIN {label}-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        // Base64 is ASCII by construction.
        output.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        output.push('\n');
    }
    output.push_str(&format!("-----END {label}-----\n"));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_uses_exact_lyra_pairwise_subject() {
        let identity = DeviceIdentity::generate_pc("12345678", "cloudDid").unwrap();
        let expected = XiaomiCertificateSubject::for_account("12345678", "cloudDid", 4)
            .unwrap()
            .common_name();
        assert_eq!(identity.subject_cn, expected);
        assert_eq!(
            identity.subject_cn,
            "lyra.j3MRIm6nLyQbQIMSGppU3n4yc0xtpZ2knTBBQg0DqRU.cloudDid.4"
        );
        assert!(!identity.private_key_hex.is_empty());
        assert_eq!(hex::decode(&identity.public_key_hex).unwrap().len(), 65);
        let csr = identity.csr_pem().unwrap();
        assert!(csr.contains("CERTIFICATE REQUEST"));
        assert!(csr.ends_with("-----END CERTIFICATE REQUEST-----\n"));
    }

    #[test]
    fn migrates_incorrect_raw_uid_subject_and_discards_bound_certificates() {
        let mut identity = DeviceIdentity::generate_pc("12345678", "cloudDid").unwrap();
        let private_key = identity.private_key_hex.clone();
        identity.subject_cn = "idm.12345678.cloudDid.4".into();
        identity.level2_cert_pem = Some("legacy-level2".into());
        identity.level3_cert_pem = Some("legacy-level3".into());

        assert!(identity.migrate_certificate_subject().unwrap());
        assert_eq!(
            identity.subject_cn,
            "lyra.j3MRIm6nLyQbQIMSGppU3n4yc0xtpZ2knTBBQg0DqRU.cloudDid.4"
        );
        assert_eq!(identity.private_key_hex, private_key);
        assert!(identity.level2_cert_pem.is_none());
        assert!(identity.level3_cert_pem.is_none());
        assert!(!identity.migrate_certificate_subject().unwrap());
    }

    #[test]
    fn csr_contains_expected_oids_and_subject() {
        let identity = DeviceIdentity::generate_pc("12345678", "did123").unwrap();
        let pem = identity.csr_pem().unwrap();
        let base64: String = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let der = BASE64.decode(base64).unwrap();
        assert!(der
            .windows(identity.subject_cn.len())
            .any(|window| window == identity.subject_cn.as_bytes()));
        assert!(der
            .windows(9)
            .any(|window| window == [0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]));
        assert!(der
            .windows(10)
            .any(|window| window == [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]));
        assert!(der
            .windows(10)
            .any(|window| window == [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]));
    }

    #[test]
    fn openssl_accepts_and_verifies_csr_when_available() {
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let identity = DeviceIdentity::generate_pc("12345678", "did123").unwrap();
        let path =
            std::env::temp_dir().join(format!("clipboard-sync-csr-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&path, identity.csr_pem().unwrap()).unwrap();
        let output = std::process::Command::new("openssl")
            .args(["req", "-in"])
            .arg(&path)
            .args(["-noout", "-verify", "-subject"])
            .output()
            .unwrap();
        let _ = std::fs::remove_file(path);
        assert!(
            output.status.success(),
            "openssl rejected CSR: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&identity.subject_cn));
    }

    #[test]
    fn save_and_load_validates_key_pair() {
        let temp =
            std::env::temp_dir().join(format!("clipboard-sync-id-{}.json", uuid::Uuid::new_v4()));
        let identity = DeviceIdentity::generate_pc("42", "linuxDid").unwrap();
        identity.save(&temp).unwrap();
        let loaded = DeviceIdentity::load(&temp).unwrap();
        assert_eq!(loaded.subject_cn, identity.subject_cn);
        let _ = std::fs::remove_file(temp);
    }

    #[test]
    fn legacy_sequence_is_not_migrated_into_device_type() {
        let identity = DeviceIdentity::generate_pc("42", "linuxDid").unwrap();
        let mut value = serde_json::to_value(&identity).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("device_type");
        object.insert("seq".into(), serde_json::json!(1));
        object.insert(
            "cert_pem".into(),
            serde_json::json!("-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----"),
        );

        let migrated: DeviceIdentity = serde_json::from_value(value).unwrap();
        assert_eq!(migrated.device_type, XIAOMI_DEVICE_TYPE_PC);
        assert!(migrated.level3_cert_pem.is_some());
        migrated.validate().unwrap();
    }

    #[test]
    fn invalid_subject_components_are_rejected() {
        assert!(DeviceIdentity::generate_pc("bad.uid", "did").is_err());
        assert!(DeviceIdentity::generate_pc("uid", "bad did").is_err());
    }

    #[test]
    fn extracts_only_pem_certificate() {
        let cert = "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----";
        assert_eq!(
            extract_cert(
                serde_json::json!({"code": 0, "result": {"cert": cert}}),
                "test"
            )
            .unwrap(),
            cert
        );
        assert!(extract_cert(serde_json::json!({"code": 1}), "test").is_err());
    }

    #[test]
    fn checks_certificate_remaining_lifetime_for_enrolment_reuse() {
        use crate::continuity::identity::x509::{
            encode_pem_certificate,
            test_support::{make_certificate, private_key},
        };

        let mut identity = DeviceIdentity::generate_pc("12345678", "cloudDid").unwrap();
        assert!(!identity.is_valid_for_enrolment_reuse(1_800_000_000));

        let key = private_key(1);
        let cert_der = make_certificate(
            &identity.subject_cn,
            &key,
            &identity.subject_cn,
            &key,
            1,
        );
        let cert_pem = encode_pem_certificate(&cert_der).unwrap();
        identity.level2_cert_pem = Some(cert_pem.clone());
        identity.level3_cert_pem = Some(cert_pem);

        // make_certificate validity: 2020-01-01 (1577836800) .. 2049-12-31 (2524607999)
        assert!(identity.is_valid_for_enrolment_reuse(1_800_000_000));
        // Near expiry (< 1/3 validity remaining): should require re-enrolment
        assert!(!identity.is_valid_for_enrolment_reuse(2_400_000_000));
    }
}
