//! 小米互联证书材料与证书申请。
//!
//! Android 服务先以 `{}` 请求二级（level-2）证书，再生成 `prime256v1` 密钥对并向
//! `common/lyra/getCert` 提交 PKCS#10 CSR。
//! CSR 主体遵循小米 Lyra 的成对账号身份格式：
//! `CN=lyra.<Base64UrlNoPad(SHA256(cloudDid || rawAccountUid))>.<cloudDid>.<deviceType>`。
//! CSR 使用 ECDSA/SHA-256 签名；两次 HTTPS 请求均复用 `identity::idm_http` 的加密表单传输。

use anyhow::{anyhow, bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use p256::{
    ecdsa::{signature::Signer, Signature, SigningKey},
    SecretKey,
};
use serde::{Deserialize, Serialize};

use super::x509::XiaomiCertificateSubject;
#[cfg(feature = "account-enrol")]
use super::{
    idm_http::{PassportAuth, RequestProfile, XiaomiHttpClient},
    x509::{decode_pem_certificate, verify_xiaomi_leaf},
};

pub const LV2_CERT_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert";
pub const GET_CERT_PATH: &str =
    "/app/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert";

/// Linux 作为小米互联（Xiaomi Continuity）的通用 PC 类型参与互联。
pub const XIAOMI_DEVICE_TYPE_PC: u32 = 4;

/// 可信设备握手使用的持久化 P-256 身份材料。
///
/// 在 Unix 上私钥文件以 `0600` 权限写入。该结构体刻意不实现 `Debug`，
/// 以避免密钥字节被意外写入日志。
#[derive(Clone, Serialize)]
pub struct DeviceIdentity {
    pub private_key_hex: String,
    pub public_key_hex: String,
    pub subject_cn: String,
    pub level2_cert_pem: Option<String>,
    /// 与 `public_key_hex` 匹配的叶证书（level-3）。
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
    // 早期实验版本曾将无关的数据包序号持久化为 `seq` 字段，
    // 绝不能将其解释为小米设备类型；serde 会刻意忽略未知字段。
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

        let signing_key = <SigningKey as p256::elliptic_curve::Generate>::generate_from_rng(&mut rand::rng());
        let private_key_hex = hex::encode(signing_key.to_bytes());
        let public_key_hex = hex::encode(
            signing_key
                .verifying_key()
                .to_sec1_point(false)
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

    /// 使用已注册的设备密钥对小米握手摘要（transcript）签名，
    /// 返回 AccountPair 所需的 ASN.1 DER 格式 ECDSA 签名。
    ///
    /// 私钥标量刻意不向协议调用方暴露。
    pub(crate) fn sign_der(&self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
        let signature: Signature = self.signing_key()?.sign(message);
        Ok(signature.to_der().as_bytes().to_vec())
    }

    pub fn public_key_bytes(&self) -> anyhow::Result<Vec<u8>> {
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

    /// 生成小米 `common/lyra/getCert` 接受的 PKCS#10 证书签名请求（CSR）。
    pub fn csr_pem(&self) -> anyhow::Result<String> {
        let signing_key = self.signing_key()?;
        let actual_public = signing_key.verifying_key().to_sec1_point(false);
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

    /// 日常认证与快速重连共用的本机证书校验。
    /// 身份字段、公私钥、叶证书主体/公钥以及签发链必须相互一致且仍在有效期内。
    pub(crate) fn verified_enrolled_material(&self) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
        self.validate()?;
        let leaf = self.leaf_certificate_der()?;
        let issuer = self.level2_certificate_der()?;
        let verified = super::x509::verify_xiaomi_leaf_at(&leaf, &issuer, crate::util::clock::unix_seconds())
            .context("验证本机小米互联证书")?;
        anyhow::ensure!(verified.subject == self.certificate_subject()?,
            "本机叶证书主体与身份材料不一致");
        anyhow::ensure!(verified.public_key.as_slice() == self.public_key_bytes()?,
            "本机叶证书公钥与身份材料不一致");
        Ok((leaf, issuer))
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
        let Ok(level2) = crate::identity::x509::XiaomiCertificate::from_pem(level2_pem)
        else {
            return false;
        };
        let Ok(level3) = crate::identity::x509::XiaomiCertificate::from_pem(level3_pem)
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
        crate::util::atomic_file::write(path, &serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path)?;
        let identity: Self = serde_json::from_slice(&bytes)?;
        identity.validate()?;
        Ok(identity)
    }

    /// 读取旧版证书申请的本机密钥材料，仍验证所有本机标识及公私钥一致性。
    /// 仅供在线重新签发时从旧 `idm` 主体迁移到 `lyra` 主体；不是日常认证入口。
    #[cfg(feature = "account-enrol")]
    pub(crate) fn load_for_subject_migration(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path)?;
        let identity: Self = serde_json::from_slice(&bytes)?;
        identity.validate_local_material()?;
        Ok(identity)
    }

    pub fn certificate_subject(&self) -> anyhow::Result<XiaomiCertificateSubject> {
        XiaomiCertificateSubject::parse(&self.subject_cn)
    }

    /// 保留 P-256 密钥对并迁移旧证书主体。旧叶证书包含原 CN，必须清除并重新签发。
    #[cfg(feature = "account-enrol")]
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
        // 同时校验该主体可正常生成有效的 CSR。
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
        let actual_public = signing_key.verifying_key().to_sec1_point(false);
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

/// 证书服务 API 客户端。账号凭据与私钥均仅在小米客户端定义的加密请求字段内传输。
#[cfg(feature = "account-enrol")]
pub struct IdmCertClient {
    auth: PassportAuth,
    http: XiaomiHttpClient,
}

#[cfg(feature = "account-enrol")]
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
        // 原生 `NetworkApiManager::GetMiJiaThirdClassCert` 通过 `get_cert3` 路由
        // 提交这三个字段；`HttpChannel::GetPath` 将该路由映射到 `common/lyra/getCert`。
        // 同名旧端点 `common/getCert` 仅接受旧版 `idm.*` CSR，不可用于申请 Lyra 证书。
        //
        // `identity.did` 来自 `DeviceModule::GetDeviceIdHashBase64()`：即 Lyra 叶证书
        // CN 中使用的规范 Base64URL-no-pad SHA-256 设备标识，而非物理/发现层短 ID。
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

    /// 获取、校验并将小米证书链附加到新生成或已持久化的身份上。
    /// 只有当签发者签名、主体身份及 P-256 公钥全部与本地请求匹配时，才会写入证书链。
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

#[cfg(feature = "account-enrol")]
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

#[cfg(feature = "account-enrol")]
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

#[cfg(feature = "account-enrol")]
fn looks_like_certificate(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("-----BEGIN CERTIFICATE-----")
        && trimmed.ends_with("-----END CERTIFICATE-----")
}

// 针对固定且精简的 PKCS#10 结构的最小化 DER 编码器。
// 保留本地实现可避免为原生库引入庞大的通用 X.509 依赖。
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

    // id-ecPublicKey / prime256v1 的 SubjectPublicKeyInfo。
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
    let public_key = signing_key.verifying_key().to_sec1_point(false);
    let mut public_bit_string = Vec::with_capacity(public_key.as_bytes().len() + 1);
    public_bit_string.push(0); // 未使用比特数为 0
    public_bit_string.extend_from_slice(public_key.as_bytes());
    let subject_public_key_info = der_sequence(&[algorithm, der_tlv(0x03, &public_bit_string)]);

    let certification_request_info = der_sequence(&[
        der_tlv(0x02, &[0]), // 版本 v1
        subject,
        subject_public_key_info,
        der_tlv(0xa0, &[]), // attributes [0] IMPLICIT，为空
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
        // Base64 编码结果按定义仅包含 ASCII 字符。
        output.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        output.push('\n');
    }
    output.push_str(&format!("-----END {label}-----\n"));
    output
}

#[cfg(any(test, feature = "test-support"))]
pub mod local_test_identity {
    //! 本地协议测试专用证书材料，不访问系统凭据、真实设备或在线签发服务。
    //! 所有叶证书由本测试临时生成的独立根签发，不能用于实际互联身份。

    use super::*;
    use crate::identity::profile::{LinuxDeviceProfile, HardwareDescriptor};

    pub struct TestAuthority {
        key: SigningKey,
        certificate: String,
    }

    impl TestAuthority {
        pub fn new() -> Self {
            let key = <SigningKey as p256::elliptic_curve::Generate>::generate_from_rng(&mut rand::rng());
            let certificate = certificate(
                "interconnect-local-test-authority",
                "interconnect-local-test-authority",
                key.verifying_key().to_sec1_point(false).as_bytes(),
                &key,
                1,
            );
            Self { key, certificate }
        }

        pub fn identity(&self, account: &str) -> (LinuxDeviceProfile, DeviceIdentity) {
            self.identity_with_device_type(account, XIAOMI_DEVICE_TYPE_PC)
        }

        /// 按指定 Lyra 设备类型签发本地测试证书（例如 `1` 表示手机，供 BLE 中心测试使用）。
        pub fn identity_with_device_type(
            &self,
            account: &str,
            device_type: u32,
        ) -> (LinuxDeviceProfile, DeviceIdentity) {
            let profile = LinuxDeviceProfile::create(&HardwareDescriptor::from([
                "fixture-hardware".into(), "fixture-brand".into(), "fixture-product".into(), "fixture-model".into(),
            ])).unwrap();
            let mut identity =
                DeviceIdentity::generate(account, &profile.device_id_hash_base64(), device_type)
                    .unwrap();
            identity.level2_cert_pem = Some(self.certificate.clone());
            identity.level3_cert_pem = Some(certificate(
                &identity.subject_cn, "interconnect-local-test-authority",
                &identity.public_key_bytes().unwrap(), &self.key, 2,
            ));
            (profile, identity)
        }
    }

    fn name(common_name: &str) -> Vec<u8> {
        let value = der_sequence(&[
            der_tlv(0x06, &[0x55, 0x04, 0x03]),
            der_tlv(0x0c, common_name.as_bytes()),
        ]);
        der_sequence(&[der_tlv(0x31, &value)])
    }

    fn certificate(subject: &str, issuer: &str, public_key: &[u8], signer: &SigningKey, serial: u8) -> String {
        let algorithm = der_sequence(&[der_tlv(0x06, &[0x2a,0x86,0x48,0xce,0x3d,0x04,0x03,0x02])]);
        let key_algorithm = der_sequence(&[
            der_tlv(0x06, &[0x2a,0x86,0x48,0xce,0x3d,0x02,0x01]),
            der_tlv(0x06, &[0x2a,0x86,0x48,0xce,0x3d,0x03,0x01,0x07]),
        ]);
        let mut key_bits = vec![0];
        key_bits.extend_from_slice(public_key);
        let now = chrono::DateTime::from_timestamp(crate::util::clock::unix_seconds(), 0).unwrap();
        let earliest = (now - chrono::Duration::days(1)).format("%Y%m%d%H%M%SZ").to_string();
        let latest = (now + chrono::Duration::days(1)).format("%Y%m%d%H%M%SZ").to_string();
        let tbs = der_sequence(&[
            der_tlv(0x02, &[serial]),
            algorithm.clone(),
            name(issuer),
            der_sequence(&[der_tlv(0x18, earliest.as_bytes()), der_tlv(0x18, latest.as_bytes())]),
            name(subject),
            der_sequence(&[key_algorithm, der_tlv(0x03, &key_bits)]),
        ]);
        let signature: Signature = signer.sign(&tbs);
        let mut signature_bits = vec![0];
        signature_bits.extend_from_slice(signature.to_der().as_bytes());
        pem("CERTIFICATE", &der_sequence(&[tbs, algorithm, der_tlv(0x03, &signature_bits)]))
    }
}

