//! PC 互传 WebSocket 动作消息与 RFC 6455 帧编解码，不持有 TCP 连接。

use super::model::PcTask;
use sha1::{Digest, Sha1};

/// WebSocket 控制协议（`D1/f`）：发送端发送 `action:<seq>:<name>?<json>` 文本帧，
/// 接收端回复 `ack:<seq>:<name>?<json>`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsMessage {
    pub ack: bool,
    pub seq: u32,
    pub name: String,
    pub json: Option<serde_json::Value>,
}

/// 服务端使用的动作名称。
pub mod ws_name {
    pub const VERSION_NEGOTIATION: &str = "versionNegotiation";
    pub const SEND_REQUEST: &str = "sendRequest";
    pub const STATUS: &str = "status";
}

/// 客户端 `status.type` 状态值（`D1/l.java` `handleAction`）。
pub mod ws_status_type {
    /// 传输成功完成。
    pub const COMPLETED: i32 = 1;
    /// 传输失败。
    pub const ERROR: i32 = 2;
    /// 传输已取消。
    pub const CANCELED: i32 = 3;
}

/// 构造 `action:<seq>:<name>?<json>`（或 `ack:` 形式）文本帧字节。
pub fn ws_format(ack: bool, seq: u32, name: &str, json: Option<&serde_json::Value>) -> Vec<u8> {
    let mut text = format!("{}:{seq}:{name}", if ack { "ack" } else { "action" });
    if let Some(json) = json {
        text.push('?');
        text.push_str(&json.to_string());
    }
    text.into_bytes()
}

/// 解析 `action:`/`ack:` 帧（`D1/f.f` 模式 `^(\w+):(\d+):(\w+)(\?(.*))?$`）。
pub fn ws_parse(text: &str) -> Option<WsMessage> {
    let (prefix, rest) = text.split_once(':')?;
    let ack = match prefix {
        "action" => false,
        "ack" => true,
        _ => return None,
    };
    let (seq, rest) = rest.split_once(':')?;
    let seq: u32 = seq.parse().ok()?;
    let (name, json) = match rest.split_once('?') {
        Some((name, json)) => (name, Some(json)),
        None => (rest, None),
    };
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let json = match json {
        Some(raw) if !raw.is_empty() => Some(serde_json::from_str(raw).ok()?),
        _ => None,
    };
    Some(WsMessage {
        ack,
        seq,
        name: name.to_owned(),
        json,
    })
}

/// 服务端 `versionNegotiation` 动作（握手完成后立即发送，见 `D1/l.java:1245-1246`、`D1/k.java:25-29`）。
pub fn ws_version_negotiation() -> Vec<u8> {
    ws_format(
        false,
        0,
        ws_name::VERSION_NEGOTIATION,
        Some(&serde_json::json!({ "version": 1, "versions": [1] })),
    )
}

/// 服务端 `sendRequest` 动作，通告待 PC 拉取的任务。
pub fn ws_send_request(task: &PcTask, sender_id: &str, sender_name: &str) -> Vec<u8> {
    let file_urls: Vec<String> = task
        .files
        .iter()
        .map(|file| {
            if file.path.is_empty() {
                format!("content://xiaomi.mishare/{}", file.id)
            } else {
                file.path.clone()
            }
        })
        .collect();
    let mut json = serde_json::json!({
        "taskId": task.task_id,
        "id": task.task_id,
        "senderId": sender_id,
        "senderName": sender_name,
        "fileName": task.files.first().map(|file| file.name.clone()).unwrap_or_default(),
        "mimeType": task.files.first().map(|file| file.mime_type.clone()).unwrap_or_default(),
        "fileCount": task.files.len(),
        "totalSize": task.total_bytes(),
        "fileUrl": file_urls.join("##"),
    });
    if let Some(object) = json.as_object_mut() {
        if !task.thumbnail.is_empty() {
            object.insert(
                "thumbnail".into(),
                serde_json::json!(format!("/thumbnail?taskId={}", task.task_id)),
            );
            object.insert(
                "thumbnail_width".into(),
                serde_json::json!(task.thumbnail_width),
            );
            object.insert(
                "thumbnail_height".into(),
                serde_json::json!(task.thumbnail_height),
            );
        }
    }
    ws_format(false, 1, ws_name::SEND_REQUEST, Some(&json))
}

/// 服务端对客户端动作的 ACK（无载荷，对应 `a(i5, str)`）。
pub fn ws_ack(seq: u32, name: &str) -> Vec<u8> {
    ws_format(true, seq, name, None)
}

/// 编码单个未掩码的服务端文本帧。
pub fn ws_encode_text(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x81); // FIN + 文本帧
    match payload.len() {
        len if len < 126 => frame.push(len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

/// 解码单个客户端帧（已掩码），返回 `(opcode, payload, consumed)`。
pub fn ws_decode_frame(bytes: &[u8]) -> anyhow::Result<Option<(u8, Vec<u8>, usize)>> {
    if bytes.len() < 2 {
        return Ok(None);
    }
    let opcode = bytes[0] & 0x0F;
    let masked = bytes[1] & 0x80 != 0;
    let mut length = (bytes[1] & 0x7F) as usize;
    let mut offset = 2;
    if length == 126 {
        if bytes.len() < 4 {
            return Ok(None);
        }
        length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        offset = 4;
    } else if length == 127 {
        if bytes.len() < 10 {
            return Ok(None);
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&bytes[2..10]);
        length = u64::from_be_bytes(raw) as usize;
        offset = 10;
    }
    let mask: [u8; 4] = if masked {
        if bytes.len() < offset + 4 {
            return Ok(None);
        }
        let mut mask = [0u8; 4];
        mask.copy_from_slice(&bytes[offset..offset + 4]);
        offset += 4;
        mask
    } else {
        [0; 4]
    };
    if bytes.len() < offset + length {
        return Ok(None);
    }
    let mut payload = bytes[offset..offset + length].to_vec();
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some((opcode, payload, offset + length)))
}

/// 计算客户端密钥对应的 `Sec-WebSocket-Accept` 值。
pub fn ws_accept_key(client_key: &str) -> String {
    use base64::Engine;
    let mut hasher = Sha1::new();
    hasher.update(client_key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

/// `/websocket` 升级握手响应。
pub fn ws_handshake_response(client_key: &str) -> String {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept_key(client_key)
    )
}

/// 编码单个带掩码的客户端文本帧（RFC 6455 要求客户端帧必须掩码）。
pub fn ws_encode_client_text(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81);
    match payload.len() {
        len if len < 126 => frame.push(0x80 | len as u8),
        len if len <= u16::MAX as usize => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    let mask: [u8; 4] = rand::random();
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_and_ack_roundtrip() {
        let json = serde_json::json!({"taskId": "example-task", "type": 1});
        let text = ws_format(false, 7, ws_name::STATUS, Some(&json));
        assert_eq!(
            ws_parse(std::str::from_utf8(&text).unwrap()),
            Some(WsMessage {
                ack: false,
                seq: 7,
                name: ws_name::STATUS.to_owned(),
                json: Some(json),
            })
        );
        let ack = ws_ack(7, ws_name::STATUS);
        assert_eq!(
            ws_parse(std::str::from_utf8(&ack).unwrap()),
            Some(WsMessage {
                ack: true,
                seq: 7,
                name: ws_name::STATUS.to_owned(),
                json: None,
            })
        );
    }

    #[test]
    fn text_frame_lengths_and_masks_roundtrip() {
        for length in [0, 125, 126, 65535, 65536] {
            let payload = vec![b'x'; length];
            for masked in [false, true] {
                let frame = if masked {
                    ws_encode_client_text(&payload)
                } else {
                    ws_encode_text(&payload)
                };
                assert_eq!(frame[1] & 0x80 != 0, masked);
                let (opcode, decoded, consumed) = ws_decode_frame(&frame).unwrap().unwrap();
                assert_eq!(opcode, 1);
                assert_eq!(decoded, payload);
                assert_eq!(consumed, frame.len());
                assert!(
                    ws_decode_frame(&frame[..frame.len() - 1])
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn handshake_accept_matches_known_sha1_digest() {
        use base64::Engine;
        let accept = ws_accept_key("example-key");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&accept)
            .unwrap();
        assert_eq!(
            decoded,
            [
                245, 100, 137, 176, 25, 14, 156, 205, 252, 173, 159, 33, 48, 100, 25, 192, 162,
                207, 83, 75
            ]
        );
        assert!(
            ws_handshake_response("example-key")
                .contains(&format!("Sec-WebSocket-Accept: {accept}\r\n"))
        );
    }
}
