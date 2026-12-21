//! Xiaomi Continuity NetBus 真实线缆协议层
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

use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aes::Aes256;

/// SignalingHeader 长度 (固定 16 字节)
pub const SIGNALING_HEADER_LEN: usize = 16;

/// 分片 payload 上限 (不含 16B 头)
pub const FRAGMENT_PAYLOAD_MAX: usize = 1400;

/// 单片上限 (含 16B 头)
pub const FRAGMENT_MAX: usize = FRAGMENT_PAYLOAD_MAX + SIGNALING_HEADER_LEN;

/// TransHeader 长度 (固定 4 字节)
pub const TRANS_HEADER_LEN: usize = 4;

/// 加密封套开销 (1B type + 2B iv + 4B tag = 7B)
pub const ENCRYPT_OVERHEAD: usize = 7;

// ── SignalingHeader (分片层) ──

/// SignalingHeader — 16-byte fragment header.
///
/// EXPERIMENTAL: Structure confirmed from protocol analysis but framing
/// layer placement within NetBus not yet confirmed against real captures.
///
/// 对应 `lyra::continuity::networking::PacketFragmentHandler` 的线格式。
#[derive(Debug, Clone)]
pub struct SignalingHeader {
    pub magic0: u8,          // [0] = 0xFF
    pub magic1: u8,          // [1] = 0x00
    pub version: u8,         // [2] = 0xFF
    pub header_len: u8,      // [3] = 0x10
    pub packet_id: u32,      // [4..7] BE32
    pub counter: u32,        // [8..11] BE32
    pub payload_len: u16,    // [12..13] BE16
    pub fragment_index: u8,  // [14] 1-based
    pub total_fragments: u8, // [15]
}

impl SignalingHeader {
    /// 创建新的分片头
    pub fn new(
        packet_id: u32,
        counter: u32,
        payload_len: u16,
        fragment_index: u8,
        total_fragments: u8,
    ) -> Self {
        Self {
            magic0: 0xFF,
            magic1: 0x00,
            version: 0xFF,
            header_len: 0x10,
            packet_id,
            counter,
            payload_len,
            fragment_index,
            total_fragments,
        }
    }

    /// 从完整帧解析 (含 header + payload)
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < SIGNALING_HEADER_LEN {
            return None;
        }
        let hdr = Self::parse_header(data)?;
        // 长度校验: payload_len + header_len 不能超过数据总长
        if hdr.payload_len as usize + SIGNALING_HEADER_LEN > data.len() {
            return None;
        }
        Some(hdr)
    }

    /// 仅从 16 字节头解析字段 (不校验 payload 长度)
    pub fn parse_header(data: &[u8]) -> Option<Self> {
        if data.len() < SIGNALING_HEADER_LEN {
            return None;
        }

        let magic0 = data[0];
        let magic1 = data[1];
        let version = data[2];
        let header_len = data[3];

        // IsValidHeader 校验 (§31.3)
        if magic0 != 0xFF || magic1 != 0x00 || version != 0xFF {
            return None;
        }
        if header_len != 0x10 {
            return None;
        }

        let packet_id = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let counter = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
        let payload_len = u16::from_be_bytes([data[12], data[13]]);
        let fragment_index = data[14];
        let total_fragments = data[15];

        Some(Self {
            magic0,
            magic1,
            version,
            header_len,
            packet_id,
            counter,
            payload_len,
            fragment_index,
            total_fragments,
        })
    }

    /// 序列化为 16 字节
    pub fn to_bytes(&self) -> [u8; SIGNALING_HEADER_LEN] {
        let mut buf = [0u8; SIGNALING_HEADER_LEN];
        buf[0] = self.magic0;
        buf[1] = self.magic1;
        buf[2] = self.version;
        buf[3] = self.header_len;
        buf[4..8].copy_from_slice(&self.packet_id.to_be_bytes());
        buf[8..12].copy_from_slice(&self.counter.to_be_bytes());
        buf[12..14].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[14] = self.fragment_index;
        buf[15] = self.total_fragments;
        buf
    }

    /// 生成包键 (用于重组匹配): (packet_id, counter)
    pub fn package_key(&self) -> u64 {
        ((self.packet_id as u64) << 32) | (self.counter as u64)
    }
}

// ── 分片器 ──

/// Fragmenter — 对应 PacketFragmentHandler::FragmentData (§31.2)
pub struct Fragmenter {
    next_packet_id: u32,
    next_counter: u32,
}

impl Fragmenter {
    pub fn new() -> Self {
        Self {
            next_packet_id: 1,
            next_counter: 1,
        }
    }

    /// 将数据分片为 SignalingHeader + payload 帧列表
    ///
    /// 每片 = 16B SignalingHeader + payload (≤ single_max - 16)
    /// single_max 默认 = FRAGMENT_MAX
    pub fn fragment(&mut self, data: &[u8], single_max: usize) -> Vec<Vec<u8>> {
        let max_payload = single_max.saturating_sub(SIGNALING_HEADER_LEN);
        if max_payload == 0 {
            return vec![data.to_vec()]; // 不分片
        }

        let total = ((data.len() + max_payload - 1) / max_payload) as u8;
        if total == 0 {
            return vec![];
        }

        let packet_id = self.next_packet_id;
        let counter = self.next_counter;
        self.next_packet_id = self.next_packet_id.wrapping_add(1);
        self.next_counter = self.next_counter.wrapping_add(1);

        let mut fragments = Vec::with_capacity(total as usize);
        let mut offset = 0;

        for i in 0..total {
            let remaining = data.len() - offset;
            let payload_len = remaining.min(max_payload);
            let hdr = SignalingHeader::new(
                packet_id,
                counter,
                payload_len as u16,
                i + 1, // fragmentIndex 从 1 开始
                total,
            );

            let mut frame = Vec::with_capacity(SIGNALING_HEADER_LEN + payload_len);
            frame.extend_from_slice(&hdr.to_bytes());
            frame.extend_from_slice(&data[offset..offset + payload_len]);
            fragments.push(frame);
            offset += payload_len;
        }

        fragments
    }
}

// ── 重组器 ──

use std::collections::HashMap;

/// 重组缓冲 — 对应 PacketFragmentHandler 内部 map<u8, FragmentBuffer> (§31.3)
struct ReassemblyBuffer {
    fragments: HashMap<u8, Vec<u8>>, // fragment_index -> payload
    total_fragments: u8,
    total_payload_len: usize,
}

/// Reassembler — 对应 PacketFragmentHandler::ReassembleData
pub struct Reassembler {
    buffers: HashMap<u64, ReassemblyBuffer>, // package_key -> buffer
}

impl Reassembler {
    pub fn new() -> Self {
        Self {
            buffers: HashMap::new(),
        }
    }

    /// 喂入一帧 (含 16B 头), 若该包收齐则返回完整 payload
    ///
    /// 返回:
    /// - `Ok(Some(data))` — 该包收齐, 返回重组后的完整数据
    /// - `Ok(None)` — 正常接收但未收齐
    /// - `Err(msg)` — 帧格式错误
    pub fn feed(&mut self, frame: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        let hdr = SignalingHeader::parse(frame)
            .ok_or_else(|| anyhow::anyhow!("SignalingHeader magic/len check failed"))?;

        let payload = &frame[SIGNALING_HEADER_LEN..SIGNALING_HEADER_LEN + hdr.payload_len as usize];
        let key = hdr.package_key();

        let buf = self.buffers.entry(key).or_insert_with(|| ReassemblyBuffer {
            fragments: HashMap::new(),
            total_fragments: hdr.total_fragments,
            total_payload_len: 0,
        });

        buf.fragments.insert(hdr.fragment_index, payload.to_vec());
        buf.total_payload_len += payload.len();

        // 收齐条件: 所有分片到位
        let received_all = buf.fragments.len() == buf.total_fragments as usize;

        if received_all {
            let buffer = self.buffers.remove(&key).unwrap();
            let mut result = Vec::with_capacity(buffer.total_payload_len);
            for idx in 1..=buffer.total_fragments {
                if let Some(p) = buffer.fragments.get(&idx) {
                    result.extend_from_slice(p);
                } else {
                    return Err(anyhow::anyhow!(
                        "missing fragment {}/{} for key 0x{:x}",
                        idx,
                        buffer.total_fragments,
                        key
                    ));
                }
            }
            Ok(Some(result))
        } else {
            Ok(None)
        }
    }

    /// 清理过期的缓冲 (超过 timeout_secs 未收齐的包)
    pub fn cleanup(&mut self, _timeout_secs: u64) {
        // 简化实现: 超过 64 个未收齐缓冲时清空
        if self.buffers.len() > 64 {
            self.buffers.clear();
        }
    }
}

// ── TransHeader (传输层) ──

/// TransHeader — 4-byte transport type identifier.
///
/// EXPERIMENTAL: Structure confirmed from protocol analysis but layering
/// within NetBus not yet confirmed against real captures.
///
/// 对应 `lyra::netbus::trans_manager::TransPackMesh::EncodeData`
#[derive(Debug, Clone)]
pub struct TransHeader {
    pub data_type: u8,  // [0] >> 3 & 0x1f
    pub total_len: u16, // [2..3] BE16, 含 4B 头
}

impl TransHeader {
    /// 创建 TransHeader
    pub fn new(data_type: u8, payload_len: u16) -> Self {
        Self {
            data_type: data_type & 0x1f,
            total_len: payload_len + TRANS_HEADER_LEN as u16,
        }
    }

    /// 从字节解析
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < TRANS_HEADER_LEN {
            return None;
        }
        let byte0 = data[0];
        let ext_head_len = data[1] & 0x0f; // 低半字节 = 扩展头长
        if ext_head_len < 4 {
            return None;
        } // 至少 4 (TransHeader 自身)

        let data_type = (byte0 >> 3) & 0x1f;
        let total_len = u16::from_be_bytes([data[2], data[3]]);

        Some(Self {
            data_type,
            total_len,
        })
    }

    /// 序列化为 4 字节
    pub fn to_bytes(&self) -> [u8; TRANS_HEADER_LEN] {
        let mut buf = [0u8; TRANS_HEADER_LEN];
        buf[0] = 0x01 | ((self.data_type & 0x1f) << 3);
        buf[1] = 0x04; // ext_head_len = 4 (TransHeader 自身, 无扩展)
        buf[2..4].copy_from_slice(&self.total_len.to_be_bytes());
        buf
    }

    pub fn payload_len(&self) -> u16 {
        self.total_len.saturating_sub(TRANS_HEADER_LEN as u16)
    }
}

// ── AES-256-GCM (手工实现, 支持 2 字节 IV + 4 字节 tag) ──

/// 小米 Continuity 专用 AES-256-GCM
///
/// 对应 `lyra::identity::key_management::CryptoUtil::AesGcmEncrypt/Decrypt` (§33)
///
/// **注意**: 标准 AES-GCM 要求 12 字节 IV，但小米用了 2 字节 IV。
/// 这意味着不能用 aes-gcm crate 的高层 API，必须手工实现 GCM 模式。
///
/// GCM 流程:
/// - GHASH key H = AES_K(0^128)
/// - J0 = IV || 0^31 || 1  (对于 2 字节 IV: iv || 0x0000000000000000000000000001)
/// - Counter 从 inc32(J0) 开始
/// - 密文 = AES-CTR(plaintext)
/// - Tag = GHASH(AAD || ciphertext || len(AAD)||len(C) 的 128-bit 表示) XOR AES_K(J0)
/// - Tag 截断到 4 字节
pub struct MiAes256Gcm {
    cipher: Aes256,
    hash_key: [u8; 16],
}

impl MiAes256Gcm {
    /// 从 32 字节 key 初始化
    pub fn new(key: &[u8; 32]) -> Self {
        let cipher = Aes256::new(GenericArray::from_slice(key));
        // GHASH key H = AES_K(0^128)
        let zero_block = [0u8; 16];
        let mut h_block = zero_block;
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut h_block));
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
            self.cipher
                .encrypt_block(GenericArray::from_mut_slice(&mut counter_block));
            for (j, &b) in chunk.iter().enumerate() {
                ciphertext[i * 16 + j] = b ^ counter_block[j];
            }
            counter = inc32(counter);
        }

        // GHASH: AAD(空) || ciphertext || len(0)||len(C) (128-bit big-endian)
        let tag_full = self.ghash(&ciphertext);
        // XOR with AES_K(J0)
        let mut j0_enc = j0;
        self.cipher
            .encrypt_block(GenericArray::from_mut_slice(&mut j0_enc));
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
        self.cipher
            .encrypt_block(GenericArray::from_mut_slice(&mut j0_enc));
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
            self.cipher
                .encrypt_block(GenericArray::from_mut_slice(&mut counter_block));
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

    let mut z = [0u8; 16]; // result accumulator
    let mut v = [0u8; 16];
    v.copy_from_slice(h);

    // R = 0b1110_0001 << 120 for the reduction
    // GF(2^128): for each bit of x (128 bits), if bit is set, XOR v into z.
    // Then: shift v right by 1. If LSB of v was 1, XOR with R (which is E1 << 120).
    for byte_idx in 0..16 {
        let mut byte = x_bits[byte_idx];
        for _ in 0..8 {
            if byte & 0x80 != 0 {
                // z ^= v
                for i in 0..16 {
                    z[i] ^= v[i];
                }
            }
            byte <<= 1;

            // v >>= 1 in GF(2^128): if LSB is 1, XOR with reduction polynomial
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

/// AdvertisingEncryptor — 剪贴板消息通道 AES-256-GCM 封套 (§33)
///
/// 线格式:
/// MessageCenter advertising payload encryptor.
///
/// Only for MessageCenter advertising data using a confirmed `adv_key`
/// (2-byte IV, 4-byte truncated GCM tag).  NOT for NetBus session encryption.
///
/// ```text
/// [0]      type (明文 plain[0] 原样透传, 不加密)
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

    /// 加密: plaintext → wire bytes
    ///
    /// plaintext[0] = type (透传), plaintext[7..] = 真实数据
    /// 返回完整的 wire 格式字节 (7 + (plaintext_len - 7))
    pub fn encrypt(&mut self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        if plaintext.len() <= ENCRYPT_OVERHEAD {
            return Err(anyhow::anyhow!(
                "plaintext too short: {} <= {}",
                plaintext.len(),
                ENCRYPT_OVERHEAD
            ));
        }

        let iv = self.iv_short;
        // 递增 iv_short (0xffff 回绕为 1, §33.5)
        self.iv_short = if iv == 0xffff { 1 } else { iv + 1 };

        let mut out = Vec::with_capacity(plaintext.len());
        out.push(plaintext[0]); // type 透传
        out.extend_from_slice(&iv.to_le_bytes()); // iv_short, host order (le on x86)

        // 加密 plaintext[7..]
        let mut tag = [0u8; 4];
        let ct = self
            .gcm
            .encrypt(&iv.to_le_bytes(), &plaintext[ENCRYPT_OVERHEAD..], &mut tag);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&ct);

        Ok(out)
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
    /// 直接解密裸密文 (根据 2B IV 与 4B GCM 截断 Tag)
    pub fn decrypt_raw(&self, iv: &[u8; 2], ciphertext: &[u8], tag: &[u8; 4]) -> Option<Vec<u8>> {
        self.gcm.decrypt(iv, ciphertext, tag)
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

    pub fn current_iv(&self) -> u16 {
        self.iv_short
    }
}

// ── MessageData (应用层) ──

/// EXPERIMENTAL: Simplified MessageData using unconfirmed `[base_len][base][extend]` envelope.
///
/// Prefer `message::TopicMessage` for protocol-accurate `baseData` / `extendData`
/// encoding.  This type is retained for the existing integration test fixtures.
///
/// The `[base_len:u16 LE][base][extend]` wire format has NOT been confirmed against
/// real Xiaomi MessageCenter captures.
#[derive(Debug, Clone)]
pub struct MessageData {
    pub sequence_id: u8,
    pub is_need_advance_channel: bool,
    pub mime_codes: Vec<u8>,
    pub text: Option<String>,
    pub items: Vec<(u32, String)>,
}

impl MessageData {
    /// 创建纯文本剪贴板消息
    pub fn new_text(sequence_id: u8, text: &str) -> Self {
        let is_need_advance_channel = text.len() > 20_480;
        Self {
            sequence_id,
            is_need_advance_channel,
            mime_codes: vec![0xEC], // MIME code 0xEC = text/universal
            text: if is_need_advance_channel {
                None
            } else {
                Some(text.to_string())
            },
            items: vec![],
        }
    }

    /// Builds a `MessageData` from one or more clipboard items, omitting inline
    /// `extendData` for single-item text `> 20_480` bytes and capping multi-item
    /// `extendData` at `2048` bytes.
    pub fn from_clip(sequence_id: u8, mime_codes: Vec<u8>, items: Vec<(u32, String)>) -> Self {
        if mime_codes.len() <= 1 {
            let text = items.into_iter().next().map(|(_, s)| s).unwrap_or_default();
            let is_need_advance_channel = text.len() > 20_480;
            let inline_text = if is_need_advance_channel
                || text.is_empty()
                || mime_codes.first() == Some(&0xEF)
            {
                None
            } else {
                Some(text)
            };
            Self {
                sequence_id,
                is_need_advance_channel,
                mime_codes,
                text: inline_text,
                items: vec![],
            }
        } else {
            let is_need_advance_channel = items.iter().any(|(_, s)| s.len() > 20_480);
            let mut capped_items = Vec::new();
            let mut total_bytes = 0usize;
            for (idx, content) in items {
                let entry_len = 8 + content.len();
                if total_bytes + entry_len > 2048 {
                    break;
                }
                total_bytes += entry_len;
                capped_items.push((idx, content));
            }
            Self {
                sequence_id,
                is_need_advance_channel,
                mime_codes,
                text: None,
                items: capped_items,
            }
        }
    }

    /// 序列化为 baseData + extendData
    pub fn to_message_bytes(&self) -> (Vec<u8>, Vec<u8>) {
        // baseData
        let mut base = Vec::new();
        let header = (self.sequence_id << 1) | (self.is_need_advance_channel as u8);
        base.push(header);
        base.extend_from_slice(&self.mime_codes);

        // extendData
        let extend = if let Some(text) = &self.text {
            if self.is_need_advance_channel || text.len() > 20_480 {
                Vec::new()
            } else {
                text.as_bytes().to_vec()
            }
        } else {
            let mut ext = Vec::new();
            for (idx, content) in &self.items {
                let b = content.as_bytes();
                if ext.len() + 8 + b.len() > 2048 {
                    break;
                }
                ext.extend_from_slice(&idx.to_le_bytes());
                ext.extend_from_slice(&(b.len() as u32).to_le_bytes());
                ext.extend_from_slice(b);
            }
            ext
        };

        (base, extend)
    }

    /// 从 baseData + extendData 解析
    pub fn from_message_bytes(base: &[u8], extend: &[u8]) -> anyhow::Result<Self> {
        if base.is_empty() {
            return Err(anyhow::anyhow!("empty base data"));
        }

        let header = base[0];
        let sequence_id = header >> 1;
        let is_need_advance_channel = (header & 0x01) != 0;

        let mime_codes: Vec<u8> = base[1..].to_vec();
        let item_count = mime_codes.len().max(1);

        if item_count <= 1 {
            let text = String::from_utf8_lossy(extend).to_string();
            Ok(Self {
                sequence_id,
                is_need_advance_channel,
                mime_codes,
                text: if text.is_empty() { None } else { Some(text) },
                items: vec![],
            })
        } else {
            let mut items = Vec::new();
            let mut offset = 0;
            while offset + 8 <= extend.len() {
                let idx = u32::from_le_bytes([
                    extend[offset],
                    extend[offset + 1],
                    extend[offset + 2],
                    extend[offset + 3],
                ]);
                offset += 4;
                let len = u32::from_le_bytes([
                    extend[offset],
                    extend[offset + 1],
                    extend[offset + 2],
                    extend[offset + 3],
                ]) as usize;
                offset += 4;
                let end = (offset + len).min(extend.len());
                let content = String::from_utf8_lossy(&extend[offset..end]).to_string();
                items.push((idx, content));
                offset = end;
            }
            Ok(Self {
                sequence_id,
                is_need_advance_channel,
                mime_codes,
                text: None,
                items,
            })
        }
    }

    /// 获取主要文本内容
    pub fn get_text(&self) -> Option<&str> {
        self.text
            .as_deref()
            .or_else(|| self.items.first().map(|(_, s)| s.as_str()))
    }
}

// ── 完整发送/接收管道 ──

/// EXPERIMENTAL: Full send pipeline using unconfirmed `[base_len][base][extend]` envelope.
///
/// Use `logical_channel::encode_module_payload` with confirmed `[module][body]`
/// format for production paths.
pub fn build_send_frames(
    fragmenter: &mut Fragmenter,
    encryptor: &mut AdvertisingEncryptor,
    data_type: u8,
    message_data: &MessageData,
) -> anyhow::Result<Vec<Vec<u8>>> {
    // 1. 序列化 MessageData
    let (base, extend) = message_data.to_message_bytes();

    // 2. 构造内层 payload: [base_len(2B LE)] [base] [extend]
    let mut payload = Vec::new();
    payload.extend_from_slice(&(base.len() as u16).to_le_bytes());
    payload.extend_from_slice(&base);
    payload.extend_from_slice(&extend);

    // 3. TransHeader 封装
    let th = TransHeader::new(data_type, payload.len() as u16);
    let mut inner_frame = Vec::new();
    inner_frame.extend_from_slice(&th.to_bytes());
    inner_frame.extend_from_slice(&payload);

    // 4. 构建加密明文 (7B 占位 + 实际数据)
    let mut plaintext = vec![0u8; ENCRYPT_OVERHEAD + inner_frame.len()];
    plaintext[ENCRYPT_OVERHEAD..].copy_from_slice(&inner_frame);

    // 5. 加密
    let wire_packet = encryptor.encrypt(&plaintext)?;

    // 6. 分片
    Ok(fragmenter.fragment(&wire_packet, FRAGMENT_MAX))
}

/// EXPERIMENTAL: Receive pipeline coupling reassembly + decryption +
/// MessageData parsing.  Real transport should decouple these layers.
///
/// Wire frame stream → reassemble → decrypt → parse TransHeader → MessageData
pub struct ReceivePipeline {
    reassembler: Reassembler,
    encryptor: AdvertisingEncryptor,
}

impl ReceivePipeline {
    pub fn new(encryptor: AdvertisingEncryptor) -> Self {
        Self {
            reassembler: Reassembler::new(),
            encryptor,
        }
    }

    /// 喂入一帧 (含 16B SignalingHeader), 若产出完整消息则返回
    pub fn feed(&mut self, frame: &[u8]) -> anyhow::Result<Option<(u8, MessageData)>> {
        // 1. 重组
        let wire_packet = match self.reassembler.feed(frame)? {
            Some(data) => data,
            None => return Ok(None),
        };

        // 2. 解密
        let plaintext = self
            .encryptor
            .decrypt(&wire_packet)
            .ok_or_else(|| anyhow::anyhow!("AES-GCM decrypt failed"))?;

        // 3. 解析 TransHeader (在 plaintext[7..])
        let inner = &plaintext[ENCRYPT_OVERHEAD..];
        let th =
            TransHeader::parse(inner).ok_or_else(|| anyhow::anyhow!("TransHeader parse failed"))?;

        let payload = &inner[TRANS_HEADER_LEN..TRANS_HEADER_LEN + th.payload_len() as usize];

        // 4. 解析 MessageData
        if payload.len() < 2 {
            return Err(anyhow::anyhow!("payload too short"));
        }
        let base_len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
        if payload.len() < 2 + base_len {
            return Err(anyhow::anyhow!("payload truncated"));
        }
        let base = &payload[2..2 + base_len];
        let extend = &payload[2 + base_len..];

        let msg = MessageData::from_message_bytes(base, extend)?;
        Ok(Some((th.data_type, msg)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_signaling_header_roundtrip() {
        let hdr = SignalingHeader::new(0x12345678, 0x9abcdef0, 200, 1, 3);
        let header_bytes = hdr.to_bytes();
        // parse expects the full frame (header + payload)
        let mut frame = vec![0u8; 16 + 200];
        frame[..16].copy_from_slice(&header_bytes);
        let parsed = SignalingHeader::parse(&frame).unwrap();
        assert_eq!(parsed.packet_id, 0x12345678);
        assert_eq!(parsed.counter, 0x9abcdef0);
        assert_eq!(parsed.payload_len, 200);
        assert_eq!(parsed.fragment_index, 1);
        assert_eq!(parsed.total_fragments, 3);
        assert_eq!(parsed.package_key(), ((0x12345678u64) << 32) | 0x9abcdef0);
    }

    #[test]
    fn test_signaling_header_rejects_bad_magic() {
        let mut bytes = [0u8; 16];
        bytes[0] = 0xAA; // wrong magic
        assert!(SignalingHeader::parse(&bytes).is_none());
    }

    #[test]
    fn test_fragment_and_reassemble() {
        let mut frag = Fragmenter::new();
        let data = vec![0xAB; 3000]; // needs multiple fragments
        let frames = frag.fragment(&data, 1416); // 16 header + 1400 payload
        assert!(frames.len() > 1);
        assert_eq!(frames.len(), 3); // ceil(3000/1400) = 3

        // All fragments should have valid headers
        let mut reassembler = Reassembler::new();
        let mut result = None;
        for frame in &frames {
            if let Ok(Some(data)) = reassembler.feed(frame) {
                result = Some(data);
            }
        }
        assert!(result.is_some());
        assert_eq!(result.unwrap(), vec![0xAB; 3000]);
    }

    #[test]
    fn test_trans_header_roundtrip() {
        let th = TransHeader::new(5, 100);
        let bytes = th.to_bytes();
        let parsed = TransHeader::parse(&bytes).unwrap();
        assert_eq!(parsed.data_type, 5);
        assert_eq!(parsed.payload_len(), 100);
        assert_eq!(parsed.total_len, 104);
    }

    #[test]
    fn test_aes_gcm_encrypt_decrypt() {
        let key = [0x42u8; 32];
        let gcm = MiAes256Gcm::new(&key);

        let iv = [0x00u8, 0x01];
        let plaintext = b"Hello, Xiaomi Clipboard!";

        let mut tag = [0u8; 4];
        let ct = gcm.encrypt(&iv, plaintext, &mut tag);

        let pt = gcm.decrypt(&iv, &ct, &tag).unwrap();
        assert_eq!(&pt, plaintext);
    }

    #[test]
    fn test_aes_gcm_wrong_tag_fails() {
        let key = [0x42u8; 32];
        let gcm = MiAes256Gcm::new(&key);

        let iv = [0x00u8, 0x01];
        let plaintext = b"Hello, Xiaomi Clipboard!";

        let mut tag = [0u8; 4];
        let ct = gcm.encrypt(&iv, plaintext, &mut tag);

        // Corrupt the tag
        tag[0] ^= 0x01;
        let pt = gcm.decrypt(&iv, &ct, &tag);
        assert!(pt.is_none());
    }

    #[test]
    fn test_advertising_encryptor_full_roundtrip() {
        let key = [0xABu8; 32];
        let mut enc = AdvertisingEncryptor::new(&key, 1);

        // 构造一个完整的 plaintext: [type][6B占位][TransHeader+payload]
        let mut plaintext = vec![0u8; 7 + 100];
        plaintext[0] = 0x05; // data_type for the encrypted payload
                             // TransHeader at plaintext[7..]

        let th = TransHeader::new(5, 96);
        plaintext[7..11].copy_from_slice(&th.to_bytes());
        // payload after TransHeader
        plaintext[11..].fill(0xCD);

        let wire = enc.encrypt(&plaintext).unwrap();
        assert_eq!(wire.len(), plaintext.len());

        // Decrypt with same encryptor (same key)
        let decrypted = enc.decrypt(&wire).unwrap();
        // Compare the encrypted portion (plaintext[7..])
        assert_eq!(&decrypted[7..], &plaintext[7..]);
        assert_eq!(decrypted[0], plaintext[0]);
    }

    #[test]
    fn test_message_data_text_roundtrip() {
        let msg = MessageData::new_text(3, "你好世界");
        let (base, extend) = msg.to_message_bytes();
        let parsed = MessageData::from_message_bytes(&base, &extend).unwrap();
        assert_eq!(parsed.sequence_id, 3);
        assert_eq!(parsed.get_text().unwrap(), "你好世界");
        assert!(!parsed.is_need_advance_channel);
    }

    #[test]
    fn test_message_data_long_text_advance_channel() {
        let long_text = "A".repeat(30000);
        let msg = MessageData::new_text(1, &long_text);
        assert!(msg.is_need_advance_channel);
        assert!(msg.text.is_none());
        let (_, extend) = msg.to_message_bytes();
        assert!(extend.is_empty());

        let multi = MessageData::from_clip(
            2,
            vec![0xEC, 0xEC],
            vec![(0, "a".repeat(2000)), (1, "b".repeat(100))],
        );
        let (_, multi_extend) = multi.to_message_bytes();
        assert_eq!(multi_extend.len(), 2008);
    }
    #[test]
    fn test_full_send_receive_pipeline() {
        let key = [0x55u8; 32];
        let mut frag = Fragmenter::new();
        let mut enc = AdvertisingEncryptor::new(&key, 1);
        let mut recv = ReceivePipeline::new(AdvertisingEncryptor::new(&key, 1));

        let msg = MessageData::new_text(1, "Hello from Linux clipboard sync!");
        let frames = build_send_frames(&mut frag, &mut enc, 5, &msg).unwrap();

        let mut result = None;
        for frame in &frames {
            if let Ok(Some((dt, parsed_msg))) = recv.feed(frame) {
                result = Some((dt, parsed_msg));
            }
        }

        assert!(result.is_some());
        let (data_type, parsed) = result.unwrap();
        assert_eq!(data_type, 5);
        assert_eq!(
            parsed.get_text().unwrap(),
            "Hello from Linux clipboard sync!"
        );
    }

    #[test]
    fn test_iv_counter_wraps() {
        let key = [0u8; 32];
        let mut enc = AdvertisingEncryptor::new(&key, 0xFFFF);
        assert_eq!(enc.current_iv(), 0xFFFF);

        let plaintext = vec![0u8; 20];
        let _ = enc.encrypt(&plaintext).unwrap();

        // Should wrap to 1
        assert_eq!(enc.current_iv(), 1);
    }

    #[test]
    fn test_decrypt_real_xiaomi17_ciphertext() {
        use base64::Engine;
        let key_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        let key_bytes = base64::engine::general_purpose::STANDARD
            .decode(key_b64)
            .unwrap();
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_bytes);

        // 105 字节 0xFCC0 扩展广播中的 Tag 0xA2 载荷 (44 字节):
        // [00, 00, 27, 02, e5, f5, 38, 7a, ct (36 字节)]
        let fcc0_tag_a2 = [
            0x00, 0x00, 0x27, 0x02, 0xe5, 0xf5, 0x38, 0x7a, 0x4d, 0x2a, 0x58, 0x83, 0xed, 0xbc,
            0x65, 0x7e, 0x69, 0xbc, 0x5e, 0x7e, 0x38, 0x3d, 0x4e, 0x71, 0x8d, 0x80, 0xc3, 0x6d,
            0x4b, 0x64, 0x70, 0x63, 0x38, 0x40, 0xe7, 0xa3, 0x44, 0x95, 0xa1, 0x9e, 0xd1, 0xad,
            0x35, 0xac,
        ];

        let encryptor = AdvertisingEncryptor::new(&key, 1);
        let pt = encryptor
            .decrypt_fcc0_payload(&fcc0_tag_a2)
            .expect("0xFCC0 Tag 0xA2 payload decryption succeeded");
        assert!(pt.ends_with(b"BLE_ONLY_TEST_123"));

        // 同时验证 7 字节通用 wire 封套解密
        let mut legacy_wire_data = Vec::new();
        legacy_wire_data.push(0x00); // msg_type
        legacy_wire_data.extend_from_slice(&[0x27, 0x02]); // iv_short
        legacy_wire_data.extend_from_slice(&[0xe5, 0xf5, 0x38, 0x7a]); // tag
        legacy_wire_data.extend_from_slice(&fcc0_tag_a2[8..]); // ct
        let legacy_pt = encryptor
            .decrypt(&legacy_wire_data)
            .expect("legacy wire decryption succeeded");
        assert!(legacy_pt.ends_with(b"BLE_ONLY_TEST_123"));
    }
}
