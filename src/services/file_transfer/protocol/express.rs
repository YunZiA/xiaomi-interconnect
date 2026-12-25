//! `libmiexpress-jni.so`（`ExpressChannelImpl`）TLV 与 ExpressDataSocket 线路编解码。

use anyhow::{Context, Result, bail};

pub const EXPRESS_SOCKET_HEADER_LEN: usize = 20;
pub const EXPRESS_SOCKET_MAGIC: u16 = 0x7663; // "cv"
pub const EXPRESS_STREAMLET_CHUNK_SIZE: usize = 128 * 1024; // 0x20000

const TLV_TYPE_INT8: u16 = 1;
const TLV_TYPE_INT32: u16 = 3;
const TLV_TYPE_INT64: u16 = 4;
const TLV_TYPE_STRING: u16 = 5;
const TLV_TYPE_NODES: u16 = 0x0100;
const TLV_TYPE_ONEOF_NODES: u16 = 0x0101;

const TLV_TAG_HANDSHAKE: i16 = 1;
const TLV_TAG_BYTES: i16 = 2;
const TLV_TAG_STREAM_SND: i16 = 3;
const TLV_TAG_STREAM_RCV_BEGIN: i16 = 4;
const TLV_TAG_STREAM_RCV_END: i16 = 5;
const TLV_TAG_STREAMLET: i16 = 0x0100;

/// 握手（标签 1）。独立兼容端与 WLAN 协商共用编码，标签 3、4 依通道解释。
#[derive(Clone, PartialEq, Eq)]
pub struct TlvHandshake {
    pub version: i32,
    pub protocol_version: i32,
    pub enc_mode: i32,
    /// WLAN 发送端只接受对端本次提供的非特权 TCP 端口。
    pub port_or_channel: i32,
    /// 兼容入口的服务名，或经认证通道交付的一次性数据密钥。
    pub service_or_key: Vec<u8>,
    pub connection_count: i8,
    pub use_primary: i8,
}

impl std::fmt::Debug for TlvHandshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 同一字段在协商数据通道时承载会话材料，不能在错误和跟踪中输出。
        f.debug_struct("TlvHandshake")
            .field("version", &self.version)
            .field("protocol_version", &self.protocol_version)
            .field("enc_mode", &self.enc_mode)
            .field("connection_count", &self.connection_count)
            .field("use_primary", &self.use_primary)
            .finish_non_exhaustive()
    }
}

impl Default for TlvHandshake {
    fn default() -> Self {
        Self {
            version: 0,
            protocol_version: 1,
            enc_mode: 0,
            port_or_channel: 0,
            service_or_key: b"com.miui.mishare.connectivity.ExpressChannel".to_vec(),
            connection_count: 1,
            use_primary: 0,
        }
    }
}

/// `TlvExpressFrame::TlvBytes`（`tag = 2`，`0x10b450`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvBytes {
    pub version: i32,
    pub data: Vec<u8>,
    pub msg_type: i8,
}

/// `TlvExpressFrame::TlvStreamSnd`（`tag = 3`，`0x10be70`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamSnd {
    pub version: i32,
    pub stream_id: i32,
    pub content_length: i64,
    pub header: Vec<u8>,
    pub filename: String,
    /// 小米互传 5.5.1 的 WLAN 流携带清单中的文件 ID，旧独立 TCP 入口携带 SHA-256。
    pub file_tag: String,
}

/// `TlvExpressFrame::TlvStreamRcvBegin`（`tag = 4`，`0x10b504`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvBegin {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamRcvEnd`（`tag = 5`，`0x10b5bc`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamRcvEnd {
    pub version: i32,
    pub stream_id: i32,
    pub status: i32,
}

/// `TlvExpressFrame::TlvStreamlet`（`tag = 0x0100`，`0x10bf88`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlvStreamlet {
    pub data: Vec<u8>,
    pub stream_id: i32,
    pub offset: i64,
    /// 独立 TCP 入口的结束标记。WLAN 数据流改为本分片正文长度，0 表示结束。
    pub state: i32,
}

/// 根级 `miexpress::channel::proto::TlvExpressFrame`（tag 为 `-1` 的 `TlvOneOfNodes`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlvExpressFrame {
    Handshake(TlvHandshake),
    Bytes(TlvBytes),
    StreamSnd(TlvStreamSnd),
    StreamRcvBegin(TlvStreamRcvBegin),
    StreamRcvEnd(TlvStreamRcvEnd),
    Streamlet(TlvStreamlet),
}

fn write_tlv_header(buf: &mut Vec<u8>, tlv_type: u16, tag: i16, data_len: usize) {
    buf.extend_from_slice(&tlv_type.to_be_bytes());
    buf.extend_from_slice(&tag.to_be_bytes());
    buf.extend_from_slice(&(data_len as u32).to_be_bytes());
}

fn write_tlv_i8(buf: &mut Vec<u8>, tag: i16, val: i8) {
    write_tlv_header(buf, TLV_TYPE_INT8, tag, 1);
    buf.push(val as u8);
}

fn write_tlv_i32(buf: &mut Vec<u8>, tag: i16, val: i32) {
    write_tlv_header(buf, TLV_TYPE_INT32, tag, 4);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn write_tlv_i64(buf: &mut Vec<u8>, tag: i16, val: i64) {
    write_tlv_header(buf, TLV_TYPE_INT64, tag, 8);
    buf.extend_from_slice(&val.to_be_bytes());
}

fn write_tlv_bytes(buf: &mut Vec<u8>, tag: i16, val: &[u8]) {
    write_tlv_header(buf, TLV_TYPE_STRING, tag, val.len());
    buf.extend_from_slice(val);
}

struct TlvCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TlvCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_u16(&mut self) -> Result<u16> {
        if self.remaining() < 2 {
            bail!("TLV buffer underflow reading u16");
        }
        let v = u16::from_be_bytes([self.bytes[self.pos], self.bytes[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    fn read_i16(&mut self) -> Result<i16> {
        Ok(self.read_u16()? as i16)
    }

    fn read_u32(&mut self) -> Result<u32> {
        if self.remaining() < 4 {
            bail!("TLV buffer underflow reading u32");
        }
        let v = u32::from_be_bytes([
            self.bytes[self.pos],
            self.bytes[self.pos + 1],
            self.bytes[self.pos + 2],
            self.bytes[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    fn read_header(&mut self) -> Result<(u16, i16, &'a [u8])> {
        let tlv_type = self.read_u16()?;
        let tag = self.read_i16()?;
        let len = self.read_u32()? as usize;
        if self.remaining() < len {
            bail!(
                "TLV node payload length {len} exceeds remaining {}",
                self.remaining()
            );
        }
        let slice = &self.bytes[self.pos..self.pos + len];
        self.pos += len;
        Ok((tlv_type, tag, slice))
    }
}

fn parse_i32_payload(slice: &[u8]) -> Result<i32> {
    if slice.len() != 4 {
        bail!("Expected 4-byte TLV int32 payload, got {}", slice.len());
    }
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_i64_payload(slice: &[u8]) -> Result<i64> {
    if slice.len() != 8 {
        bail!("Expected 8-byte TLV int64 payload, got {}", slice.len());
    }
    Ok(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_i8_payload(slice: &[u8]) -> Result<i8> {
    if slice.len() != 1 {
        bail!("Expected 1-byte TLV int8 payload, got {}", slice.len());
    }
    Ok(slice[0] as i8)
}

impl TlvExpressFrame {
    /// WLAN 协商只接受完整且无歧义的控制帧。旧入口的宽松解析会补缺省值，
    /// 不能把缺失的许可字段、重复字段或尾随内容当作一次有效授权。
    pub(crate) fn decode_control(bytes: &[u8]) -> Result<Self> {
        let frame = Self::decode(bytes)?;
        if frame.encode() != bytes {
            bail!("互传控制帧的字段或长度不规范");
        }
        Ok(frame)
    }

    /// 序列化为与 `libmiexpress-jni.so` 一致的 `TlvExpressFrame` 线格式字节。
    pub fn encode(&self) -> Vec<u8> {
        let mut branch_children = Vec::new();
        let branch_tag: i16 = match self {
            Self::Handshake(h) => {
                write_tlv_i32(&mut branch_children, 0, h.version);
                write_tlv_i32(&mut branch_children, 1, h.protocol_version);
                write_tlv_i32(&mut branch_children, 2, h.enc_mode);
                write_tlv_i32(&mut branch_children, 3, h.port_or_channel);
                write_tlv_bytes(&mut branch_children, 4, &h.service_or_key);
                write_tlv_i8(&mut branch_children, 5, h.connection_count);
                write_tlv_i8(&mut branch_children, 6, h.use_primary);
                TLV_TAG_HANDSHAKE
            }
            Self::Bytes(b) => {
                write_tlv_i32(&mut branch_children, 0, b.version);
                write_tlv_bytes(&mut branch_children, 1, &b.data);
                write_tlv_i8(&mut branch_children, 2, b.msg_type);
                TLV_TAG_BYTES
            }
            Self::StreamSnd(s) => {
                write_tlv_i32(&mut branch_children, 0, s.version);
                write_tlv_i32(&mut branch_children, 1, s.stream_id);
                write_tlv_i64(&mut branch_children, 2, s.content_length);
                write_tlv_bytes(&mut branch_children, 3, &s.header);
                write_tlv_bytes(&mut branch_children, 4, s.filename.as_bytes());
                write_tlv_bytes(&mut branch_children, 5, s.file_tag.as_bytes());
                TLV_TAG_STREAM_SND
            }
            Self::StreamRcvBegin(r) => {
                write_tlv_i32(&mut branch_children, 0, r.version);
                write_tlv_i32(&mut branch_children, 1, r.stream_id);
                write_tlv_i32(&mut branch_children, 2, r.status);
                TLV_TAG_STREAM_RCV_BEGIN
            }
            Self::StreamRcvEnd(r) => {
                write_tlv_i32(&mut branch_children, 0, r.version);
                write_tlv_i32(&mut branch_children, 1, r.stream_id);
                write_tlv_i32(&mut branch_children, 2, r.status);
                TLV_TAG_STREAM_RCV_END
            }
            Self::Streamlet(c) => {
                write_tlv_bytes(&mut branch_children, 0, &c.data);
                write_tlv_i32(&mut branch_children, 1, c.stream_id);
                write_tlv_i64(&mut branch_children, 2, c.offset);
                write_tlv_i32(&mut branch_children, 3, c.state);
                TLV_TAG_STREAMLET
            }
        };

        let mut branch_node = Vec::with_capacity(8 + branch_children.len());
        write_tlv_header(
            &mut branch_node,
            TLV_TYPE_NODES,
            branch_tag,
            branch_children.len(),
        );
        branch_node.extend_from_slice(&branch_children);

        let root_data_len = 2 + branch_node.len();
        let mut out = Vec::with_capacity(8 + root_data_len);
        write_tlv_header(&mut out, TLV_TYPE_ONEOF_NODES, -1, root_data_len);
        out.extend_from_slice(&branch_tag.to_be_bytes());
        out.extend_from_slice(&branch_node);
        out
    }

    /// 从 `libmiexpress-jni.so` 的 `TlvExpressFrame` 线格式字节反序列化。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut root_cursor = TlvCursor::new(bytes);
        let (root_type, root_tag, root_body) = root_cursor.read_header()?;
        if root_type != TLV_TYPE_ONEOF_NODES || root_tag != -1 {
            bail!("Invalid TlvExpressFrame root header: type={root_type:#x} tag={root_tag}");
        }
        let mut oneof_cursor = TlvCursor::new(root_body);
        let value_tag = oneof_cursor.read_i16()?;
        let (branch_type, branch_tag, branch_body) = oneof_cursor.read_header()?;
        if branch_type != TLV_TYPE_NODES || branch_tag != value_tag {
            bail!(
                "TlvExpressFrame branch mismatch: value_tag={value_tag} branch_type={branch_type:#x} branch_tag={branch_tag}"
            );
        }
        let mut sub = TlvCursor::new(branch_body);
        match value_tag {
            TLV_TAG_HANDSHAKE => {
                let mut h = TlvHandshake::default();
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => h.version = parse_i32_payload(val)?,
                        1 => h.protocol_version = parse_i32_payload(val)?,
                        2 => h.enc_mode = parse_i32_payload(val)?,
                        3 => h.port_or_channel = parse_i32_payload(val)?,
                        4 => h.service_or_key = val.to_vec(),
                        5 => h.connection_count = parse_i8_payload(val)?,
                        6 => h.use_primary = parse_i8_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Handshake(h))
            }
            TLV_TAG_BYTES => {
                let mut b = TlvBytes {
                    version: 0,
                    data: Vec::new(),
                    msg_type: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => b.version = parse_i32_payload(val)?,
                        1 => b.data = val.to_vec(),
                        2 => b.msg_type = parse_i8_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Bytes(b))
            }
            TLV_TAG_STREAM_SND => {
                let mut s = TlvStreamSnd {
                    version: 0,
                    stream_id: -1,
                    content_length: -1,
                    header: Vec::new(),
                    filename: String::new(),
                    file_tag: String::new(),
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => s.version = parse_i32_payload(val)?,
                        1 => s.stream_id = parse_i32_payload(val)?,
                        2 => s.content_length = parse_i64_payload(val)?,
                        3 => s.header = val.to_vec(),
                        4 => s.filename = String::from_utf8_lossy(val).into_owned(),
                        5 => s.file_tag = String::from_utf8_lossy(val).into_owned(),
                        _ => {}
                    }
                }
                Ok(Self::StreamSnd(s))
            }
            TLV_TAG_STREAM_RCV_BEGIN => {
                let mut r = TlvStreamRcvBegin {
                    version: 0,
                    stream_id: -1,
                    status: 1,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => r.version = parse_i32_payload(val)?,
                        1 => r.stream_id = parse_i32_payload(val)?,
                        2 => r.status = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::StreamRcvBegin(r))
            }
            TLV_TAG_STREAM_RCV_END => {
                let mut r = TlvStreamRcvEnd {
                    version: 0,
                    stream_id: -1,
                    status: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => r.version = parse_i32_payload(val)?,
                        1 => r.stream_id = parse_i32_payload(val)?,
                        2 => r.status = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::StreamRcvEnd(r))
            }
            TLV_TAG_STREAMLET => {
                let mut c = TlvStreamlet {
                    data: Vec::new(),
                    stream_id: -1,
                    offset: 0,
                    state: 0,
                };
                while sub.remaining() > 0 {
                    let (_t, tag, val) = sub.read_header()?;
                    match tag {
                        0 => c.data = val.to_vec(),
                        1 => c.stream_id = parse_i32_payload(val)?,
                        2 => c.offset = parse_i64_payload(val)?,
                        3 => c.state = parse_i32_payload(val)?,
                        _ => {}
                    }
                }
                Ok(Self::Streamlet(c))
            }
            other => bail!("Unsupported TlvExpressFrame branch tag {other}"),
        }
    }
}

/// 将 `TlvExpressFrame` 编码为 20 字节头的 `ExpressDataSocket` 数据包（头长 `0x14`、魔数 `0x7663`）；
/// 提供 `key` 时使用 AES-128-GCM 加密（`ExpressDataSocket::EncProc` @ `0x11e964`）。
pub fn encode_express_socket_packet(
    frame: &TlvExpressFrame,
    key: Option<&[u8; 16]>,
) -> Result<Vec<u8>> {
    use aes_gcm::{
        Aes128Gcm, Nonce,
        aead::{Aead, KeyInit},
    };
    use rand::Rng;

    let raw_tlv = frame.encode();
    let mut iv = [0u8; 12];
    let (encrypted_flag, payload) = if let Some(k) = key {
        rand::rng().fill_bytes(&mut iv);
        let cipher =
            Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let ciphertext = cipher
            .encrypt(
                &Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"),
                raw_tlv.as_slice(),
            )
            .map_err(|_| anyhow::anyhow!("ExpressDataSocket AES-128-GCM encryption failed"))?;
        (0x8000_0000u32, ciphertext)
    } else {
        (0u32, raw_tlv)
    };
    let len_field = encrypted_flag | (payload.len() as u32 & 0x7FFF_FFFF);
    let mut out = Vec::with_capacity(EXPRESS_SOCKET_HEADER_LEN + payload.len());
    out.push(EXPRESS_SOCKET_HEADER_LEN as u8);
    out.push(0);
    out.extend_from_slice(&EXPRESS_SOCKET_MAGIC.to_be_bytes());
    out.extend_from_slice(&len_field.to_be_bytes());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn parse_express_socket_header(
    header: &[u8; EXPRESS_SOCKET_HEADER_LEN],
) -> Result<(bool, usize, [u8; 12])> {
    if header[0] as usize != EXPRESS_SOCKET_HEADER_LEN {
        bail!("Unexpected ExpressDataSocket header length {}", header[0]);
    }
    let magic_be = u16::from_be_bytes([header[2], header[3]]);
    let magic_le = u16::from_le_bytes([header[2], header[3]]);
    if magic_be != EXPRESS_SOCKET_MAGIC && magic_le != EXPRESS_SOCKET_MAGIC {
        bail!("Invalid ExpressDataSocket magic {magic_be:#06x}");
    }
    let flags_and_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let encrypted = (flags_and_len & 0x8000_0000) != 0;
    let payload_len = (flags_and_len & 0x7FFF_FFFF) as usize;
    if payload_len > 16 * 1024 * 1024 {
        bail!("ExpressDataSocket payload too large: {payload_len}");
    }
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&header[8..20]);
    Ok((encrypted, payload_len, iv))
}

pub fn decode_express_socket_body(
    encrypted: bool,
    iv: &[u8; 12],
    body: &[u8],
    key: Option<&[u8; 16]>,
) -> Result<TlvExpressFrame> {
    use aes_gcm::{
        Aes128Gcm, Nonce,
        aead::{Aead, KeyInit},
    };
    if encrypted {
        let k =
            key.context("ExpressDataSocket frame is encrypted but no AES-128 key was supplied")?;
        let cipher =
            Aes128Gcm::new_from_slice(k).map_err(|_| anyhow::anyhow!("invalid AES-128 key"))?;
        let plaintext = cipher
            .decrypt(
                &Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"),
                body,
            )
            .map_err(|_| anyhow::anyhow!("ExpressDataSocket AES-128-GCM decryption failed"))?;
        TlvExpressFrame::decode(&plaintext)
    } else {
        TlvExpressFrame::decode(body)
    }
}

/// 向 Tokio 流异步写入 `ExpressDataSocket` 帧。
pub async fn write_express_socket_frame<W: tokio::io::AsyncWriteExt + Unpin>(
    writer: &mut W,
    frame: &TlvExpressFrame,
    key: Option<&[u8; 16]>,
) -> Result<()> {
    let pkt = encode_express_socket_packet(frame, key)?;
    writer.write_all(&pkt).await?;
    writer.flush().await?;
    Ok(())
}

/// 从 Tokio 流异步读取 `ExpressDataSocket` 帧。
pub async fn read_express_socket_frame<R: tokio::io::AsyncReadExt + Unpin>(
    reader: &mut R,
    key: Option<&[u8; 16]>,
) -> Result<TlvExpressFrame> {
    let mut header = [0u8; EXPRESS_SOCKET_HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let (encrypted, payload_len, iv) = parse_express_socket_header(&header)?;
    let mut body = vec![0u8; payload_len];
    reader.read_exact(&mut body).await?;
    decode_express_socket_body(encrypted, &iv, &body, key)
}
