//! 请求签名与云端 AES 封装。

use super::*;

/// 通用 AES-128/256-CBC PKCS#7 加密，供 MiCloud 与 MiPush 共享。
pub(crate) fn aes_cbc_encrypt_pkcs7_with_iv(
    key: &[u8],
    iv: &[u8; 16],
    raw: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let pad_len = 16 - (raw.len() % 16);
    let mut buf = Vec::with_capacity(raw.len() + pad_len);
    buf.extend_from_slice(raw);
    buf.resize(raw.len() + pad_len, pad_len as u8);

    let mut prev = *iv;
    match key.len() {
        16 => {
            let cipher = Aes128::new_from_slice(key).expect("16-byte AES-128 key");
            for chunk in buf.chunks_exact_mut(16) {
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.encrypt_block(block.into());
                prev.copy_from_slice(chunk);
            }
        }
        32 => {
            let cipher = Aes256::new_from_slice(key).expect("32-byte AES-256 key");
            for chunk in buf.chunks_exact_mut(16) {
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.encrypt_block(block.into());
                prev.copy_from_slice(chunk);
            }
        }
        other => bail!("不支持的 ssecurity 密钥长度: {other} bytes"),
    }
    Ok(buf)
}

/// 通用 AES-128/256-CBC PKCS#7 解密，供 MiCloud 与 MiPush 共享。
pub(crate) fn aes_cbc_decrypt_pkcs7_with_iv(
    key: &[u8],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        bail!("无效的 AES-CBC 密文长度: {}", ciphertext.len());
    }
    let mut out = ciphertext.to_vec();
    let mut prev = *iv;
    match key.len() {
        16 => {
            let cipher = Aes128::new_from_slice(key).expect("16-byte AES-128 key");
            for chunk in out.chunks_exact_mut(16) {
                let mut next_prev = [0u8; 16];
                next_prev.copy_from_slice(chunk);
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.decrypt_block(block.into());
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                prev = next_prev;
            }
        }
        32 => {
            let cipher = Aes256::new_from_slice(key).expect("32-byte AES-256 key");
            for chunk in out.chunks_exact_mut(16) {
                let mut next_prev = [0u8; 16];
                next_prev.copy_from_slice(chunk);
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.decrypt_block(block.into());
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                prev = next_prev;
            }
        }
        other => bail!("不支持的 ssecurity 密钥长度: {other} bytes"),
    }

    let pad = *out.last().unwrap() as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        bail!("无效的 PKCS#7 填充长度: {pad}");
    }
    for &b in &out[out.len() - pad..] {
        if b as usize != pad {
            bail!("PKCS#7 填充字节校验失败");
        }
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// `xiaomiApiCrypto.ts`: AES-128-CBC / AES-256-CBC PKCS#7 加密 + Base64 编码
pub fn micloud_encrypt_param(plaintext: &str, ssecurity_b64: &str) -> anyhow::Result<String> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(ssecurity_b64.trim())
        .context("解码 ssecurity Base64 失败")?;
    let buf = aes_cbc_encrypt_pkcs7_with_iv(&key, MICLOUD_AES_IV, plaintext.as_bytes())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(buf))
}

/// `xiaomiApiCrypto.ts`: Base64 解码（兼容 URL-safe 变体）+ AES-128-CBC / AES-256-CBC PKCS#7 解密
pub fn micloud_decrypt_response(
    ciphertext_b64: &str,
    ssecurity_b64: &str,
) -> anyhow::Result<String> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(ssecurity_b64.trim())
        .context("解码 ssecurity Base64 失败")?;
    let normalized = ciphertext_b64.trim().replace('-', "+").replace('_', "/");
    let raw_ct = base64::engine::general_purpose::STANDARD
        .decode(normalized)
        .context("解码响应密文 Base64 失败")?;
    let out = aes_cbc_decrypt_pkcs7_with_iv(&key, MICLOUD_AES_IV, &raw_ct)?;
    String::from_utf8(out).context("解密后响应不是有效 UTF-8")
}

/// `xiaomiApiCrypto.ts` (`genSignature`):
/// `Base64(SHA1(METHOD & pathname & sorted(k=v, excluding _nonce) & ssecurity))`
pub fn micloud_gen_signature(
    method: &str,
    pathname: &str,
    encrypted_params: &BTreeMap<String, String>,
    ssecurity: &str,
) -> String {
    let mut parts = Vec::with_capacity(encrypted_params.len() + 3);
    parts.push(method.to_ascii_uppercase());
    parts.push(pathname.to_string());
    for (k, v) in encrypted_params {
        if k == "_nonce" {
            continue;
        }
        parts.push(format!("{k}={v}"));
    }
    parts.push(ssecurity.to_string());
    let joined = parts.join("&");
    let digest = Sha1::digest(joined.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// `xiaomiApiCrypto.ts` (`encryptParams`):
/// 除 `_` 开头的参数外全部 AES-CBC 加密，并计算 `signature`。
pub fn micloud_prepare_params(
    method: &str,
    pathname: &str,
    params: &BTreeMap<String, String>,
    ssecurity: &str,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in params {
        if k.starts_with('_') {
            out.insert(k.clone(), v.clone());
        } else {
            out.insert(k.clone(), micloud_encrypt_param(v, ssecurity)?);
        }
    }
    let sig = micloud_gen_signature(method, pathname, &out, ssecurity);
    out.insert("signature".to_string(), sig);
    Ok(out)
}
