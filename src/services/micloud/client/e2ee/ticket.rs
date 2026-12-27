//! 可信设备验证票据。每次验证独立生成一次性 RSA 密钥对，只有公钥随请求发送。
//! 分区公钥表来自小米互联服务 4.0.5 的 E2EE SDK 2.0.0，只含服务端公开的 PKCS#1 公钥。

use super::{decode, number, Secret, Versions};
use aes_gcm::{
    aead::{Aead, Payload},
    Aes128Gcm, Aes256Gcm, KeyInit,
};
use anyhow::{ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64},
    Engine,
};
use rsa::{
    pkcs1::{DecodeRsaPublicKey, EncodeRsaPublicKey, LineEnding},
    Oaep, RsaPrivateKey, RsaPublicKey,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

pub(super) struct Exchange {
    private: RsaPrivateKey,
    public: String,
    uid: u64,
}

pub(super) enum Proof<'a> {
    Captcha(&'a str),
    Token(&'a str, u64),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrantedKey {
    app_key_version: Value,
    app_key: String,
}

impl Drop for GrantedKey {
    fn drop(&mut self) {
        self.app_key.zeroize();
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    app_key: Vec<GrantedKey>,
    #[serde(default)]
    encrypt_token: String,
}

pub(super) struct Page {
    pub keys: Versions,
    pub token: Zeroizing<String>,
}

fn server_key(zone: u64) -> Result<RsaPublicKey> {
    let pins: std::collections::BTreeMap<u64, &str> =
        serde_json::from_str(include_str!("zone_public_keys.json"))?;
    let der = STANDARD.decode(pins.get(&zone).context("不支持的云服务授权分区")?)?;
    Ok(RsaPublicKey::from_pkcs1_der(&der)?)
}

impl Exchange {
    pub(super) fn new(uid: u64) -> Result<Self> {
        let private = RsaPrivateKey::new(&mut rand::rng(), 2048)?;
        let public = private.to_public_key().to_pkcs1_pem(LineEnding::LF)?;
        Ok(Self {
            private,
            public,
            uid,
        })
    }

    pub(super) fn request(&self, info: &Value, namespace: &str, proof: Proof<'_>) -> Result<Value> {
        let zone = number(&info["zone"])?;
        self.seal(info, namespace, proof, zone, &server_key(zone)?)
    }

    fn seal(
        &self,
        info: &Value,
        namespace: &str,
        proof: Proof<'_>,
        zone: u64,
        server: &RsaPublicKey,
    ) -> Result<Value> {
        let nonce = &info["nonce"];
        ensure!(
            nonce.is_u64() || nonce.as_str().is_some_and(|s| !s.is_empty()),
            "缺少授权随机数"
        );
        let sign_zone = number(&info["serverSignZone"])?;
        let mut body = json!({
            "hsid": 2, "appId": "micloud", "nameSpace": namespace, "shaType": "SHA1",
            "clientSecureLevel": 900000, "nonce": nonce, "tpubString": self.public
        });
        let mut ticket = json!({
            "hsid": 2, "userId": self.uid, "clientSecureLevel": 900000, "tag": "1",
            "nonce": nonce, "serverSignZone": sign_zone, "tpubString": self.public
        });
        let mut fields = vec!["hsid", "userId", "clientSecureLevel"];
        let (name, secret, out) = match proof {
            Proof::Captcha(code) => {
                fields.push("tag");
                ("captchaCode", code, "clientTicket")
            }
            Proof::Token(token, cursor) => {
                fields.extend(["nonce", "serverSignZone"]);
                body["lastAppKeyVersion"] = json!(cursor);
                ("encryptToken", token, "clientTokenTicket")
            }
        };
        fields.extend(["tpubString", name]);
        let mut digest = Sha256::new();
        for field in &fields[..fields.len() - 1] {
            let value = &ticket[*field];
            if let Some(text) = value.as_str() {
                digest.update(text.as_bytes());
            } else {
                digest.update(value.to_string());
            }
            digest.update(b"~");
        }
        digest.update(secret);
        ticket["clientSign"] = json!(B64.encode(digest.finalize()));
        ticket["clientSignField"] = json!(fields);
        ticket[name] = json!(secret);
        let payload = Zeroizing::new(serde_json::to_vec(&ticket)?);
        if let Value::String(s) = &mut ticket[name] {
            s.zeroize();
        }
        let key = Zeroizing::new(rand::random::<[u8; 32]>());
        let iv = rand::random::<[u8; 12]>();
        let aad = rand::random::<[u8; 16]>();
        let encrypted = Aes256Gcm::new((&*key).into())
            .encrypt(
                (&iv).into(),
                Payload {
                    msg: &payload,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("无法生成授权票据"))?;
        let wrapped = server.encrypt(&mut rand::rng(), Oaep::<Sha1>::new(), key.as_slice())?;
        body[out] = json!([
            zone.to_string(),
            B64.encode(wrapped),
            B64.encode(iv),
            B64.encode(encrypted),
            B64.encode(aad)
        ]
        .join("~"));
        Ok(body)
    }

    pub(super) fn open(&self, response: &Value, field: &str) -> Result<Page> {
        let read = |name: &str| decode(response[name].as_str().context("授权响应不完整")?);
        let wrapped = read("tephemeralKey")?;
        let iv = read("ephemeralKeyIv")?;
        let aad = read("ephemeralKeyAad")?;
        let encrypted = read(field)?;
        let key = Secret::new(self.private.decrypt_blinded(
            &mut rand::rng(),
            Oaep::<Sha1>::new(),
            &wrapped,
        )?);
        let payload = Payload {
            msg: &encrypted,
            aad: &aad,
        };
        use aes_gcm::{aead::consts::U16, AesGcm};
        macro_rules! decrypt {
            ($cipher:ty) => {
                <$cipher>::new_from_slice(&key)?.decrypt(iv.as_slice().try_into()?, payload)
            };
        }
        let plain = Secret::new(
            match (key.len(), iv.len()) {
                (16, 12) => decrypt!(Aes128Gcm),
                (32, 12) => decrypt!(Aes256Gcm),
                (16, 16) => decrypt!(AesGcm<aes::Aes128, U16>),
                (32, 16) => decrypt!(AesGcm<aes::Aes256, U16>),
                _ => anyhow::bail!("授权密钥或随机数长度错误"),
            }
            .map_err(|_| anyhow::anyhow!("授权响应认证失败"))?,
        );
        let grant: Grant =
            serde_json::from_slice(&plain).map_err(|_| anyhow::anyhow!("授权响应解析失败"))?;
        let token = Zeroizing::new(grant.encrypt_token);
        let mut keys = Versions::new();
        for granted in grant.app_key {
            let version = number(&granted.app_key_version)?;
            let key = Secret::new(decode(&granted.app_key)?);
            ensure!(
                version > 0 && matches!(key.len(), 16 | 24 | 32),
                "云密钥格式错误"
            );
            ensure!(keys.insert(version, key).is_none(), "重复的云密钥版本");
        }
        Ok(Page { keys, token })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_pins_are_parseable_and_unknown_zones_are_rejected() {
        let pins: std::collections::BTreeMap<u64, &str> =
            serde_json::from_str(include_str!("zone_public_keys.json")).unwrap();
        assert!(!pins.is_empty());
        for zone in pins.keys() {
            server_key(*zone).unwrap();
        }
        assert!(server_key(0).is_err());
    }

    #[test]
    fn captcha_and_token_envelopes_roundtrip_only_with_bound_metadata() -> Result<()> {
        let exchange = Exchange::new(42)?;
        let public = exchange.private.to_public_key();
        let info = json!({"zone":0, "nonce":"fixture-nonce", "serverSignZone":1});
        for (proof, field, param, secret) in [
            (
                Proof::Captcha("012345"),
                "clientTicket",
                "captchaCode",
                "012345",
            ),
            (
                Proof::Token("fixture-token", 3),
                "clientTokenTicket",
                "encryptToken",
                "fixture-token",
            ),
        ] {
            let request = exchange.seal(&info, "gallery", proof, 0, &public)?;
            assert!(request.get(param).is_none());
            let parts: Vec<_> = request[field].as_str().unwrap().split('~').collect();
            assert_eq!(parts.len(), 5);
            let key = exchange.private.decrypt_blinded(
                &mut rand::rng(),
                Oaep::<Sha1>::new(),
                &decode(parts[1])?,
            )?;
            let cipher = Aes256Gcm::new_from_slice(&key)?;
            let iv: [u8; 12] = decode(parts[2])?.try_into().unwrap();
            let aad = decode(parts[4])?;
            let decrypted = cipher
                .decrypt(
                    (&iv).into(),
                    Payload {
                        msg: &decode(parts[3])?,
                        aad: &aad,
                    },
                )
                .unwrap();
            let ticket: Value = serde_json::from_slice(&decrypted)?;
            assert_eq!(ticket[param], secret);
            let suffix = if param == "captchaCode" {
                "1"
            } else {
                "fixture-nonce~1"
            };
            let signed = format!("2~42~900000~{suffix}~{}~{secret}", exchange.public);
            assert_eq!(ticket["clientSign"], B64.encode(Sha256::digest(signed)));
        }
        let key = rand::random::<[u8; 32]>();
        let iv = rand::random::<[u8; 12]>();
        let wrapped = public.encrypt(&mut rand::rng(), Oaep::<Sha1>::new(), &key)?;
        let fixture = "fixture-token";
        let msg = json!({"appKey":[{"appKeyVersion":3, "appKey":B64.encode([9;32])}],"encryptToken":fixture}).to_string();
        let cipher = Aes256Gcm::new((&key).into());
        let encrypted = cipher
            .encrypt(
                (&iv).into(),
                Payload {
                    msg: msg.as_bytes(),
                    aad: b"fixture",
                },
            )
            .unwrap();
        let mut data = json!({"ephemeralKeyIv":B64.encode(iv),"ephemeralKeyAad":B64.encode("fixture"),
            "tephemeralKey":B64.encode(wrapped), "tokenAppkeyTicket":B64.encode(encrypted)});
        let page = exchange.open(&data, "tokenAppkeyTicket")?;
        assert_eq!(page.keys[&3].as_slice(), &[9; 32]);
        assert_eq!(page.token.as_str(), "fixture-token");
        data["ephemeralKeyAad"] = json!(B64.encode("different"));
        assert!(exchange.open(&data, "tokenAppkeyTicket").is_err());
        Ok(())
    }
}
