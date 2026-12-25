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

/// 解包小米云 PC 端自定义十六进制长度分帧响应：`<hexlen>\r?\n<精确 n 字节数据>(\r?\n|$)`。
///
/// 实测 HyperConnect PC (`v2.0.2.524`) 响应格式为单帧（如 `98\r\n<152B>\r\n`）或多帧拼接
/// （如 `3f37\r\n...\r\n10000\r\n...\r\n0\r\n`）。仅当整段输入严格匹配至少一个非空分帧时
/// 返回拼接结果；非分帧的裸 Base64 或明文 JSON 将原样返回（去除首尾空白），避免误伤。
pub fn deframe_micloud_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    let mut pos = 0usize;
    let mut out = String::new();
    let mut matched_frames = 0usize;

    while pos < bytes.len() {
        while pos < bytes.len() && matches!(bytes[pos], b'\r' | b'\n') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let Some(nl_rel) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            if trimmed[pos..].trim_end_matches('\r') == "0" && matched_frames > 0 {
                return out;
            }
            return trimmed.to_owned();
        };
        let nl = pos + nl_rel;
        let hdr = trimmed[pos..nl].trim_end_matches('\r');
        if hdr.is_empty() || hdr.len() > 8 || !hdr.bytes().all(|b| b.is_ascii_hexdigit()) {
            return trimmed.to_owned();
        }
        let Ok(len) = usize::from_str_radix(hdr, 16) else {
            return trimmed.to_owned();
        };
        pos = nl + 1;
        if len == 0 {
            while pos < bytes.len() && matches!(bytes[pos], b'\r' | b'\n') {
                pos += 1;
            }
            if pos == bytes.len() && matched_frames > 0 {
                return out;
            }
            return trimmed.to_owned();
        }
        let Some(data_end) = pos.checked_add(len) else {
            return trimmed.to_owned();
        };
        if data_end > bytes.len() || !trimmed.is_char_boundary(data_end) {
            return trimmed.to_owned();
        }
        if data_end < bytes.len() && !matches!(bytes[data_end], b'\r' | b'\n') {
            return trimmed.to_owned();
        }
        out.push_str(&trimmed[pos..data_end]);
        matched_frames += 1;
        pos = data_end;
        while pos < bytes.len() && matches!(bytes[pos], b'\r' | b'\n') {
            pos += 1;
        }
    }

    if matched_frames > 0 {
        out
    } else {
        trimmed.to_owned()
    }
}

/// `xiaomiApiCrypto.ts`: 十六进制长度分帧解包 + Base64 解码（兼容 URL-safe 与多行）+ AES-CBC 解密。
pub fn micloud_decrypt_response(
    ciphertext_b64: &str,
    ssecurity_b64: &str,
) -> anyhow::Result<String> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(ssecurity_b64.trim())
        .context("解码 ssecurity Base64 失败")?;
    let deframed = deframe_micloud_body(ciphertext_b64);
    let mut normalized: String = deframed
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    match normalized.len() % 4 {
        0 => {}
        2 => normalized.push_str("=="),
        3 => normalized.push('='),
        _ => bail!("无效的响应密文 Base64 长度: {}", normalized.len()),
    }
    let raw_ct = base64::engine::general_purpose::STANDARD
        .decode(&normalized)
        .context("解码响应密文 Base64 失败")?;
    let out = aes_cbc_decrypt_pkcs7_with_iv(&key, MICLOUD_AES_IV, &raw_ct)?;
    String::from_utf8(out).context("解密后响应不是有效 UTF-8")
}

/// 解码小米云 `sid=micloud` 响应正文为 JSON。
///
/// 依次识别明文 `@json:` 前缀、十六进制长度分帧包裹的明文 JSON、以及分帧/裸 Base64 AES-CBC 密文；
/// 密文解密失败时直接上抛解密错误，避免静默回退原文导致排查失真。
pub(super) fn decode_micloud_response_json(
    status: u16,
    raw_text: &str,
    ssecurity_b64: &str,
) -> anyhow::Result<Value> {
    let trimmed = raw_text.trim();
    if let Some(plain_json) = trimmed.strip_prefix("@json:") {
        return serde_json::from_str(plain_json.trim()).with_context(|| {
            format!(
                "解析小米云 @json 响应失败 (HTTP {status}, len={})",
                plain_json.len()
            )
        });
    }

    let deframed = deframe_micloud_body(trimmed);
    let candidate = deframed.trim();
    if let Some(plain_json) = candidate.strip_prefix("@json:") {
        return serde_json::from_str(plain_json.trim()).with_context(|| {
            format!(
                "解析小米云分帧 @json 响应失败 (HTTP {status}, len={})",
                plain_json.len()
            )
        });
    }
    if candidate.starts_with('{') || candidate.starts_with('[') {
        return serde_json::from_str(candidate).with_context(|| {
            format!(
                "解析小米云明文 JSON 响应失败 (HTTP {status}, len={})",
                candidate.len()
            )
        });
    }

    let decrypted = micloud_decrypt_response(candidate, ssecurity_b64)
        .with_context(|| format!("解密小米云响应失败 (HTTP {status})"))?;
    let cleaned = decrypted
        .trim()
        .strip_prefix("@json:")
        .unwrap_or(decrypted.trim())
        .trim();
    serde_json::from_str(cleaned).with_context(|| {
        format!(
            "解析小米云响应 JSON 失败 (HTTP {status}, len={})",
            cleaned.len()
        )
    })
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

/// 除 `_` 开头的参数外全部 AES-CBC 加密，并将重定向 URL 保留的额外查询参数一并纳入 `signature`。
pub(super) fn micloud_prepare_params_with_extra_query(
    method: &str,
    pathname: &str,
    params: &BTreeMap<String, String>,
    extra_query: &BTreeMap<String, String>,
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
    let mut sign_inputs = BTreeMap::new();
    for (k, v) in extra_query {
        if k != "signature" && k != "_nonce" && !out.contains_key(k) {
            sign_inputs.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &out {
        sign_inputs.insert(k.clone(), v.clone());
    }
    let sig = micloud_gen_signature(method, pathname, &sign_inputs, ssecurity);
    out.insert("signature".to_string(), sig);
    Ok(out)
}

/// `xiaomiApiCrypto.ts` (`encryptParams`):
/// 除 `_` 开头的参数外全部 AES-CBC 加密，并计算 `signature`。
pub fn micloud_prepare_params(
    method: &str,
    pathname: &str,
    params: &BTreeMap<String, String>,
    ssecurity: &str,
) -> anyhow::Result<BTreeMap<String, String>> {
    micloud_prepare_params_with_extra_query(method, pathname, params, &BTreeMap::new(), ssecurity)
}
