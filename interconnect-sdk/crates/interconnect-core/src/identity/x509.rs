//! 小米设备证书的结构解析与证书链校验。
//!
//! 小米账号配对（account-pair）握手仅发送对端叶证书。Android 实现使用本地已申请的
//! 二级（level-2）证书验证该叶证书，提取其中的 P-256 公钥，再校验握手摘要。
//! 引入通用 PKI 策略引擎会掩盖这一精确的信任规则，因此本模块仅解析该路径所需的
//! DER 结构，并拒绝不支持的算法或扩展。

use anyhow::{anyhow, bail, Context};
use base64::{
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD},
    Engine,
};
use chrono::{DateTime, NaiveDate, Utc};
use p256::ecdsa::{
    signature::Verifier, Signature as P256Signature, VerifyingKey as P256VerifyingKey,
};
use sha2::{Digest, Sha256};

pub const P256_PUBLIC_KEY_LEN: usize = 65;

pub fn validate_public_key_bytes(key: &[u8]) -> anyhow::Result<()> {
    if key.len() != P256_PUBLIC_KEY_LEN || key.first() != Some(&0x04) {
        bail!("P-256 public key must be a 65-byte uncompressed SEC1 point");
    }
    p256::PublicKey::from_sec1_bytes(key).context("P-256 point is not on the curve")?;
    Ok(())
}

const MAX_CERTIFICATE_DER_LEN: usize = 64 * 1024;

const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

/// 派生写入小米 Lyra 证书中的账号作用域 UID（pairwise UID）。
///
/// 小米原生 `CertManagerImpl::GetCert3FromNetWork` 将 Base64URL 云端 DID 与原始小米账号 UID
/// （无分隔符）直接拼接，对 UTF-8 字节计算 SHA-256 后编码为无填充 Base64URL。
pub fn xiaomi_pairwise_uid(account_uid: &str, cloud_did: &str) -> anyhow::Result<String> {
    validate_subject_component("raw account uid", account_uid)?;
    validate_subject_component("did", cloud_did)?;

    let mut digest = Sha256::new();
    digest.update(cloud_did.as_bytes());
    digest.update(account_uid.as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(digest.finalize()))
}

/// 小米在设备证书主体 CN 中编码的身份标识。
///
/// Continuity APK 构造的 PKCS#10 主体格式为：
///
/// `lyra.<Base64UrlNoPad(SHA256(cloudDid || rawAccountUid))>.<cloudDid>.<deviceType>[.<ability>]`
///
/// 因此此处的 `uid` 为证书作用域的成对 UID，而非原始小米账号 UID；
/// 原始账号 UID 仅作为本地私有状态保留，用于派生或校验该值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XiaomiCertificateSubject {
    /// 无填充 Base64URL 编码的成对 SHA-256 账号 UID。
    pub uid: String,
    /// 随 CSR 一并提交的 Base64URL 云端设备 DID。
    pub did: String,
    pub device_type: u32,
    pub ability: Option<u32>,
}

impl XiaomiCertificateSubject {
    /// 构造与小米原生证书管理器及 Java `CryptoUtil` CSR 辅助类完全一致的主体。
    pub fn for_account(
        account_uid: &str,
        cloud_did: &str,
        device_type: u32,
    ) -> anyhow::Result<Self> {
        Self::for_account_with_ability(account_uid, cloud_did, device_type, None)
    }

    pub fn for_account_with_ability(
        account_uid: &str,
        cloud_did: &str,
        device_type: u32,
        ability: Option<u32>,
    ) -> anyhow::Result<Self> {
        let uid = xiaomi_pairwise_uid(account_uid, cloud_did)?;
        Self::from_certificate_fields(&uid, cloud_did, device_type, ability)
    }

    /// 从已解析或持久化的证书字段重建主体，避免对已派生的成对 UID 二次哈希。
    pub(crate) fn from_certificate_fields(
        certificate_uid: &str,
        cloud_did: &str,
        device_type: u32,
        ability: Option<u32>,
    ) -> anyhow::Result<Self> {
        validate_pairwise_uid(certificate_uid)?;
        validate_subject_component("did", cloud_did)?;
        if device_type == 0 {
            bail!("Xiaomi certificate device type must not be zero");
        }
        Ok(Self {
            uid: certificate_uid.to_owned(),
            did: cloud_did.to_owned(),
            device_type,
            ability,
        })
    }

    pub fn parse(common_name: &str) -> anyhow::Result<Self> {
        let parts: Vec<_> = common_name.split('.').collect();
        if parts.first().copied() != Some("lyra") {
            bail!("Xiaomi certificate subject is not a Lyra identity");
        }
        if !(4..=5).contains(&parts.len()) {
            bail!("Xiaomi certificate subject has unexpected components");
        }
        let uid = parts[1];
        let did = parts[2];
        let device_type = parts[3]
            .parse::<u32>()
            .context("parse Xiaomi certificate device type")?;
        let ability = parts
            .get(4)
            .map(|value| {
                value
                    .parse::<u32>()
                    .context("parse Xiaomi certificate ability")
            })
            .transpose()?;
        Self::from_certificate_fields(uid, did, device_type, ability)
    }

    /// 序列化为小米 Java CSR 辅助类生成的规范 CN 字符串。
    pub fn common_name(&self) -> String {
        match self.ability {
            Some(ability) => format!(
                "lyra.{}.{}.{}.{}",
                self.uid, self.did, self.device_type, ability
            ),
            None => format!("lyra.{}.{}.{}", self.uid, self.did, self.device_type),
        }
    }

    /// 执行小米 AuthType 4 的同账号校验：根据本证书的 DID 与本地原始账号 UID 派生期望的成对 UID 并比对。
    pub fn matches_account(&self, account_uid: &str) -> bool {
        xiaomi_pairwise_uid(account_uid, &self.did).is_ok_and(|expected| self.uid == expected)
    }
}

#[cfg(test)]
mod subject_tests {
    use super::XiaomiCertificateSubject;

    #[test]
    fn certificate_pairwise_uid_is_bound_to_the_original_account() {
        let account = "fixture-account";
        let subject = XiaomiCertificateSubject::for_account(account, "fixture-did", 2).unwrap();
        assert_ne!(subject.uid, account);
        assert!(subject.matches_account(account));
        assert!(!subject.matches_account("other-fixture-account"));
    }
}

/// 小米 EC 证书的已解析子集。
#[derive(Clone)]
pub struct XiaomiCertificate {
    tbs_der: Vec<u8>,
    signature_der: Vec<u8>,
    issuer_name_der: Vec<u8>,
    subject_name_der: Vec<u8>,
    public_key: [u8; P256_PUBLIC_KEY_LEN],
    common_name: Option<String>,
    not_before: i64,
    not_after: i64,
}

impl XiaomiCertificate {
    pub fn from_der(der: &[u8]) -> anyhow::Result<Self> {
        if der.is_empty() || der.len() > MAX_CERTIFICATE_DER_LEN {
            bail!("Xiaomi certificate DER length is invalid");
        }

        let mut top = DerReader::new(der);
        let certificate = top.read_expected(0x30, "Certificate")?;
        top.finish("Certificate envelope")?;

        let mut fields = DerReader::new(certificate.content);
        let tbs = fields.read_expected(0x30, "TBSCertificate")?;
        let outer_algorithm = fields.read_expected(0x30, "signatureAlgorithm")?;
        parse_ecdsa_sha256_algorithm(outer_algorithm.content)?;
        let signature = fields.read_expected(0x03, "signatureValue")?;
        fields.finish("Certificate")?;
        let signature_der = parse_bit_string(signature.content, "certificate signature")?;
        P256Signature::from_der(signature_der)
            .context("Xiaomi certificate has an invalid ECDSA signature encoding")?;

        let mut tbs_fields = DerReader::new(tbs.content);
        let first = tbs_fields.peek_tag()?;
        if first == 0xa0 {
            let version = tbs_fields.read_expected(0xa0, "version")?;
            let mut version_fields = DerReader::new(version.content);
            let value = version_fields.read_expected(0x02, "version integer")?;
            version_fields.finish("version")?;
            let version = parse_small_positive_integer(value.content, "certificate version")?;
            if version > 2 {
                bail!("unsupported Xiaomi certificate version {version}");
            }
        }

        let _serial = tbs_fields.read_expected(0x02, "serialNumber")?;
        let tbs_algorithm = tbs_fields.read_expected(0x30, "TBSCertificate signature")?;
        parse_ecdsa_sha256_algorithm(tbs_algorithm.content)?;

        let issuer = tbs_fields.read_expected(0x30, "issuer")?;
        let validity = tbs_fields.read_expected(0x30, "validity")?;
        let (not_before, not_after) = parse_validity(validity.content)?;
        let subject = tbs_fields.read_expected(0x30, "subject")?;
        let common_name = parse_common_name(subject.content)?;
        let subject_public_key_info = tbs_fields.read_expected(0x30, "subjectPublicKeyInfo")?;
        let public_key = parse_subject_public_key_info(subject_public_key_info.content)?;

        let mut seen_issuer_unique_id = false;
        let mut seen_subject_unique_id = false;
        let mut seen_extensions = false;
        while !tbs_fields.is_finished() {
            let value = tbs_fields.read()?;
            match value.tag {
                0x81 if !seen_issuer_unique_id && !seen_subject_unique_id && !seen_extensions => {
                    seen_issuer_unique_id = true;
                }
                0x82 if !seen_subject_unique_id && !seen_extensions => {
                    seen_subject_unique_id = true;
                }
                0xa3 if !seen_extensions => {
                    // 刻意不将 X.509 扩展解释为信任授权：扩展内容受证书签名保护，
                    // 但当前协议路径仅需校验主体与 SPKI。
                    let mut extension_wrapper = DerReader::new(value.content);
                    let _ = extension_wrapper.read_expected(0x30, "extensions")?;
                    extension_wrapper.finish("extensions wrapper")?;
                    seen_extensions = true;
                }
                _ => bail!("unsupported or out-of-order TBSCertificate field"),
            }
        }

        Ok(Self {
            tbs_der: tbs.full.to_vec(),
            signature_der: signature_der.to_vec(),
            issuer_name_der: issuer.full.to_vec(),
            subject_name_der: subject.full.to_vec(),
            public_key,
            common_name,
            not_before,
            not_after,
        })
    }

    pub fn from_pem(pem: &str) -> anyhow::Result<Self> {
        Self::from_der(&decode_pem_certificate(pem)?)
    }

    pub fn subject(&self) -> anyhow::Result<XiaomiCertificateSubject> {
        let common_name = self
            .common_name
            .as_deref()
            .ok_or_else(|| anyhow!("certificate subject is missing common name"))?;
        XiaomiCertificateSubject::parse(common_name)
    }

    pub fn validity(&self) -> (i64, i64) {
        (self.not_before, self.not_after)
    }

    pub fn is_valid_at(&self, timestamp: i64) -> bool {
        self.not_before <= timestamp && timestamp <= self.not_after
    }

    /// 快速连接附带的证书不能替换之前认证的主体或公钥。
    pub(crate) fn matches_verified_peer(&self, peer: &VerifiedXiaomiPeer) -> anyhow::Result<bool> {
        Ok(self.public_key == peer.public_key && self.subject()? == peer.subject)
    }

    fn verify_signed_by(&self, issuer: &Self) -> anyhow::Result<()> {
        if self.issuer_name_der != issuer.subject_name_der {
            bail!("Xiaomi certificate issuer does not match enrolled level-2 subject");
        }
        let issuer_key = P256VerifyingKey::from_sec1_bytes(&issuer.public_key)
            .context("parse Xiaomi level-2 certificate public key")?;
        let signature = P256Signature::from_der(&self.signature_der)
            .context("parse Xiaomi leaf certificate signature")?;
        issuer_key
            .verify(&self.tbs_der, &signature)
            .map_err(|_| anyhow!("Xiaomi leaf certificate signature verification failed"))
    }
}

/// 返回给 AccountPair 的已验证对端身份。仅允许使用该叶公钥认证对端的临时握手摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedXiaomiPeer {
    pub subject: XiaomiCertificateSubject,
    pub public_key: [u8; P256_PUBLIC_KEY_LEN],
}

pub fn verify_xiaomi_leaf_at(
    leaf_der: &[u8],
    enrolled_level2_der: &[u8],
    timestamp: i64,
) -> anyhow::Result<VerifiedXiaomiPeer> {
    let leaf = XiaomiCertificate::from_der(leaf_der).context("parse Xiaomi peer certificate")?;
    let issuer = XiaomiCertificate::from_der(enrolled_level2_der)
        .context("parse enrolled Xiaomi level-2 certificate")?;
    if !issuer.is_valid_at(timestamp) {
        bail!("enrolled Xiaomi level-2 certificate is not currently valid");
    }
    if !leaf.is_valid_at(timestamp) {
        bail!("Xiaomi peer certificate is not currently valid");
    }
    leaf.verify_signed_by(&issuer)?;
    Ok(VerifiedXiaomiPeer {
        subject: leaf.subject()?,
        public_key: leaf.public_key,
    })
}

pub fn verify_xiaomi_leaf(
    leaf_der: &[u8],
    enrolled_level2_der: &[u8],
) -> anyhow::Result<VerifiedXiaomiPeer> {
    verify_xiaomi_leaf_at(leaf_der, enrolled_level2_der, crate::util::clock::unix_seconds())
}

pub fn decode_pem_certificate(pem: &str) -> anyhow::Result<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    let trimmed = pem.trim();
    let after_begin = trimmed
        .strip_prefix(BEGIN)
        .ok_or_else(|| anyhow!("certificate PEM is missing BEGIN marker"))?;
    let end_index = after_begin
        .find(END)
        .ok_or_else(|| anyhow!("certificate PEM is missing END marker"))?;
    let (body, after_end) = after_begin.split_at(end_index);
    let after_end = &after_end[END.len()..];
    if !after_end.trim().is_empty() {
        bail!("certificate PEM contains trailing data");
    }
    let encoded: String = body.chars().filter(|ch| !ch.is_whitespace()).collect();
    if encoded.is_empty() || encoded.len() > MAX_CERTIFICATE_DER_LEN * 2 {
        bail!("certificate PEM body length is invalid");
    }
    let der = BASE64
        .decode(encoded.as_bytes())
        .context("decode certificate PEM body")?;
    if der.len() > MAX_CERTIFICATE_DER_LEN {
        bail!("certificate DER is too large");
    }
    Ok(der)
}

fn validate_subject_component(label: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty()
        || value.len() > 256
        || value
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    {
        bail!("invalid Xiaomi certificate {label}");
    }
    Ok(())
}

fn validate_pairwise_uid(value: &str) -> anyhow::Result<()> {
    validate_subject_component("pairwise uid", value)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(value)
        .context("decode Xiaomi certificate pairwise uid")?;
    if decoded.len() != 32 || URL_SAFE_NO_PAD.encode(decoded) != value {
        bail!("invalid Xiaomi certificate pairwise uid");
    }
    Ok(())
}

fn parse_ecdsa_sha256_algorithm(content: &[u8]) -> anyhow::Result<()> {
    let mut fields = DerReader::new(content);
    let oid = fields.read_expected(0x06, "signature algorithm OID")?;
    if oid.content != OID_ECDSA_WITH_SHA256 {
        bail!("unsupported Xiaomi certificate signature algorithm");
    }
    if !fields.is_empty() {
        let null = fields.read_expected(0x05, "ECDSA AlgorithmIdentifier NULL")?;
        if !null.content.is_empty() {
            bail!("ECDSA AlgorithmIdentifier NULL parameter must be empty");
        }
    }
    fields.finish("ECDSA AlgorithmIdentifier")
}

fn parse_subject_public_key_info(content: &[u8]) -> anyhow::Result<[u8; P256_PUBLIC_KEY_LEN]> {
    let mut fields = DerReader::new(content);
    let algorithm = fields.read_expected(0x30, "public-key algorithm")?;
    let mut algorithm_fields = DerReader::new(algorithm.content);
    let algorithm_oid = algorithm_fields.read_expected(0x06, "public-key algorithm OID")?;
    if algorithm_oid.content != OID_EC_PUBLIC_KEY {
        bail!("Xiaomi certificate public key is not EC");
    }
    let curve_oid = algorithm_fields.read_expected(0x06, "named-curve OID")?;
    if curve_oid.content != OID_PRIME256V1 {
        bail!("Xiaomi certificate curve is not prime256v1");
    }
    algorithm_fields.finish("EC AlgorithmIdentifier")?;

    let bit_string = fields.read_expected(0x03, "subject public key")?;
    fields.finish("subjectPublicKeyInfo")?;
    let key = parse_bit_string(bit_string.content, "subject public key")?;
    validate_public_key_bytes(key)?;
    let mut output = [0u8; P256_PUBLIC_KEY_LEN];
    output.copy_from_slice(key);
    Ok(output)
}

fn parse_validity(content: &[u8]) -> anyhow::Result<(i64, i64)> {
    let mut fields = DerReader::new(content);
    let not_before = fields.read()?;
    let not_after = fields.read()?;
    fields.finish("validity")?;
    let not_before = parse_der_time(not_before.tag, not_before.content)?;
    let not_after = parse_der_time(not_after.tag, not_after.content)?;
    if not_before > not_after {
        bail!("Xiaomi certificate validity interval is inverted");
    }
    Ok((not_before, not_after))
}

fn parse_der_time(tag: u8, bytes: &[u8]) -> anyhow::Result<i64> {
    anyhow::ensure!(bytes.is_ascii(), "certificate time is not ASCII");
    let text = std::str::from_utf8(bytes).context("certificate time is not ASCII")?;
    let (year, rest) = match tag {
        0x17 if text.len() == 13 && text.ends_with('Z') => {
            let year = parse_decimal(&text[0..2], "UTC year")?;
            let year = if year >= 50 { 1900 + year } else { 2000 + year };
            (year, &text[2..12])
        }
        0x18 if text.len() == 15 && text.ends_with('Z') => (
            parse_decimal(&text[0..4], "generalized year")?,
            &text[4..14],
        ),
        _ => bail!("unsupported DER certificate time encoding"),
    };
    let month = parse_decimal(&rest[0..2], "month")? as u32;
    let day = parse_decimal(&rest[2..4], "day")? as u32;
    let hour = parse_decimal(&rest[4..6], "hour")? as u32;
    let minute = parse_decimal(&rest[6..8], "minute")? as u32;
    let second = parse_decimal(&rest[8..10], "second")? as u32;
    let date = NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| anyhow!("invalid certificate date"))?;
    let datetime = date
        .and_hms_opt(hour, minute, second)
        .ok_or_else(|| anyhow!("invalid certificate time"))?;
    Ok(DateTime::<Utc>::from_naive_utc_and_offset(datetime, Utc).timestamp())
}

fn parse_decimal(value: &str, label: &str) -> anyhow::Result<i32> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid certificate {label}");
    }
    value
        .parse::<i32>()
        .with_context(|| format!("parse certificate {label}"))
}

#[cfg(test)]
mod time_tests {
    use super::parse_der_time;

    #[test]
    fn accepts_ascii_der_time_in_both_encodings() {
        assert_eq!(parse_der_time(0x17, b"700101000000Z").unwrap(), 0);
        assert_eq!(parse_der_time(0x18, b"19700101000000Z").unwrap(), 0);
    }

    #[test]
    fn rejects_non_ascii_and_invalid_calendar_fields() {
        for tag in [0x17, 0x18] {
            assert_eq!(parse_der_time(tag, "非 ASCII 时间".as_bytes()).unwrap_err().to_string(), "certificate time is not ASCII");
        }
        assert!(parse_der_time(0x17, b"250230000000Z").is_err());
    }
}

fn parse_common_name(name_content: &[u8]) -> anyhow::Result<Option<String>> {
    let mut name = DerReader::new(name_content);
    let mut common_name = None;
    while !name.is_finished() {
        let rdn = name.read_expected(0x31, "relative distinguished name")?;
        let mut attributes = DerReader::new(rdn.content);
        if attributes.is_finished() {
            bail!("certificate has an empty relative distinguished name");
        }
        while !attributes.is_finished() {
            let attribute = attributes.read_expected(0x30, "name attribute")?;
            let mut fields = DerReader::new(attribute.content);
            let oid = fields.read_expected(0x06, "name attribute OID")?;
            let value = fields.read()?;
            fields.finish("name attribute")?;
            if oid.content == OID_COMMON_NAME {
                if common_name.is_some() {
                    bail!("certificate subject has multiple common names");
                }
                common_name = Some(parse_directory_string(value.tag, value.content)?);
            }
        }
    }
    Ok(common_name)
}

fn parse_directory_string(tag: u8, content: &[u8]) -> anyhow::Result<String> {
    match tag {
        // UTF8String、PrintableString、IA5String；小米的 idm CN 均为 ASCII。
        0x0c | 0x13 | 0x16 => {
            let value = std::str::from_utf8(content).context("certificate name is not UTF-8")?;
            if !value.is_ascii() {
                bail!("Xiaomi certificate common name must be ASCII");
            }
            Ok(value.to_owned())
        }
        _ => bail!("unsupported certificate directory string type"),
    }
}

fn parse_bit_string<'a>(content: &'a [u8], label: &str) -> anyhow::Result<&'a [u8]> {
    let (&unused_bits, bytes) = content
        .split_first()
        .ok_or_else(|| anyhow!("{label} BIT STRING is empty"))?;
    if unused_bits != 0 {
        bail!("{label} BIT STRING has unused bits");
    }
    if bytes.is_empty() {
        bail!("{label} BIT STRING has no data");
    }
    Ok(bytes)
}

fn parse_small_positive_integer(content: &[u8], label: &str) -> anyhow::Result<u32> {
    if content.is_empty() || content.len() > 5 || content[0] & 0x80 != 0 {
        bail!("invalid {label}");
    }
    if content.len() > 1 && content[0] == 0 && content[1] & 0x80 == 0 {
        bail!("non-canonical {label}");
    }
    let mut value = 0u32;
    for &byte in content {
        value = value
            .checked_shl(8)
            .and_then(|current| current.checked_add(byte as u32))
            .ok_or_else(|| anyhow!("{label} is too large"))?;
    }
    Ok(value)
}

#[derive(Clone, Copy)]
struct DerValue<'a> {
    tag: u8,
    content: &'a [u8],
    full: &'a [u8],
}

struct DerReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> DerReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn is_finished(&self) -> bool {
        self.offset == self.data.len()
    }

    fn is_empty(&self) -> bool {
        self.is_finished()
    }

    fn peek_tag(&self) -> anyhow::Result<u8> {
        self.data
            .get(self.offset)
            .copied()
            .ok_or_else(|| anyhow!("unexpected end of DER"))
    }

    fn read_expected(&mut self, tag: u8, label: &str) -> anyhow::Result<DerValue<'a>> {
        let value = self.read()?;
        if value.tag != tag {
            bail!("{label} has unexpected DER tag {:#04x}", value.tag);
        }
        Ok(value)
    }

    fn read(&mut self) -> anyhow::Result<DerValue<'a>> {
        let start = self.offset;
        let tag = *self
            .data
            .get(self.offset)
            .ok_or_else(|| anyhow!("unexpected end of DER"))?;
        self.offset += 1;
        if tag & 0x1f == 0x1f {
            bail!("high-tag-number DER is unsupported");
        }

        let first_length = *self
            .data
            .get(self.offset)
            .ok_or_else(|| anyhow!("truncated DER length"))?;
        self.offset += 1;
        let length = if first_length & 0x80 == 0 {
            first_length as usize
        } else {
            let count = (first_length & 0x7f) as usize;
            if count == 0 {
                bail!("indefinite DER length is unsupported");
            }
            if count > 4 {
                bail!("DER length is too large");
            }
            let length_bytes = self
                .data
                .get(self.offset..self.offset + count)
                .ok_or_else(|| anyhow!("truncated DER length"))?;
            self.offset += count;
            if length_bytes[0] == 0 {
                bail!("non-canonical DER length");
            }
            let mut length = 0usize;
            for &byte in length_bytes {
                length = length
                    .checked_shl(8)
                    .and_then(|current| current.checked_add(byte as usize))
                    .ok_or_else(|| anyhow!("DER length overflow"))?;
            }
            if length < 128 {
                bail!("non-canonical long DER length");
            }
            length
        };
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| anyhow!("DER length overflow"))?;
        let content = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| anyhow!("truncated DER value"))?;
        self.offset = end;
        Ok(DerValue {
            tag,
            content,
            full: &self.data[start..end],
        })
    }

    fn finish(&self, label: &str) -> anyhow::Result<()> {
        if self.is_finished() {
            Ok(())
        } else {
            bail!("{label} contains trailing DER data")
        }
    }
}


