//! MiShare (`miShareBasic` / `ExpressDataSocket`) inbound TLV framing, encryption, and TCP receiver helpers.

#![allow(unused_imports)]
use super::*;

static NEXT_EXPRESS_TCP_PORT: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(14931);


pub(super) fn bind_express_tcp_listener() -> std::io::Result<std::net::TcpListener> {
    for _ in 0..30 {
        let port = NEXT_EXPRESS_TCP_PORT
            .fetch_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |cur| Some(if cur >= 14960 { 14931 } else { cur + 1 }),
            )
            .unwrap_or(14931);
        if let Ok(listener) = std::net::TcpListener::bind(("0.0.0.0", port)) {
            return Ok(listener);
        }
    }
    std::net::TcpListener::bind("0.0.0.0:0")
}


/// Handles a MiShare control frame that may be wrapped in `TlvExpressFrame::Bytes`
/// (`[0x01, 0x01, 0xff, 0xff]`).
pub fn handle_mishare_business_payload(payload: &[u8]) -> Option<Vec<u8>> {
    let is_express_tlv = payload.starts_with(&[0x01, 0x01, 0xff, 0xff]);
    let raw_proto_slice = if let Ok(
        crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(tlv_b),
    ) = crate::services::file_transfer::protocol::TlvExpressFrame::decode(payload)
    {
        tlv_b.data
    } else if is_express_tlv {
        payload
            .windows(3)
            .position(|w| w == &[0x08, 0x01, 0x12] || w == &[0x08, 0x07, 0x12])
            .map(|pos| payload[pos..].to_vec())
            .unwrap_or_else(|| payload.to_vec())
    } else {
        payload.to_vec()
    };
    let raw_resp =
        crate::services::file_transfer::protocol::try_handle_mishare_control_frame(&raw_proto_slice)?;
    if is_express_tlv {
        Some(wrap_tlv_tag2_frame(&raw_resp))
    } else {
        Some(raw_resp)
    }
}


/// Resolve user's MiShare / downloads folder across localized Linux desktop environments.
pub fn resolve_download_dir() -> std::path::PathBuf {
    let custom_cfg = crate::daemon::default_data_directory().join("mishare_save_dir.txt");
    if let Ok(raw) = std::fs::read_to_string(&custom_cfg) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = std::path::PathBuf::from(trimmed);
            if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
                return p;
            }
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR").map(std::path::PathBuf::from) {
        if xdg.is_dir() {
            return xdg;
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let zh = home.join("下载");
        if zh.is_dir() {
            return zh;
        }
        let en = home.join("Downloads");
        if en.is_dir() {
            return en;
        }
    }
    std::env::temp_dir()
}

/// Persist custom MiShare save directory.
pub fn set_download_dir(dir_path: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir_path)?;
    let cfg_dir = crate::daemon::default_data_directory();
    std::fs::create_dir_all(&cfg_dir)?;
    let custom_cfg = cfg_dir.join("mishare_save_dir.txt");
    std::fs::write(custom_cfg, dir_path.to_string_lossy().as_bytes())?;
    Ok(())
}

pub fn build_tlv_handshake_frame(data_port: u16, transport_key: &[u8; 32]) -> Vec<u8> {
    let mut subnodes = Vec::new();
    // node 0: type 3 (INT32), tag 0, len 4, val = 0 (status = 0)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // node 1: type 3 (INT32), tag 1, len 4, val = 1 (ab = 1, advance_channel)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&1_i32.to_be_bytes());
    // node 2: type 3 (INT32), tag 2, len 4, val = 0 (enable_multilinks = 0)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // node 3: type 3 (INT32), tag 3, len 4, val = data_port
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&i32::from(data_port).to_be_bytes());

    // node 4: type 5 (STRING/BYTES), tag 4, len 32, val = transport_key
    subnodes.extend_from_slice(&5_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u16.to_be_bytes());
    subnodes.extend_from_slice(&32_u32.to_be_bytes());
    subnodes.extend_from_slice(transport_key);
    // node 5: type 1 (INT8), tag 5, len 1, val = 1 (data_conns = 1)
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&5_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u32.to_be_bytes());
    subnodes.push(1);
    // node 6: type 1 (INT8), tag 6, len 1, val = 1 (use_primary = 1)
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&6_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u32.to_be_bytes());
    subnodes.push(1);
    // TlvHandshake node: type 0x0100 (TlvNodes), tag 1
    let handshake_len = u32::try_from(subnodes.len()).unwrap();
    let mut handshake_node = Vec::with_capacity(8 + subnodes.len());
    handshake_node.extend_from_slice(&0x0100_u16.to_be_bytes());
    handshake_node.extend_from_slice(&1_u16.to_be_bytes());
    handshake_node.extend_from_slice(&handshake_len.to_be_bytes());
    handshake_node.extend_from_slice(&subnodes);

    // Inside TlvOneOfNodes:
    // variant tag: u16 BE = 1 (TlvHandshake) + handshake_node
    let mut oneof_body = Vec::with_capacity(2 + handshake_node.len());
    oneof_body.extend_from_slice(&1_u16.to_be_bytes());
    oneof_body.extend_from_slice(&handshake_node);

    // Root TlvExpressFrame:
    // type: 0x0101 (TlvOneOfNodes), tag: 0xffff, len: oneof_body.len()
    let root_len = u32::try_from(oneof_body.len()).unwrap();
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);
    root_frame
}

pub fn wrap_tlv_tag2_frame(payload: &[u8]) -> Vec<u8> {
    crate::services::file_transfer::protocol::TlvExpressFrame::Bytes(
        crate::services::file_transfer::protocol::TlvBytes {
            version: 1,
            data: payload.to_vec(),
            msg_type: 0,
        },
    )
    .encode()
}

pub fn parse_file_send_request(payload: &[u8]) -> (i32, String) {
    let mut req_id = 1;
    let mut job_id = String::new();
    if let Some(body_start) = payload.windows(3).position(|w| w == &[0x08, 0x01, 0x12]) {
        let rest = &payload[body_start + 3..];
        let mut idx = 0;
        while idx < rest.len() && (rest[idx] & 0x80) != 0 {
            idx += 1;
        }
        idx += 1;
        if idx < rest.len() {
            let body = &rest[idx..];
            if body.starts_with(&[0x08]) && body.len() > 1 {
                req_id = i32::from(body[1]);
            }
            if let Some(pos) = body.windows(2).position(|w| w[0] == 0x1a && (w[1] as usize) <= 64) {
                let uuid_len = body[pos + 1] as usize;
                let uuid_start = pos + 2;
                if uuid_start + uuid_len <= body.len() {
                    job_id = String::from_utf8_lossy(&body[uuid_start..uuid_start + uuid_len]).to_string();
                }
            }
        }
    }
    (req_id, job_id)
}

pub fn build_file_send_response(request_id: i32, task_id: &str) -> Vec<u8> {
    let mut resp_pb = Vec::new();
    resp_pb.push(0x08);
    resp_pb.push(request_id as u8);
    resp_pb.push(0x12);
    resp_pb.push(task_id.len() as u8);
    resp_pb.extend_from_slice(task_id.as_bytes());
    resp_pb.push(0x18);
    resp_pb.push(0x00);

    let mut proto_pb = Vec::new();
    proto_pb.push(0x08);
    proto_pb.push(0x02);
    proto_pb.push(0x12);
    proto_pb.push(resp_pb.len() as u8);
    proto_pb.extend_from_slice(&resp_pb);

    proto_pb
}

pub fn build_file_send_complete_response(request_id: i32, task_id: &str) -> Vec<u8> {
    let mut resp_pb = Vec::new();
    resp_pb.push(0x08);
    resp_pb.push(request_id as u8);
    resp_pb.push(0x12);
    resp_pb.push(task_id.len() as u8);
    resp_pb.extend_from_slice(task_id.as_bytes());

    let mut proto_pb = Vec::new();
    proto_pb.push(0x08);
    proto_pb.push(0x08);
    proto_pb.push(0x12);
    proto_pb.push(resp_pb.len() as u8);
    proto_pb.extend_from_slice(&resp_pb);

    proto_pb
}

pub fn parse_tlv_stream_snd(data: &[u8]) -> (i32, String, String) {
    let mut pos = 18;
    let mut stream_id = 0i32;
    let mut filename = String::new();
    let mut task_id = String::new();
    while pos + 8 <= data.len() {
        let t_sub = match data[pos..pos+2].try_into() {
            Ok(b) => u16::from_be_bytes(b),
            Err(_) => break,
        };
        let tag_sub = match data[pos+2..pos+4].try_into() {
            Ok(b) => u16::from_be_bytes(b),
            Err(_) => break,
        };
        let len_sub = match data[pos+4..pos+8].try_into() {
            Ok(b) => u32::from_be_bytes(b) as usize,
            Err(_) => break,
        };
        pos += 8;
        if pos + len_sub > data.len() {
            break;
        }
        let val = &data[pos..pos+len_sub];
        pos += len_sub;
        if tag_sub == 1 && t_sub == 3 && len_sub == 4 {
            if let Ok(b) = val.try_into() {
                stream_id = i32::from_be_bytes(b);
            }
        } else if tag_sub == 4 && t_sub == 5 {
            filename = String::from_utf8_lossy(val).to_string();
        } else if tag_sub == 5 && t_sub == 5 {
            task_id = String::from_utf8_lossy(val).to_string();
        }
    }
    (stream_id, filename, task_id)
}

pub fn build_stream_rcv_begin(stream_id: i32, mode: i32) -> Vec<u8> {
    let mut subnodes = Vec::with_capacity(48);
    // subnode 0: tag 0, type 3 (INT32), len 4, val = 0 (status = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // subnode 1: tag 1, type 3 (INT32), len 4, val = stream_id
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&stream_id.to_be_bytes());

    // subnode 2: tag 2, type 3 (INT32), len 4, val = mode (3 = file)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&mode.to_be_bytes());
    // Node 4: type 0x0100 (TlvNodes), tag 4
    let node_len = u32::try_from(subnodes.len()).unwrap_or(0);
    let mut node = Vec::with_capacity(8 + subnodes.len());
    node.extend_from_slice(&0x0100_u16.to_be_bytes());
    node.extend_from_slice(&4_u16.to_be_bytes());
    node.extend_from_slice(&node_len.to_be_bytes());
    node.extend_from_slice(&subnodes);

    // Root: type 0x0101 (TlvOneOfNodes), tag 0xffff
    let mut oneof_body = Vec::with_capacity(2 + node.len());
    oneof_body.extend_from_slice(&4_u16.to_be_bytes()); // variant_tag = 4 (STREAM_RCV_BEGIN)
    oneof_body.extend_from_slice(&node);

    let root_len = u32::try_from(oneof_body.len()).unwrap_or(0);
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);

    root_frame
}

pub fn extract_streamlet_chunk(frame: &[u8]) -> Option<(i64, Vec<u8>, bool)> {
    if !frame.starts_with(&[0x01, 0x01, 0xff, 0xff]) || frame.len() < 18 {
        return None;
    }
    let variant_tag = u16::from_be_bytes(frame[8..10].try_into().ok()?);
    if variant_tag != 4 {
        return None;
    }
    let mut pos = 18;
    let mut offset = 0i64;
    let mut chunk = Vec::new();
    let mut is_eof = false;
    while pos + 8 <= frame.len() {
        let t_sub = u16::from_be_bytes(frame[pos..pos+2].try_into().ok()?);
        let tag_sub = u16::from_be_bytes(frame[pos+2..pos+4].try_into().ok()?);
        let len_sub = u32::from_be_bytes(frame[pos+4..pos+8].try_into().ok()?) as usize;
        pos += 8;
        if pos + len_sub > frame.len() {
            break;
        }
        let val = &frame[pos..pos+len_sub];
        pos += len_sub;
        if tag_sub == 1 && t_sub == 4 && len_sub == 8 {
            offset = i64::from_be_bytes(val.try_into().ok()?);
        } else if tag_sub == 2 && t_sub == 3 && len_sub == 4 {
            let size = i32::from_be_bytes(val.try_into().ok()?);
            if size == -1 {
                is_eof = true;
            }
        } else if tag_sub == 3 && t_sub == 5 {
            chunk = val.to_vec();
        }
    }
    Some((offset, chunk, is_eof))
}

pub fn build_stream_rcv_end(stream_id: i32, result_code: i32) -> Vec<u8> {
    let mut subnodes = Vec::with_capacity(48);
    // subnode 0: tag 0, type 3 (INT32), len 4, val = 0 (status = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&0_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&0_i32.to_be_bytes());

    // subnode 1: tag 1, type 3 (INT32), len 4, val = stream_id
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&1_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&stream_id.to_be_bytes());

    // subnode 2: tag 2, type 3 (INT32), len 4, val = result_code (0 = success)
    subnodes.extend_from_slice(&3_u16.to_be_bytes());
    subnodes.extend_from_slice(&2_u16.to_be_bytes());
    subnodes.extend_from_slice(&4_u32.to_be_bytes());
    subnodes.extend_from_slice(&result_code.to_be_bytes());

    // Node 5: type 0x0100 (TlvNodes), tag 5
    let node_len = u32::try_from(subnodes.len()).unwrap_or(0);
    let mut node = Vec::with_capacity(8 + subnodes.len());
    node.extend_from_slice(&0x0100_u16.to_be_bytes());
    node.extend_from_slice(&5_u16.to_be_bytes());
    node.extend_from_slice(&node_len.to_be_bytes());
    node.extend_from_slice(&subnodes);

    // Root: type 0x0101 (TlvOneOfNodes), tag 0xffff
    let mut oneof_body = Vec::with_capacity(2 + node.len());
    oneof_body.extend_from_slice(&5_u16.to_be_bytes()); // variant_tag = 5 (STREAM_RCV_END)
    oneof_body.extend_from_slice(&node);

    let root_len = u32::try_from(oneof_body.len()).unwrap_or(0);
    let mut root_frame = Vec::with_capacity(8 + oneof_body.len());
    root_frame.extend_from_slice(&0x0101_u16.to_be_bytes());
    root_frame.extend_from_slice(&0xffff_u16.to_be_bytes());
    root_frame.extend_from_slice(&root_len.to_be_bytes());
    root_frame.extend_from_slice(&oneof_body);
    root_frame
}

pub fn decrypt_express_data_payload(key: &[u8; 32], payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    if payload.len() < 12 + 16 {
        bail!("ExpressData payload too short for AES-GCM");
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| anyhow::anyhow!("AES-GCM key error: {e}"))?;
    let nonce = Nonce::from_slice(&payload[..12]);
    let tag = &payload[12..28];
    let ciphertext = &payload[28..];

    let mut cipher_and_tag = Vec::with_capacity(ciphertext.len() + 16);
    cipher_and_tag.extend_from_slice(ciphertext);
    cipher_and_tag.extend_from_slice(tag);

    let decrypted = cipher
        .decrypt(nonce, cipher_and_tag.as_slice())
        .map_err(|e| anyhow::anyhow!("AES-GCM decrypt error: {e}"))?;
    Ok(decrypted)
}

