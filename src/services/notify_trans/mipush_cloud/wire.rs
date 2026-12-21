//! MiPush 既有线路编解码与加密封装，独立于账号、连接管理和业务投递。

use super::XMPUSH_RSA_MODULUS;
use std::{collections::BTreeMap, io::Read, net::TcpStream};
use anyhow::bail;
use base64::Engine;
use flate2::read::{GzDecoder, ZlibDecoder};
use rand::Rng;

/// 1024 位大端无符号整数（内部按小端 limb 顺序存储 16 个 `u64`）。
#[derive(Clone, Copy, PartialEq, Eq)]
struct U1024([u64; 16]);

impl U1024 {
    fn from_be_bytes(bytes: &[u8; 128]) -> Self {
        let mut limbs = [0u64; 16];
        for i in 0..16 {
            let start = (15 - i) * 8;
            limbs[i] = u64::from_be_bytes(bytes[start..start + 8].try_into().unwrap());
        }
        Self(limbs)
    }

    fn to_be_bytes(self) -> [u8; 128] {
        let mut out = [0u8; 128];
        for i in 0..16 {
            let start = (15 - i) * 8;
            out[start..start + 8].copy_from_slice(&self.0[i].to_be_bytes());
        }
        out
    }

    fn ge(&self, other: &Self) -> bool {
        for i in (0..16).rev() {
            if self.0[i] != other.0[i] {
                return self.0[i] > other.0[i];
            }
        }
        true
    }

    fn sub_assign(&mut self, other: &Self) {
        let mut borrow = 0u64;
        for i in 0..16 {
            let (d1, b1) = self.0[i].overflowing_sub(other.0[i]);
            let (d2, b2) = d1.overflowing_sub(borrow);
            self.0[i] = d2;
            borrow = u64::from(b1 || b2);
        }
    }

    fn add_mod(&mut self, other: &Self, modulus: &Self) {
        let mut carry = 0u64;
        for i in 0..16 {
            let (s1, c1) = self.0[i].overflowing_add(other.0[i]);
            let (s2, c2) = s1.overflowing_add(carry);
            self.0[i] = s2;
            carry = u64::from(c1 || c2);
        }
        if carry != 0 || self.ge(modulus) {
            self.sub_assign(modulus);
        }
    }

    fn mul_mod(&self, other: &Self, modulus: &Self) -> Self {
        let mut res = Self([0u64; 16]);
        for i in (0..16).rev() {
            let word = other.0[i];
            for bit in (0..64).rev() {
                let mut doubled = res;
                doubled.add_mod(&res, modulus);
                res = doubled;
                if ((word >> bit) & 1) != 0 {
                    res.add_mod(self, modulus);
                }
            }
        }
        res
    }
}

pub(super) fn rsa1024_encrypt_pkcs1v15(plaintext: &[u8]) -> String {
    let n = U1024::from_be_bytes(&XMPUSH_RSA_MODULUS);
    let chunk_size = 128 - 11;
    let mut out = Vec::with_capacity(((plaintext.len() / chunk_size) + 1) * 128);
    let mut rng = rand::rng();

    for chunk in plaintext.chunks(chunk_size) {
        let pad_len = 128 - 3 - chunk.len();
        let mut block = [0u8; 128];
        block[0] = 0x00;
        block[1] = 0x02;
        for b in &mut block[2..2 + pad_len] {
            let mut r = [0u8; 1];
            loop {
                rng.fill_bytes(&mut r);
                if r[0] != 0 {
                    *b = r[0];
                    break;
                }
            }
        }
        block[2 + pad_len] = 0x00;
        block[3 + pad_len..].copy_from_slice(chunk);

        let m = U1024::from_be_bytes(&block);
        // 公钥指数 e = 65537 = 2^16 + 1
        let mut acc = m;
        for _ in 0..16 {
            acc = acc.mul_mod(&acc, &n);
        }
        acc = acc.mul_mod(&m, &n);
        out.extend_from_slice(&acc.to_be_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(out)
}

pub(super) fn rc4_crypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j = 0usize;
    for i in 0..256 {
        j = (j + usize::from(s[i]) + usize::from(key[i % key.len()])) & 0xff;
        s.swap(i, j);
    }
    let mut i = 0usize;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = (i + 1) & 0xff;
        j = (j + usize::from(s[i])) & 0xff;
        s.swap(i, j);
        let k = s[(usize::from(s[i]) + usize::from(s[j])) & 0xff];
        out.push(b ^ k);
    }
    out
}

fn adler32_checksum(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

// --- Slim 协议使用的 Protobuf 编解码辅助函数（`x1`、`b2`、`c2`、`z1`、`a2`）---

fn pb_varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    while v >= 0x80 {
        out.push(((v & 0x7f) as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
    out
}

pub(super) fn pb_field_varint(tag: u32, val: u64) -> Vec<u8> {
    let mut out = pb_varint(u64::from(tag << 3));
    out.extend_from_slice(&pb_varint(val));
    out
}

pub(super) fn pb_field_bytes(tag: u32, data: &[u8]) -> Vec<u8> {
    let mut out = pb_varint(u64::from((tag << 3) | 2));
    out.extend_from_slice(&pb_varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

pub(super) fn pb_field_str(tag: u32, s: &str) -> Vec<u8> {
    pb_field_bytes(tag, s.as_bytes())
}

#[derive(Default)]
pub(super) struct PbFields {
    pub(super) varints: BTreeMap<u32, u64>,
    pub(super) bytes: BTreeMap<u32, Vec<u8>>,
}

impl PbFields {
    pub(super) fn get_str(&self, tag: u32) -> Option<String> {
        self.bytes
            .get(&tag)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

pub(super) fn pb_parse(data: &[u8]) -> anyhow::Result<PbFields> {
    let mut idx = 0usize;
    let mut out = PbFields::default();
    while idx < data.len() {
        let (tag_wire, next) = read_varint(data, idx)?;
        idx = next;
        let tag = (tag_wire >> 3) as u32;
        let wire = (tag_wire & 7) as u8;
        match wire {
            0 => {
                let (val, n) = read_varint(data, idx)?;
                idx = n;
                out.varints.insert(tag, val);
            }
            2 => {
                let (len, n) = read_varint(data, idx)?;
                idx = n;
                let end = idx.saturating_add(len as usize);
                if end > data.len() {
                    bail!("protobuf length out of bounds");
                }
                out.bytes.insert(tag, data[idx..end].to_vec());
                idx = end;
            }
            1 => idx = idx.saturating_add(8),
            5 => idx = idx.saturating_add(4),
            _ => bail!("unsupported protobuf wire type {wire}"),
        }
    }
    Ok(out)
}

fn read_varint(data: &[u8], mut idx: usize) -> anyhow::Result<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if idx >= data.len() || shift >= 64 {
            bail!("truncated varint");
        }
        let b = data[idx];
        idx += 1;
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok((val, idx));
        }
        shift += 7;
    }
}

// --- Thrift BinaryProtocol 编解码辅助函数（`v5`、`z5`、`a6`、`c6`、`k5`、`l5`、`n5`、`p5`）---

pub(super) const T_STOP: u8 = 0;
const T_BOOL: u8 = 2;
const T_BYTE: u8 = 3;
const T_DOUBLE: u8 = 4;
const T_I16: u8 = 6;
const T_I32: u8 = 8;
const T_I64: u8 = 10;
const T_STRING: u8 = 11;
const T_STRUCT: u8 = 12;
const T_MAP: u8 = 13;
const T_SET: u8 = 14;
const T_LIST: u8 = 15;

fn th_field(ftype: u8, fid: i16) -> [u8; 3] {
    let [hi, lo] = fid.to_be_bytes();
    [ftype, hi, lo]
}

pub(super) fn th_bool(fid: i16, val: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    out.extend_from_slice(&th_field(T_BOOL, fid));
    out.push(u8::from(val));
    out
}

pub(super) fn th_i16(fid: i16, val: i16) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.extend_from_slice(&th_field(T_I16, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

pub(super) fn th_i32(fid: i16, val: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(7);
    out.extend_from_slice(&th_field(T_I32, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

pub(super) fn th_i64(fid: i16, val: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.extend_from_slice(&th_field(T_I64, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

pub(super) fn th_bytes(fid: i16, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + bytes.len());
    out.extend_from_slice(&th_field(T_STRING, fid));
    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

pub(super) fn th_str(fid: i16, s: &str) -> Vec<u8> {
    th_bytes(fid, s.as_bytes())
}

pub(super) fn th_struct(fid: i16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&th_field(T_STRUCT, fid));
    out.extend_from_slice(body);
    out.push(T_STOP);
    out
}

#[derive(Debug, Clone)]
pub(super) enum ThVal {
    Bool(bool),
    I32(i32),
    I64(i64),
    Bytes(Vec<u8>),
    Struct(BTreeMap<i16, ThVal>),
}

impl ThVal {
    pub(super) fn as_i32(&self) -> Option<i32> {
        match self {
            Self::I32(v) => Some(*v),
            _ => None,
        }
    }

    pub(super) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I64(v) => Some(*v),
            _ => None,
        }
    }

    pub(super) fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub(super) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub(super) fn as_str(&self) -> Option<String> {
        self.as_bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub(super) fn as_struct(&self) -> Option<&BTreeMap<i16, ThVal>> {
        match self {
            Self::Struct(m) => Some(m),
            _ => None,
        }
    }
}

fn th_skip(data: &[u8], mut idx: usize, ftype: u8) -> anyhow::Result<usize> {
    match ftype {
        T_BOOL | T_BYTE => Ok(idx + 1),
        T_I16 => Ok(idx + 2),
        T_I32 => Ok(idx + 4),
        T_I64 | T_DOUBLE => Ok(idx + 8),
        T_STRING => {
            if idx + 4 > data.len() {
                bail!("thrift string eof");
            }
            let len = i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap()) as usize;
            Ok(idx + 4 + len)
        }
        T_STRUCT => loop {
            if idx >= data.len() {
                bail!("thrift struct eof");
            }
            let t = data[idx];
            idx += 1;
            if t == T_STOP {
                return Ok(idx);
            }
            idx += 2;
            idx = th_skip(data, idx, t)?;
        },
        T_MAP => {
            if idx + 6 > data.len() {
                bail!("thrift map eof");
            }
            let kt = data[idx];
            let vt = data[idx + 1];
            let sz = i32::from_be_bytes(data[idx + 2..idx + 6].try_into().unwrap()).max(0) as usize;
            idx += 6;
            for _ in 0..sz {
                idx = th_skip(data, idx, kt)?;
                idx = th_skip(data, idx, vt)?;
            }
            Ok(idx)
        }
        T_LIST | T_SET => {
            if idx + 5 > data.len() {
                bail!("thrift list eof");
            }
            let et = data[idx];
            let sz = i32::from_be_bytes(data[idx + 1..idx + 5].try_into().unwrap()).max(0) as usize;
            idx += 5;
            for _ in 0..sz {
                idx = th_skip(data, idx, et)?;
            }
            Ok(idx)
        }
        _ => bail!("unknown thrift field type {ftype}"),
    }
}

pub(super) fn th_parse_struct(data: &[u8], mut idx: usize) -> anyhow::Result<(BTreeMap<i16, ThVal>, usize)> {
    let mut out = BTreeMap::new();
    while idx < data.len() {
        let ftype = data[idx];
        idx += 1;
        if ftype == T_STOP {
            break;
        }
        if idx + 2 > data.len() {
            bail!("thrift field header eof");
        }
        let fid = i16::from_be_bytes([data[idx], data[idx + 1]]);
        idx += 2;
        match ftype {
            T_BOOL => {
                if idx >= data.len() {
                    bail!("thrift bool eof");
                }
                out.insert(fid, ThVal::Bool(data[idx] != 0));
                idx += 1;
            }
            T_I32 => {
                if idx + 4 > data.len() {
                    bail!("thrift i32 eof");
                }
                let v = i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap());
                out.insert(fid, ThVal::I32(v));
                idx += 4;
            }
            T_I64 => {
                if idx + 8 > data.len() {
                    bail!("thrift i64 eof");
                }
                let v = i64::from_be_bytes(data[idx..idx + 8].try_into().unwrap());
                out.insert(fid, ThVal::I64(v));
                idx += 8;
            }
            T_STRING => {
                if idx + 4 > data.len() {
                    bail!("thrift string len eof");
                }
                let len =
                    i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap()).max(0) as usize;
                idx += 4;
                if idx + len > data.len() {
                    bail!("thrift string body eof");
                }
                out.insert(fid, ThVal::Bytes(data[idx..idx + len].to_vec()));
                idx += len;
            }
            T_STRUCT => {
                let (sub, next) = th_parse_struct(data, idx)?;
                out.insert(fid, ThVal::Struct(sub));
                idx = next;
            }
            T_MAP => {
                if idx + 6 > data.len() {
                    bail!("thrift map header eof");
                }
                let kt = data[idx];
                let vt = data[idx + 1];
                let sz =
                    i32::from_be_bytes(data[idx + 2..idx + 6].try_into().unwrap()).max(0) as usize;
                idx += 6;
                for _ in 0..sz {
                    idx = th_skip(data, idx, kt)?;
                    idx = th_skip(data, idx, vt)?;
                }
            }
            _ => {
                idx = th_skip(data, idx, ftype)?;
            }
        }
    }
    Ok((out, idx))
}

pub(super) fn decompress_push_payload(data: &[u8]) -> Vec<u8> {
    if data.len() > 15 && &data[..4] == b"PUSH" {
        let comp_type = data[6];
        let body = &data[15..];
        if comp_type == 2 {
            let mut dec = GzDecoder::new(body);
            let mut out = Vec::new();
            if dec.read_to_end(&mut out).is_ok() {
                return out;
            }
        } else if comp_type == 1 {
            let mut dec = ZlibDecoder::new(body);
            let mut out = Vec::new();
            if dec.read_to_end(&mut out).is_ok() {
                return out;
            }
        }
    }
    data.to_vec()
}

pub(super) fn build_slim_frame(
    header_pb: &[u8],
    payload: &[u8],
    session_key: Option<&[u8]>,
    blob_type: u16,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + header_pb.len() + payload.len());
    body.extend_from_slice(&blob_type.to_be_bytes());
    body.extend_from_slice(&(header_pb.len() as u16).to_be_bytes());
    body.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    body.extend_from_slice(header_pb);
    body.extend_from_slice(payload);

    if let Some(key) = session_key {
        body = rc4_crypt(key, &body);
    }

    let mut pkt = Vec::with_capacity(12 + body.len());
    pkt.extend_from_slice(&0xC2FEu16.to_be_bytes());
    pkt.extend_from_slice(&5u16.to_be_bytes());
    pkt.extend_from_slice(&(body.len() as u32).to_be_bytes());
    pkt.extend_from_slice(&body);
    let crc = adler32_checksum(&pkt);
    pkt.extend_from_slice(&crc.to_be_bytes());
    pkt
}

fn read_exact_or_timeout(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut total = 0;
    while total < buf.len() {
        match stream.read(&mut buf[total..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "server closed connection",
                ));
            }
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn read_slim_frame(
    stream: &mut TcpStream,
    session_key: Option<&[u8]>,
) -> anyhow::Result<(u16, PbFields, Vec<u8>)> {
    let mut hdr = [0u8; 8];
    read_exact_or_timeout(stream, &mut hdr)?;
    let magic = u16::from_be_bytes([hdr[0], hdr[1]]);
    let ver = u16::from_be_bytes([hdr[2], hdr[3]]);
    let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if magic != 0xC2FE || ver != 5 || len > 65536 {
        bail!("invalid Slim frame header magic={magic:#x} ver={ver} len={len}");
    }
    let mut body = vec![0u8; len];
    read_exact_or_timeout(stream, &mut body)?;
    let mut crc_buf = [0u8; 4];
    read_exact_or_timeout(stream, &mut crc_buf)?;
    let expected_crc = u32::from_be_bytes(crc_buf);

    let mut check_input = Vec::with_capacity(8 + len);
    check_input.extend_from_slice(&hdr);
    check_input.extend_from_slice(&body);
    if adler32_checksum(&check_input) != expected_crc {
        bail!("Slim frame Adler32 CRC mismatch");
    }
    if let Some(key) = session_key {
        body = rc4_crypt(key, &body);
    }
    if len < 8 {
        return Ok((0, PbFields::default(), Vec::new()));
    }
    let btype = u16::from_be_bytes([body[0], body[1]]);
    let hlen = u16::from_be_bytes([body[2], body[3]]) as usize;
    let plen = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
    if 8 + hlen + plen > body.len() {
        bail!("Slim inner frame lengths exceed body");
    }
    let h_pb = pb_parse(&body[8..8 + hlen])?;
    let p_bytes = body[8 + hlen..8 + hlen + plen].to_vec();
    Ok((btype, h_pb, p_bytes))
}
