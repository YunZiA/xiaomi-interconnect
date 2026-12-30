//! MiTrustService QuickAuth Side-A 加密、公钥编码与 TLV 组包原语。
//!
//! 字节布局严格对齐 macOS `MiTrustService.framework` 与手机端 `com.xiaomi.trustservice`
//!（`g.java` / `k.java`）：整数统一小端序，RSA 模数与指数大端序，签名算法为
//! `RSASSA-PKCS1-v1_5` + `SHA-256`。

use aes::cipher::{Block, BlockCipherEncrypt, KeyInit};
use aes::Aes256;
use anyhow::{bail, ensure, Context, Result};
use hmac::{Hmac, Mac};
use rsa::pkcs1v15::SigningKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha2::{Digest, Sha256};

/// QuickAuth `identityPubkeyA` 外层 TLV 标签（Apple / 桌面 RSA-2048 公钥：`0x30 | 0x03`）。
pub(crate) const TLV_TAG_IDENTITY_PUBKEY_RSA_APPLE: u32 = 0x33;

/// `auth_token_A` / `auth_token_B` 内部单字节 TLV 标签。
pub(crate) const TOKEN_TAG_SIGNATURE: u8 = 0x01;
pub(crate) const TOKEN_TAG_SHARED_AUTH_ID_A: u8 = 0x10;
pub(crate) const TOKEN_TAG_STRENGTH: u8 = 0x11;
pub(crate) const TOKEN_TAG_CHALLENGE: u8 = 0x12;
pub(crate) const TOKEN_TAG_SIGNER_TYPE: u8 = 0x13;

/// Apple / 桌面签名器类型标识（`MiTrustService` 构造常量 `0x30`）。
pub(crate) const SIGNER_TYPE_APPLE: u8 = 0x30;

/// RSA-2048 裸公钥编码固定长度：`4(mod_len) + 256(mod) + 4(exp_len) + 3(exp) = 267` 字节。
pub(crate) const RAW_RSA2048_PUBKEY_LEN: usize = 267;

/// 按账号与本机设备标识派生稳定的 32 字节 `shared_auth_id_A`。
pub(crate) fn derive_shared_auth_id_a(account_uid: &str, local_device_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(account_uid.as_bytes());
    hasher.update(b":");
    hasher.update(local_device_id.as_bytes());
    hasher.update(b":xiaomi_interconnect_quickauth_v1");
    hasher.finalize().into()
}

/// 将 RSA-2048 公钥编码为官方 `transRSAPubkey` 的 267 字节裸格式：
/// `256u32_le || modulus_256_be || 3u32_le || exponent_3_be`。
pub(crate) fn encode_raw_rsa_pubkey(pubkey: &RsaPublicKey) -> Result<Vec<u8>> {
    let n_raw = pubkey.n().to_be_bytes();
    let n_trimmed = strip_leading_zeros(&n_raw);
    ensure!(
        !n_trimmed.is_empty() && n_trimmed.len() <= 256,
        "RSA 模数长度非法：{} 字节",
        n_trimmed.len()
    );
    let mut modulus = [0u8; 256];
    modulus[256 - n_trimmed.len()..].copy_from_slice(n_trimmed);

    let e_raw = pubkey.e().to_be_bytes();
    let e_trimmed = strip_leading_zeros(&e_raw);
    ensure!(
        e_trimmed.len() == 3,
        "RSA 公钥指数长度非法：期望 3 字节，实际 {} 字节",
        e_trimmed.len()
    );

    let mut out = Vec::with_capacity(RAW_RSA2048_PUBKEY_LEN);
    out.extend_from_slice(&256u32.to_le_bytes());
    out.extend_from_slice(&modulus);
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(e_trimmed);
    debug_assert_eq!(out.len(), RAW_RSA2048_PUBKEY_LEN);
    Ok(out)
}

/// 计算 `577` 状态响应所需的 `pubkey_hash_A`：对 267 字节裸公钥（不含 `0x33` TLV 头部）求 SHA-256。
pub(crate) fn pubkey_hash_a(pubkey: &RsaPublicKey) -> Result<[u8; 32]> {
    let raw = encode_raw_rsa_pubkey(pubkey)?;
    Ok(Sha256::digest(&raw).into())
}

/// 将 RSA-2048 公钥封装为 `547` 绑定载荷所需的 275 字节 `identityPubkeyA` TLV：
/// `0x33u32_le || 267u32_le || raw_267_bytes`。
pub(crate) fn encode_identity_pubkey_tlv(pubkey: &RsaPublicKey) -> Result<Vec<u8>> {
    let raw = encode_raw_rsa_pubkey(pubkey)?;
    let mut out = Vec::with_capacity(8 + raw.len());
    out.extend_from_slice(&TLV_TAG_IDENTITY_PUBKEY_RSA_APPLE.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&raw);
    Ok(out)
}

/// AES-256-ECB + PKCS#7 填充加密（对应 `MiTrustService::aesEncrypt` 与 `k.java` `AES/ECB/PKCS5Padding`）。
pub(crate) fn aes_256_ecb_pkcs7_encrypt(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new_from_slice(key).expect("32 字节 AES-256 密钥有效");
    let pad_len = 16 - (plaintext.len() % 16);
    let mut buf = Vec::with_capacity(plaintext.len() + pad_len);
    buf.extend_from_slice(plaintext);
    buf.resize(plaintext.len() + pad_len, pad_len as u8);
    for chunk in buf.chunks_exact_mut(16) {
        let mut block = Block::<Aes256>::default();
        block.copy_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    buf
}

/// 测试辅助：AES-256-ECB + PKCS#7 解密，用于模拟手机端 `k.java:t()` 校验。
#[cfg(test)]
pub(crate) fn aes_256_ecb_pkcs7_decrypt(key: &[u8; 32], ciphertext: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::BlockCipherDecrypt;
    ensure!(
        !ciphertext.is_empty() && ciphertext.len() % 16 == 0,
        "AES-ECB 密文长度不是 16 的倍数"
    );
    let cipher = Aes256::new_from_slice(key).expect("32 字节 AES-256 密钥有效");
    let mut out = ciphertext.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        let mut block = Block::<Aes256>::default();
        block.copy_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    let pad = *out.last().context("明文为空")? as usize;
    ensure!(pad >= 1 && pad <= 16 && pad <= out.len(), "PKCS#7 填充非法");
    ensure!(
        out[out.len() - pad..].iter().all(|&b| b as usize == pad),
        "PKCS#7 填充字节不一致"
    );
    out.truncate(out.len() - pad);
    Ok(out)
}

/// 计算 HMAC-SHA256（32 字节）。
pub(crate) fn hmac_sha256(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC-SHA256 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// 解析手机端 `auth_token_B` TLV，提取 `tag == 0x12` 的挑战字节。
///
/// 格式：`count: u8`，随后重复 `count` 次 `(tag: u8, len: u32_le, val: [u8; len])`。
pub(crate) fn extract_challenge_from_auth_token_b(token_b: &[u8]) -> Result<Vec<u8>> {
    let (&count, rest) = token_b.split_first().context("auth_token_B 为空")?;
    let mut cursor = 0usize;
    let mut challenge: Option<Vec<u8>> = None;
    for _ in 0..count {
        ensure!(
            cursor + 5 <= rest.len(),
            "auth_token_B TLV 头部越界"
        );
        let tag = rest[cursor];
        let len = u32::from_le_bytes(
            rest[cursor + 1..cursor + 5]
                .try_into()
                .expect("4 字节长度切片"),
        ) as usize;
        cursor += 5;
        ensure!(
            cursor.checked_add(len).is_some_and(|end| end <= rest.len()),
            "auth_token_B TLV 值长度越界"
        );
        if tag == TOKEN_TAG_CHALLENGE {
            challenge = Some(rest[cursor..cursor + len].to_vec());
        }
        cursor += len;
    }
    let Some(bytes) = challenge.filter(|v| !v.is_empty()) else {
        bail!("auth_token_B 缺少有效的挑战字段 (tag 0x12)");
    };
    Ok(bytes)
}

/// 构造 `auth_token_A` 待签名的正文（4 个业务 TLV 项，首字节总项数写 5 以包含后续追加的签名项）。
pub(crate) fn build_auth_token_a_body(
    said_a: &[u8; 32],
    strength: u8,
    challenge_b: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + (5 + 32) + (5 + 1) + (5 + challenge_b.len()) + (5 + 1));
    body.push(5u8);

    // 项 1：shared_auth_id_A（32 字节）
    body.push(TOKEN_TAG_SHARED_AUTH_ID_A);
    body.extend_from_slice(&32u32.to_le_bytes());
    body.extend_from_slice(said_a);

    // 项 2：认证强度（1 字节，官方 Mac 固定为 2）
    body.push(TOKEN_TAG_STRENGTH);
    body.extend_from_slice(&1u32.to_le_bytes());
    body.push(strength);

    // 项 3：从 auth_token_B 提取的挑战
    body.push(TOKEN_TAG_CHALLENGE);
    body.extend_from_slice(&(challenge_b.len() as u32).to_le_bytes());
    body.extend_from_slice(challenge_b);

    // 项 4：Apple / 桌面签名器类型标识（1 字节：0x30）
    body.push(TOKEN_TAG_SIGNER_TYPE);
    body.extend_from_slice(&1u32.to_le_bytes());
    body.push(SIGNER_TYPE_APPLE);

    body
}

/// 使用 RSA-2048 私钥对 `auth_token_A` 正文执行 PKCS#1 v1.5 SHA-256 签名，并追加第 5 项签名 TLV。
pub(crate) fn sign_auth_token_a(private_key: &RsaPrivateKey, body: &[u8]) -> Result<Vec<u8>> {
    let signing_key = SigningKey::<Sha256>::new(private_key.clone());
    let signature = signing_key.sign(body);
    let sig_bytes = signature.to_bytes();

    let mut token = Vec::with_capacity(body.len() + 5 + sig_bytes.len());
    token.extend_from_slice(body);
    token.push(TOKEN_TAG_SIGNATURE);
    token.extend_from_slice(&(sig_bytes.len() as u32).to_le_bytes());
    token.extend_from_slice(&sig_bytes);
    Ok(token)
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_non_zero = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first_non_zero..]
}
