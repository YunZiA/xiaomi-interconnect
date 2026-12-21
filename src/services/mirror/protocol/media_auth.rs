//! 投屏信令材料与媒体鉴权使用的字节边界，不把二进制密钥当作文本。

use interconnect_core::sdk::{ChannelLeaseKey, DeliveryReceipt, DeliveryState};
use p256::{elliptic_curve::Generate, pkcs8::{DecodePublicKey, EncodePublicKey}, PublicKey, SecretKey};

/// 只在当前屏幕会话内使用；不能序列化为状态快照或写入日志。
#[derive(Clone, PartialEq, Eq, Default)]
pub struct MiPlayCallKey {
    pub aes_key: Vec<u8>,
    pub aes_iv: Vec<u8>,
    pub auth_key: Vec<u8>,
}

impl std::fmt::Debug for MiPlayCallKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MiPlayCallKey(..)")
    }
}

impl MiPlayCallKey {
    /// 此入口只返回直接提供的密钥对，不能将公钥解释为媒体密钥。
    pub fn from_json_str(raw: &str) -> Option<Self> {
        match MediaAuthSignal::parse(raw)? {
            MediaAuthSignal::Direct(key) => Some(key),
            MediaAuthSignal::PublicKey(_) => None,
        }
    }
}

pub(super) enum MediaAuthSignal {
    Direct(MiPlayCallKey),
    PublicKey(PublicKey),
}

impl MediaAuthSignal {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let val: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
        let obj = val.as_object()?;
        if let Some(value) = obj.get("keyBytes") {
            let arr = value.as_array()?;
            let bytes = arr.iter().map(|item| {
                let n = item.as_i64()?;
                (-128..=255).contains(&n).then_some(n as u8)
            }).collect::<Option<Vec<_>>>()?;
            let iv = match bytes.len() {
                32 => &bytes[16..32],
                33 if bytes[16] == 0 => &bytes[17..33],
                _ => {
                    if let Ok(key) = PublicKey::from_public_key_der(&bytes) {
                        return Some(Self::PublicKey(key));
                    }
                    tracing::warn!(material_bytes = bytes.len(), "投屏密钥信令格式不受支持");
                    return None;
                }
            };
            tracing::debug!(material_bytes = bytes.len(), "投屏收到定长字节密钥对");
            return Some(Self::Direct(MiPlayCallKey {
                aes_key: bytes[..16].to_vec(),
                aes_iv: iv.to_vec(),
                auth_key: bytes[..16].to_vec(),
            }));
        }
        let text_field = |name, alias| obj.get(name).or_else(|| obj.get(alias))
            .and_then(serde_json::Value::as_str).map(str::as_bytes);
        let aes_key = text_field("aesKey", "aes_key").unwrap_or_default();
        let auth_key = text_field("authKey", "auth_key").unwrap_or(aes_key);
        if aes_key.is_empty() && auth_key.is_empty() { return None; }
        Some(Self::Direct(MiPlayCallKey {
            aes_key: if aes_key.is_empty() { auth_key } else { aes_key }.to_vec(),
            aes_iv: text_field("aesIv", "aes_iv").unwrap_or_default().to_vec(),
            auth_key: auth_key.to_vec(),
        }))
    }
}

/// `SinkKeyHolder` 的公钥应答：每次协商使用新私钥，并只返回公开编码及共享材料。
/// 在已认证 cast 租约上使用；ECDH 本身不证明正在与哪台设备通信。
pub(super) fn answer_public_offer(peer: &PublicKey) -> anyhow::Result<(String, MiPlayCallKey)> {
    let local = SecretKey::generate_from_rng(&mut rand::rng());
    let local_der = local.public_key().to_public_key_der()?;
    let shared = p256::ecdh::diffie_hellman(local.to_nonzero_scalar(), peer.as_affine());
    let bytes = shared.raw_secret_bytes();
    let public_octets: Vec<i8> = local_der.as_bytes().iter().map(|&b| b as i8).collect();
    Ok((serde_json::json!({"keyBytes": public_octets}).to_string(), MiPlayCallKey {
        aes_key: bytes[..16].to_vec(),
        aes_iv: bytes[16..].to_vec(),
        auth_key: bytes[..16].to_vec(),
    }))
}

/// 公钥协商材料必须等本端应答由原认证租约实际提交，不能以排队成功启动媒体。
#[derive(Clone)]
pub(super) struct SignaledMediaAuth {
    pub(super) key: MiPlayCallKey,
    pub(super) exchange: Option<(PublicKey, DeliveryReceipt)>,
}

impl std::fmt::Debug for SignaledMediaAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignaledMediaAuth(..)")
    }
}

impl SignaledMediaAuth {
    pub(super) fn ready_key(&self, lease: Option<ChannelLeaseKey>) -> Option<MiPlayCallKey> {
        if let Some((_, receipt)) = &self.exchange {
            if lease.is_none() || receipt.snapshot().state != DeliveryState::Submitted || receipt.claimed_lease() != lease {
                return None;
            }
        }
        Some(self.key.clone())
    }

    pub(super) fn cancel_queued_reply(&self) {
        if let Some((_, receipt)) = &self.exchange { receipt.cancel_queued(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_pair_preserves_signed_and_non_utf8_octets_with_or_without_separator() {
        let key = [0xfe, 0x80, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0];
        let iv = [0, 0xff, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0];
        for separator in [false, true] {
            let mut values: Vec<_> = key.into_iter().map(|b| b as i8).collect();
            if separator { values.push(0); }
            values.extend(iv.into_iter().map(|b| b as i8));
            let material = MiPlayCallKey::from_json_str(&serde_json::json!({"keyBytes": values}).to_string()).unwrap();
            assert_eq!(material.auth_key, key);
            assert_eq!(material.aes_key, key);
            assert_eq!(material.aes_iv, iv);
        }
    }

    #[test]
    fn malformed_or_unrecognized_binary_material_is_not_reinterpreted_as_a_key() {
        for bytes in [vec![0; 31], vec![1; 33], vec![0; 91], vec![256; 32], vec![-129; 32]] {
            let wire = serde_json::json!({"keyBytes": bytes, "authKey": "fixture-text"});
            assert!(MiPlayCallKey::from_json_str(&wire.to_string()).is_none());
        }
    }
}
