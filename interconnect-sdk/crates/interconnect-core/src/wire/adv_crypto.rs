//! 小米 Continuity NetBus 广播加密线路原语。
//!
//! 来源: PROGRESS.md §31-36, Ghidra 反编译 libmicontinuity.so (符号完整)
//!
//! ## 协议栈 (由底向上)
//!
//! 1. **SignalingHeader** (16B) — 分片/信令层 (§31)
//!    ```text
//!    [0]=0xFF [1]=0x00 [2]=version(0xFF) [3]=0x10(headerLen)
//!    [4..7]=packetId(BE32) [8..11]=counter(BE32)
//!    [12..13]=payloadLen(BE16) [14]=fragmentIndex(1-based)
//!    [15]=totalFragments [16..]=payload
//!    ```
//!
//! 2. **TransHeader** (4B) — 传输层类型标识 (§32)
//!    ```text
//!    [0] = 0x01 | ((data_type & 0x1f) << 3)
//!    [1] = 0x04 (ext_head_len)
//!    [2..3] = total_len (BE16, 含4B头)
//!    ```
//!
//! 3. **AdvertisingEncryptor** — AES-256-GCM 加密 (§33)
//!    ```text
//!    [0]      = type (明文透传)
//!    [1..2]   = iv_short (2B host-order, GCM nonce)
//!    [3..6]   = GCM tag (4B 截断, 非标准16B)
//!    [7..]    = ciphertext = AES-256-GCM(plain[7..])
//!    ```
//!    - key = 32B adv_key (AES-256)
//!    - AAD = 空
//!    - IV = iv_short (2字节, host order, 直接作GCM nonce)
//!
//! 4. **MessageData** — 应用层剪贴板数据 (§24)
//!    ```text
//!    baseData[0] = (sequenceId << 1) | isNeedAdvanceChannel
//!    baseData[1..] = MIME codes (每item 1字节)
//!    extendData = 单文本时 UTF-8 直接; 多item时 TLV
//!    ```

use aes::cipher::{Block, BlockCipherEncrypt, KeyInit};
use aes::Aes256;

/// 加密封套开销 (1B type + 2B iv + 4B tag = 7B)
pub const ENCRYPT_OVERHEAD: usize = 7;

// ── MiAes256Gcm (定制 AES-256-GCM 原语) ──

/// 支持 2 字节短 IV 与 4 字节截断 GCM tag 的小米定制 AES-256-GCM 实现。
///
/// 对应 `libmicontinuity.so` 中 `AdvertisingEncryptor` 所用的非标准 GCM 参数。
#[derive(Debug, Clone)]
pub struct MiAes256Gcm {
    cipher: Aes256,
    hash_key: [u8; 16],
}

/// 使用 AES-256 原地加密单个 16 字节分组。
fn aes_block(cipher: &Aes256, block: &mut [u8; 16]) {
    let mut buf: Block<Aes256> = (*block).into();
    cipher.encrypt_block(&mut buf);
    block.copy_from_slice(&buf);
}

impl MiAes256Gcm {
    /// 从 32 字节 key 初始化
    pub fn new(key: &[u8; 32]) -> Self {
        let cipher = Aes256::new_from_slice(key).expect("AES-256 key length");
        // GHASH key H = AES_K(0^128)
        let zero_block = [0u8; 16];
        let mut h_block = zero_block;
        aes_block(&cipher, &mut h_block);
        let hash_key = h_block;
        Self { cipher, hash_key }
    }

    /// AES-256-GCM 加密
    ///
    /// - iv: 2 字节 nonce (host order)
    /// - plaintext: 明文
    /// - tag_out: 输出 4 字节 GCM tag
    /// 返回 ciphertext (与 plaintext 等长)
    pub fn encrypt(&self, iv: &[u8; 2], plaintext: &[u8], tag_out: &mut [u8; 4]) -> Vec<u8> {
        let j0 = self.make_j0(iv);
        let mut ciphertext = vec![0u8; plaintext.len()];

        // AES-CTR 加密 (从 inc32(J0) 开始)
        let mut counter = inc32(j0);
        for (i, chunk) in plaintext.chunks(16).enumerate() {
            let mut counter_block = counter;
            aes_block(&self.cipher, &mut counter_block);
            for (j, &b) in chunk.iter().enumerate() {
                ciphertext[i * 16 + j] = b ^ counter_block[j];
            }
            counter = inc32(counter);
        }

        // GHASH: AAD(空) || ciphertext || len(0)||len(C) (128-bit big-endian)
        let tag_full = self.ghash(&ciphertext);
        // XOR with AES_K(J0)
        let mut j0_enc = j0;
        aes_block(&self.cipher, &mut j0_enc);
        let tag_full: Vec<u8> = tag_full
            .iter()
            .zip(j0_enc.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        tag_out.copy_from_slice(&tag_full[..4]);

        ciphertext
    }

    /// AES-256-GCM 解密
    ///
    /// 返回解密后的明文, 若 tag 校验失败返回 None
    pub fn decrypt(&self, iv: &[u8; 2], ciphertext: &[u8], tag: &[u8; 4]) -> Option<Vec<u8>> {
        let j0 = self.make_j0(iv);

        // 先验证 GHASH tag
        let expected_tag_full = self.ghash(ciphertext);
        let mut j0_enc = j0;
        aes_block(&self.cipher, &mut j0_enc);
        let computed_tag: Vec<u8> = expected_tag_full
            .iter()
            .zip(j0_enc.iter())
            .map(|(a, b)| a ^ b)
            .collect();

        if &computed_tag[..4] != &tag[..] {
            return None; // tag 不匹配
        }

        // AES-CTR 解密
        let mut plaintext = vec![0u8; ciphertext.len()];
        let mut counter = inc32(j0);
        for (i, chunk) in ciphertext.chunks(16).enumerate() {
            let mut counter_block = counter;
            aes_block(&self.cipher, &mut counter_block);
            for (j, &b) in chunk.iter().enumerate() {
                plaintext[i * 16 + j] = b ^ counter_block[j];
            }
            counter = inc32(counter);
        }

        Some(plaintext)
    }

    /// 构造 J0:
    /// 标准 NIST SP 800-38D: 当 IV 长度不等于 96 位 (12 字节) 时,
    /// J0 = GHASH_H(IV || 0^(s+64) || [len(IV)*8]_64), 其中 s = 128 * ceil(len(IV)/128) - len(IV)
    /// 对于 2 字节 IV:
    /// Block 1: [iv[0], iv[1], 0, 0, ..., 0] (16 字节)
    /// Block 2: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 16] (16 字节, 2*8=16 位 big-endian)
    /// J0 = GHASH(Block 1 || Block 2)
    fn make_j0(&self, iv: &[u8; 2]) -> [u8; 16] {
        self.make_j0_slice(iv)
    }

    pub fn make_j0_slice(&self, iv: &[u8]) -> [u8; 16] {
        if iv.len() == 12 {
            let mut j0 = [0u8; 16];
            j0[..12].copy_from_slice(iv);
            j0[15] = 0x01;
            j0
        } else {
            let mut data = iv.to_vec();
            let pad_len = (16 - (iv.len() % 16)) % 16;
            data.extend(vec![0u8; pad_len]);
            data.extend_from_slice(&0u64.to_be_bytes());
            data.extend_from_slice(&((iv.len() as u64) * 8).to_be_bytes());

            let mut y = [0u8; 16];
            for chunk in data.chunks(16) {
                let xored: Vec<u8> = y.iter().zip(chunk.iter()).map(|(a, b)| a ^ b).collect();
                y = ghash_mul(&xored, &self.hash_key);
            }
            y
        }
    }

    /// GHASH 计算: GHASH_H(AAD || ciphertext || len64_pair)
    fn ghash(&self, ciphertext: &[u8]) -> [u8; 16] {
        // AAD 为空, 所以直接 hash ciphertext || len(0)||len(C)
        // len 对 = (0, ciphertext.len() * 8) 各占 64-bit big-endian

        let ct_bits = (ciphertext.len() as u64) * 8;
        let mut data = ciphertext.to_vec();
        // 填充到 16 字节边界 (用零填充)
        let pad_len = (16 - (ciphertext.len() % 16)) % 16;
        data.extend(vec![0u8; pad_len]);
        // 追加 len(0) || len(C) = 8B big-endian 0 || 8B big-endian ct_bits
        data.extend_from_slice(&0u64.to_be_bytes());
        data.extend_from_slice(&ct_bits.to_be_bytes());

        // GHASH 计算
        let mut y = [0u8; 16];
        for chunk in data.chunks(16) {
            // Y = (Y XOR block) * H
            let xored: Vec<u8> = y.iter().zip(chunk.iter()).map(|(a, b)| a ^ b).collect();
            y = ghash_mul(&xored, &self.hash_key);
        }
        y
    }
}

/// inc32: GCM 计数器递增 (递增低 32 位, big-endian)
fn inc32(block: [u8; 16]) -> [u8; 16] {
    let mut result = block;
    let val = u32::from_be_bytes([result[12], result[13], result[14], result[15]]);
    let new_val = val.wrapping_add(1);
    result[12..16].copy_from_slice(&new_val.to_be_bytes());
    result
}

/// GHASH 域乘法: Y = X * H in GF(2^128) mod (x^128 + x^7 + x^2 + x + 1)
///
/// GF(2^128) 乘法: 逐位处理, 对每个 X 的 set bit, 累加右移后的 H
/// 约简多项式: R = 0xE1000000000000000000000000000000 (x^128 + x^7 + x^2 + x + 1 的低128位)
fn ghash_mul(x: &[u8], h: &[u8]) -> [u8; 16] {
    let mut x_bits = [0u8; 16];
    x_bits.copy_from_slice(x);

    let mut z = [0u8; 16]; // 累加结果
    let mut v = [0u8; 16];
    v.copy_from_slice(h);

    // 约简常数 R = 0b1110_0001 << 120
    // GF(2^128) 逐位乘法：若 x 当前位为 1，将 v 异或进 z；
    // 随后 v 右移 1 位，若原最低位为 1，再与 R（即首字节 0xE1）异或约简。
    for byte_idx in 0..16 {
        let mut byte = x_bits[byte_idx];
        for _ in 0..8 {
            if byte & 0x80 != 0 {
                for i in 0..16 {
                    z[i] ^= v[i];
                }
            }
            byte <<= 1;

            // GF(2^128) 内 v >>= 1，最低位溢出时异或约简多项式
            let lsb_set = (v[15] & 0x01) != 0;
            for i in (1..16).rev() {
                v[i] = (v[i] >> 1) | (v[i - 1] << 7);
            }
            v[0] >>= 1;
            if lsb_set {
                v[0] ^= 0xE1; // R = E100...00
            }
        }
    }
    z
}

// ── AdvertisingEncryptor (消息通道加密) ──

/// AdvertisingEncryptor — 剪贴板消息通道 AES-256-GCM 封套（§33）。
///
/// 仅用于携带已确认 `adv_key` 的 MessageCenter 广播数据（2 字节 IV、4 字节截断 GCM tag），
/// **不得**用于 NetBus 会话加密。线格式如下：
///
/// ```text
/// [0]      type (明文 plain[0] 原样透传，不加密)
/// [1..2]   iv_short (2B, host order, GCM nonce)
/// [3..6]   GCM tag (4B, 截断)
/// [7..]    ciphertext = AES-GCM(plain[7..])
/// ```
pub struct AdvertisingEncryptor {
    gcm: MiAes256Gcm,
    iv_short: u16,
}

impl AdvertisingEncryptor {
    /// 从 32 字节 adv_key 创建, iv_short 初始值
    pub fn new(key: &[u8; 32], initial_iv: u16) -> Self {
        Self {
            gcm: MiAes256Gcm::new(key),
            iv_short: initial_iv.max(1), // iv 从 1 开始, 0 为无效
        }
    }


    /// 解密: wire bytes → plaintext
    ///
    /// 返回完整的 plaintext (含透传的 type 字节)
    /// 若 tag 校验失败返回 None
    pub fn decrypt(&self, wire_data: &[u8]) -> Option<Vec<u8>> {
        if wire_data.len() <= ENCRYPT_OVERHEAD {
            return None;
        }

        let msg_type = wire_data[0];
        let iv: [u8; 2] = [wire_data[1], wire_data[2]];
        let tag: [u8; 4] = [wire_data[3], wire_data[4], wire_data[5], wire_data[6]];
        let ct = &wire_data[ENCRYPT_OVERHEAD..];

        let pt = self.gcm.decrypt(&iv, ct, &tag)?;

        let mut plaintext = Vec::with_capacity(1 + 6 + pt.len());
        plaintext.push(msg_type);
        plaintext.extend_from_slice(&iv);
        plaintext.extend_from_slice(&[0u8; 4]); // 填充占位 (原 tag 位置)
        plaintext.extend_from_slice(&pt);

        Some(plaintext)
    }

    /// 解密 0xFCC0 serviceData Tag 0xA2 MessageCenter 载荷
    /// 格式: [flags: 2B][iv: 2B][tag: 4B][ciphertext: NB]
    pub fn decrypt_fcc0_payload(&self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 8 {
            return None;
        }
        let iv = [payload[2], payload[3]];
        let tag = [payload[4], payload[5], payload[6], payload[7]];
        let ct = &payload[8..];
        self.gcm.decrypt(&iv, ct, &tag)
    }

    /// 加密 0xFCC0 serviceData Tag 0xA2 MessageCenter 载荷
    /// 格式: [flags: 2B = 0x00, 0x00][iv: 2B][tag: 4B][ciphertext: NB]
    pub fn encrypt_fcc0_payload(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let iv = self.iv_short;
        self.iv_short = if iv == 0xffff { 1 } else { iv + 1 };
        let iv_bytes = iv.to_le_bytes();

        let mut tag = [0u8; 4];
        let ct = self.gcm.encrypt(&iv_bytes, plaintext, &mut tag);

        let mut out = Vec::with_capacity(8 + ct.len());
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&iv_bytes);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&ct);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 小米非标准 2 字节 IV + 4 字节截断 tag 的 AES-256-GCM 确定性往返与防篡改校验。
    #[test]
    fn golden_mi_aes_256_gcm_truncated_tag_roundtrip_and_tamper_detection() {
        let key = [0x5Au8; 32];
        let iv = [0x00, 0x07];
        let plaintext = b"xiaomi-continuity-wire-invariant-check";
        let cipher = MiAes256Gcm::new(&key);
        let mut tag = [0u8; 4];
        let ciphertext = cipher.encrypt(&iv, plaintext, &mut tag);
        assert_eq!(ciphertext.len(), plaintext.len());
        assert_eq!(
            cipher.decrypt(&iv, &ciphertext, &tag).as_deref(),
            Some(plaintext.as_slice())
        );

        // 篡改密文任意 1 字节必须校验失败
        let mut tampered = ciphertext.clone();
        tampered[0] ^= 0x01;
        assert!(cipher.decrypt(&iv, &tampered, &tag).is_none());

        // 篡改截断 tag 任意 1 位必须校验失败
        let mut bad_tag = tag;
        bad_tag[3] ^= 0x80;
        assert!(cipher.decrypt(&iv, &ciphertext, &bad_tag).is_none());

        // AdvertisingEncryptor 0xFCC0 载荷往返
        let mut enc = AdvertisingEncryptor::new(&key, 0x0009);
        let a2 = enc.encrypt_fcc0_payload(plaintext);
        let dec = AdvertisingEncryptor::new(&key, 0);
        assert_eq!(
            dec.decrypt_fcc0_payload(&a2).as_deref(),
            Some(plaintext.as_slice())
        );
    }
}
