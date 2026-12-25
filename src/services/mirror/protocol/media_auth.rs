//! 投屏信令材料与媒体鉴权使用的字节边界，不把二进制密钥当作文本。

use interconnect_core::sdk::{ChannelLeaseKey, DeliveryReceipt, DeliveryState};
use p256::{elliptic_curve::Generate, pkcs8::{DecodePublicKey, EncodePublicKey}, PublicKey, SecretKey};

/// 手机端公钥要约的线路编码。应答沿用要约的编码，避免不同 Java 实现对字节数组符号的差异。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PublicKeyEncoding {
    Der { signed_values: bool },
    Sec1 { signed_values: bool },
}

/// 投屏鉴权信令的脱敏观测值。只允许记录字段名、长度和解析状态。
#[derive(Clone, Debug, Default)]
pub(super) struct MediaAuthDiagnostics {
    pub(super) value_kind: &'static str,
    pub(super) payload_len: usize,
    pub(super) field_names: String,
    pub(super) key_bytes_len: Option<usize>,
    pub(super) key_bytes_signed: Option<bool>,
    pub(super) parse_result: &'static str,
}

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
            MediaAuthSignal::PublicKey(_, _) => None,
        }
    }
}

pub(super) enum MediaAuthSignal {
    Direct(MiPlayCallKey),
    PublicKey(PublicKey, PublicKeyEncoding),
}

impl MediaAuthSignal {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        Self::parse_for_display(raw, false)
    }

    pub(super) fn parse_for_display(raw: &str, mac_display: bool) -> Option<Self> {
        Self::decode(raw, mac_display).0
    }

    pub(super) fn parse_with_diagnostics(raw: &str) -> (Option<Self>, MediaAuthDiagnostics) {
        Self::decode(raw, false)
    }

    fn decode(raw: &str, mac_display: bool) -> (Option<Self>, MediaAuthDiagnostics) {
        let mut diagnostics = MediaAuthDiagnostics {
            value_kind: "string",
            payload_len: raw.len(),
            parse_result: "invalid_json",
            ..Default::default()
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
            return (None, diagnostics);
        };
        let Some(obj) = val.as_object() else {
            diagnostics.parse_result = "json_not_object";
            return (None, diagnostics);
        };
        let mut field_names = obj.keys().take(16).cloned().collect::<Vec<_>>();
        field_names.sort_unstable();
        diagnostics.field_names = field_names.join(",");
        let key_field = obj.get("keyBytes").or_else(|| obj.get("key_bytes"));
        if let Some(value) = key_field {
            // 手机妙享 18.06.01 的 Display 与 MirrorCallService 共用事件 23。
            // 后者携带通话端点，不能抢占屏幕的待绑定材料，也不能向其回送屏幕公钥。
            if obj.get("port").is_some_and(|port| port.as_u64() != Some(0))
                || obj.get("p2pIp").is_some_and(|ip| !ip.is_null() && ip.as_str() != Some(""))
            {
                diagnostics.parse_result = "call_endpoint";
                return (None, diagnostics);
            }
            let Some((bytes, signed_values)) = decode_byte_array(value) else {
                diagnostics.parse_result = "key_bytes_not_array";
                return (None, diagnostics);
            };
            diagnostics.key_bytes_len = Some(bytes.len());
            diagnostics.key_bytes_signed = Some(signed_values);
            // 妙享 18.06.01 的 AppleCastHelper 分支由 Display.sendKeyBytes 在加密
            // cast 通道内直接下发外部媒体参数。port=0 表示显示，非零端口属于通话。
            // 仅接受该分支明确的完整编码，其他平台和无端口的公钥仍走双向协商。
            let external = mac_display && obj.get("port").and_then(|p| p.as_u64()) == Some(0)
                && signed_values && bytes.len() == 91 && PublicKey::from_public_key_der(&bytes).is_ok();
            let iv = match bytes.len() {
                32 => &bytes[16..32],
                33 if bytes[16] == 0 => &bytes[17..33],
                _ if external => &bytes[16..32],
                _ => {
                    if let Ok(key) = PublicKey::from_public_key_der(&bytes) {
                        diagnostics.parse_result = "public_key_der";
                        return (Some(Self::PublicKey(key, PublicKeyEncoding::Der { signed_values })), diagnostics);
                    }
                    if let Ok(key) = PublicKey::from_sec1_bytes(&bytes) {
                        diagnostics.parse_result = "public_key_sec1";
                        return (Some(Self::PublicKey(key, PublicKeyEncoding::Sec1 { signed_values })), diagnostics);
                    }
                    tracing::warn!(material_bytes = bytes.len(), "投屏密钥信令格式不受支持");
                    diagnostics.parse_result = "unsupported_key_bytes";
                    return (None, diagnostics);
                }
            };
            tracing::debug!(material_bytes = bytes.len(), "投屏收到定长字节密钥对");
            diagnostics.parse_result = "direct_key_bytes";
            return (Some(Self::Direct(MiPlayCallKey {
                aes_key: bytes[..16].to_vec(),
                aes_iv: iv.to_vec(),
                auth_key: bytes[..16].to_vec(),
            })), diagnostics);
        }
        let text_field = |name, alias| obj.get(name).or_else(|| obj.get(alias))
            .and_then(serde_json::Value::as_str).map(str::as_bytes);
        let aes_key = text_field("aesKey", "aes_key").unwrap_or_default();
        let auth_key = text_field("authKey", "auth_key").unwrap_or(aes_key);
        if aes_key.is_empty() && auth_key.is_empty() {
            diagnostics.parse_result = "missing_key_fields";
            return (None, diagnostics);
        }
        diagnostics.parse_result = "direct_text_fields";
        (Some(Self::Direct(MiPlayCallKey {
            aes_key: if aes_key.is_empty() { auth_key } else { aes_key }.to_vec(),
            aes_iv: text_field("aesIv", "aes_iv").unwrap_or_default().to_vec(),
            auth_key: auth_key.to_vec(),
        })), diagnostics)
    }

    pub(super) fn diagnostics(raw: &str) -> MediaAuthDiagnostics {
        Self::parse_with_diagnostics(raw).1
    }
}

fn decode_byte_array(value: &serde_json::Value) -> Option<(Vec<u8>, bool)> {
    let arr = value.as_array()?;
    let mut signed_values = false;
    let bytes = arr.iter().map(|item| {
        let n = item.as_i64()?;
        if n < 0 { signed_values = true; }
        (-128..=255).contains(&n).then_some(n as u8)
    }).collect::<Option<Vec<_>>>()?;
    Some((bytes, signed_values))
}
/// `SinkKeyHolder` 的公钥应答：每次协商使用新私钥，并只返回公开编码及共享材料。
/// 在已认证 cast 租约上使用；ECDH 本身不证明正在与哪台设备通信。
pub(super) fn answer_public_offer(
    peer: &PublicKey,
    encoding: PublicKeyEncoding,
) -> anyhow::Result<(String, MiPlayCallKey)> {
    let local = SecretKey::generate_from_rng(&mut rand::rng());
    let local_der = local.public_key().to_public_key_der()?;
    let shared = p256::ecdh::diffie_hellman(local.to_nonzero_scalar(), peer.as_affine());
    let bytes = shared.raw_secret_bytes();
    let public_bytes = match encoding {
        PublicKeyEncoding::Der { .. } => local_der.as_bytes().to_vec(),
        PublicKeyEncoding::Sec1 { .. } => local.public_key().to_sec1_bytes().to_vec(),
    };
    let public_octets = match encoding {
        PublicKeyEncoding::Der { signed_values: true }
        | PublicKeyEncoding::Sec1 { signed_values: true } => {
            public_bytes.iter().map(|&b| serde_json::Value::from(b as i8)).collect::<Vec<_>>()
        }
        PublicKeyEncoding::Der { signed_values: false }
        | PublicKeyEncoding::Sec1 { signed_values: false } => {
            public_bytes.iter().map(|&b| serde_json::Value::from(b)).collect::<Vec<_>>()
        }
    };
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

    #[test]
    fn call_endpoint_is_not_a_display_offer() {
        let key = SecretKey::generate_from_rng(&mut rand::rng())
            .public_key().to_public_key_der().unwrap();
        let mut payload = serde_json::json!({"port": 0, "keyBytes": key.as_bytes()});
        assert!(matches!(MediaAuthSignal::parse(&payload.to_string()), Some(MediaAuthSignal::PublicKey(..))));
        for port in [serde_json::json!(12345), serde_json::json!(-1), serde_json::json!("0")] {
            payload["port"] = port;
            assert!(MediaAuthSignal::parse(&payload.to_string()).is_none());
        }
        payload["port"] = serde_json::json!(0);
        payload["p2pIp"] = serde_json::json!("example.invalid");
        assert!(MediaAuthSignal::parse(&payload.to_string()).is_none());
    }

    #[test]
    fn public_key_offer_preserves_sec1_and_unsigned_array_encoding() {
        let secret = SecretKey::generate_from_rng(&mut rand::rng());
        let public = secret.public_key();
        let octets = public.to_sec1_bytes().iter().map(|byte| serde_json::Value::from(*byte)).collect::<Vec<_>>();
        let raw = serde_json::json!({"keyBytes": octets}).to_string();
        let (signal, diagnostics) = MediaAuthSignal::parse_with_diagnostics(&raw);
        assert_eq!(diagnostics.parse_result, "public_key_sec1");
        assert_eq!(diagnostics.key_bytes_len, Some(65));
        assert_eq!(diagnostics.key_bytes_signed, Some(false));
        let MediaAuthSignal::PublicKey(peer, encoding) = signal.unwrap() else { panic!("应解析为 SEC1 公钥") };
        let (reply, _) = answer_public_offer(&peer, encoding).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let values = reply["keyBytes"].as_array().unwrap();
        assert_eq!(values.len(), 65);
        assert!(values.iter().all(|value| value.as_i64().is_some_and(|n| n >= 0)));
    }
}
