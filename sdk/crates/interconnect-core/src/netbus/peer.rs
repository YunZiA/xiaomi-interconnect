//! NetBus 设备标识的类型边界。端点只用于连接，不能当成设备身份。

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{fmt, net::SocketAddr};

/// 发现 ID 的规范键；十六进制大小写等价，不透明 ID 保持大小写敏感。
pub fn discovery_key(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(if value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        value.to_ascii_uppercase()
    } else {
        value.to_string()
    })
}

pub fn same_discovery_id(a: &str, b: &str) -> bool {
    discovery_key(a).is_some_and(|key| discovery_key(b).as_ref() == Some(&key))
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ShortDeviceId([u8; 4]);

impl ShortDeviceId {
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    pub const fn to_bytes(self) -> [u8; 4] {
        self.0
    }

    /// 接受线路上的短 ID 或完整 SHA-256 十六进制摘要，不将摘要解释为 Base64。
    pub fn from_hex(value: &str) -> Option<Self> {
        let value = value.trim();
        if !matches!(value.len(), 8 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut bytes = [0; 4];
        hex::decode_to_slice(&value[..8], &mut bytes).ok()?;
        Some(Self(bytes))
    }

    /// 证书 DID 的 Base64URL 表示；不对已解码的摘要再次哈希。
    pub fn from_cert_did(value: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(value.trim()).ok()?;
        Some(Self(bytes.get(..4)?.try_into().ok()?))
    }

    /// 仅在兼容旧字符串业务 API 时识别已知证书 DID 长度。
    pub fn from_legacy(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::from_hex(value).or_else(|| {
            // 旧式短 Base64 标识与不透明业务键可能同长；含分隔符的短字符串必须在证书边界显式解码。
            if value.len() == 43
                || (value.len() == 12 && value.bytes().all(|b| b.is_ascii_alphanumeric()))
            {
                Self::from_cert_did(value)
            } else {
                None
            }
        })
    }
}

impl fmt::Display for ShortDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", hex::encode_upper(self.0))
    }
}

/// 已认证对端的业务路由身份。证书 DID 保留原始大小写；网络端点不是路由键。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerIdentity {
    pub short_id: ShortDeviceId,
    pub cert_did: String,
    pub endpoint: Option<SocketAddr>,
}

impl PeerIdentity {
    /// 必须在证书验证完成后调用。优先使用线路公布的短 ID，缺失时由证书 DID 提取。
    pub fn from_authenticated(
        wire_device_id: Option<&str>,
        cert_did: &str,
        endpoint: Option<SocketAddr>,
    ) -> Option<Self> {
        let short_id = wire_device_id
            .and_then(ShortDeviceId::from_hex)
            .or_else(|| ShortDeviceId::from_cert_did(cert_did))?;
        Some(Self {
            short_id,
            cert_did: cert_did.to_owned(),
            endpoint,
        })
    }

    pub fn matches(&self, device_id: &str) -> bool {
        device_id.trim() == self.cert_did
            || ShortDeviceId::from_legacy(device_id) == Some(self.short_id)
    }
}

/// 仅接受可识别的短 ID 或证书标识，不透明业务键不能作为认证路由键。
pub fn short_peer_key(value: &str) -> Option<String> {
    ShortDeviceId::from_legacy(value).map(|id| id.to_string())
}

/// 保留旧业务 API 的不透明测试键及端点字符串，避免将其误识别为证书 DID。
pub fn canonical_peer_key(value: &str) -> String {
    short_peer_key(value).unwrap_or_else(|| value.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_hex_digest_and_certificate_have_the_same_key() {
        let mut digest = [0x42; 32];
        digest[..4].copy_from_slice(&[0x12, 0x34, 0xab, 0xcd]);
        let did = URL_SAFE_NO_PAD.encode(digest);
        let expected = "1234ABCD";
        assert_eq!(canonical_peer_key("1234abcd"), expected);
        assert_eq!(canonical_peer_key(&hex::encode(digest)), expected);
        assert_eq!(canonical_peer_key(&did), expected);
        let identity = PeerIdentity::from_authenticated(None, &did, None).unwrap();
        assert!(identity.matches(&hex::encode(digest)));
        assert!(!identity.matches("198.51.100.1"));
    }

    #[test]
    fn endpoint_and_placeholder_do_not_become_device_ids() {
        for value in ["198.51.100.1", "xiaomi-peer", "test_peer_A"] {
            assert!(ShortDeviceId::from_legacy(value).is_none());
            assert_eq!(canonical_peer_key(value), value);
        }
        assert_ne!(
            canonical_peer_key("TEST_PHONE_A"),
            canonical_peer_key("TEST_PHONE_B")
        );
    }
}
