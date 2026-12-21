//! PC 推送接收客户端：WebSocket 会话管理与文件拉取协调。

use super::archive::{extract_stored_zip, extract_ustar_tar, is_ustar_tar, safe_file_name};
use super::http::{find_subslice, percent_encode};
use super::model::PcPulledFile;
use super::websocket::{ws_decode_frame, ws_encode_client_text, ws_name, ws_parse, ws_status_type};
use anyhow::{Context, bail};
use sha2::{Digest, Sha256};
use std::path::Path;

/// 手机端 `sendRequest` 动作通告的单个待接收任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcIncomingTask {
    pub task_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub file_count: usize,
    pub total_size: u64,
    /// 以 `##` 分隔的 `fileUrl` 条目（Android 端为 content URI）。
    pub file_urls: Vec<String>,
    pub sender_id: String,
    pub sender_name: String,
}

impl PcIncomingTask {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let task_id = value.get("taskId")?.as_str()?.to_owned();
        let urls: Vec<String> = value
            .get("fileUrl")
            .and_then(serde_json::Value::as_str)
            .map(|raw| {
                raw.split("##")
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            task_id,
            file_name: value
                .get("fileName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("received_file")
                .to_owned(),
            mime_type: value
                .get("mimeType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned(),
            file_count: value
                .get("fileCount")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(urls.len() as u64) as usize,
            total_size: value
                .get("totalSize")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            file_urls: urls,
            sender_id: value
                .get("senderId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            sender_name: value
                .get("senderName")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

/// 面向手机端 `/websocket` 推送通道的极简 WebSocket 客户端。
pub struct PcPushClient {
    stream: tokio::net::TcpStream,
    pending: Vec<u8>,
    next_action_seq: u32,
}

impl PcPushClient {
    /// 建立连接并完成 RFC 6455 握手。
    pub async fn connect(addr: std::net::SocketAddr) -> anyhow::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .context("PC push connect timeout")?
        .context("PC push connect failed")?;
        let key = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>())
        };
        let request = format!(
            "GET /websocket HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut header = Vec::new();
        let mut buffer = [0u8; 1024];
        while find_subslice(&header, b"\r\n\r\n").is_none() {
            let read =
                tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buffer))
                    .await
                    .context("PC push handshake timeout")??;
            if read == 0 {
                bail!("PC push handshake closed early");
            }
            header.extend_from_slice(&buffer[..read]);
            if header.len() > 16 * 1024 {
                bail!("PC push handshake header too large");
            }
        }
        let split = find_subslice(&header, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&header[..split]);
        if !head.starts_with("HTTP/1.1 101") {
            bail!(
                "PC push handshake rejected: {}",
                head.lines().next().unwrap_or("")
            );
        }
        let pending = header[split + 4..].to_vec();
        Ok(Self {
            stream,
            pending,
            next_action_seq: 1,
        })
    }

    async fn read_frame(&mut self) -> anyhow::Result<Option<(u8, Vec<u8>)>> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some((opcode, payload, consumed)) = ws_decode_frame(&self.pending)? {
                self.pending.drain(..consumed);
                return Ok(Some((opcode, payload)));
            }
            let mut buffer = [0u8; 4096];
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.stream.read(&mut buffer),
            )
            .await
            .context("PC push read timeout")??;
            if read == 0 {
                return Ok(None);
            }
            self.pending.extend_from_slice(&buffer[..read]);
        }
    }

    async fn send_text(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.stream
            .write_all(&ws_encode_client_text(payload))
            .await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// 等待手机端下发 `sendRequest` 动作。
    pub async fn next_send_request(&mut self) -> anyhow::Result<PcIncomingTask> {
        loop {
            let Some((opcode, payload)) = self.read_frame().await? else {
                bail!("PC push channel closed before sendRequest");
            };
            match opcode {
                0x8 => bail!("PC push channel closed"),
                0x9 => {
                    // 原样载荷回复 Pong。
                    use tokio::io::AsyncWriteExt;
                    let mut pong = vec![0x8A, payload.len() as u8];
                    pong.extend_from_slice(&payload);
                    self.stream.write_all(&pong).await?;
                }
                0x1 => {
                    let text = String::from_utf8_lossy(&payload);
                    let Some(message) = ws_parse(&text) else {
                        continue;
                    };
                    if message.ack {
                        continue;
                    }
                    match message.name.as_str() {
                        ws_name::VERSION_NEGOTIATION => {
                            let ack = format!(
                                "ack:{}:{}?{{\"version\":1,\"threadLimit\":5}}",
                                message.seq,
                                ws_name::VERSION_NEGOTIATION
                            );
                            self.send_text(ack.as_bytes()).await?;
                        }
                        ws_name::SEND_REQUEST => {
                            let Some(json) = message.json.as_ref() else {
                                bail!("sendRequest without payload");
                            };
                            let task = PcIncomingTask::from_json(json)
                                .ok_or_else(|| anyhow::anyhow!("sendRequest is missing taskId"))?;
                            // 拉取文件字节前先回复 ACK（`d()`）。
                            let ack = format!("ack:{}:{}", message.seq, ws_name::SEND_REQUEST);
                            self.send_text(ack.as_bytes()).await?;
                            return Ok(task);
                        }
                        ws_name::STATUS => {
                            // 任务建立前的手机端状态通知（错误/取消）。
                            let ack = format!("ack:{}:{}", message.seq, ws_name::STATUS);
                            self.send_text(ack.as_bytes()).await?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// 通过 `GET /download?taskId=…` 拉取通告文件，并发送 `status` 动作上报完成。
    pub async fn download(
        &mut self,
        addr: std::net::SocketAddr,
        task: &PcIncomingTask,
        dest_dir: &Path,
    ) -> anyhow::Result<PcPulledFile> {
        let request = format!(
            "GET /download?taskId={} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-tar\r\nConnection: close\r\n\r\n",
            percent_encode(&task.task_id)
        );
        let bytes = self.simple_exchange(addr, request.as_bytes()).await?;
        std::fs::create_dir_all(dest_dir).ok();
        let fallback_name = safe_file_name(&task.file_name, &task.task_id);
        let pulled = if is_ustar_tar(&bytes) {
            let extracted = extract_ustar_tar(&bytes, dest_dir, &fallback_name)?;
            extracted
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("TAR stream contained no files"))?
        } else if bytes.starts_with(b"PK\x03\x04") {
            let extracted = extract_stored_zip(&bytes, dest_dir, &fallback_name)?;
            extracted
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("ZIP stream contained no files"))?
        } else {
            let path = dest_dir.join(&fallback_name);
            std::fs::write(&path, &bytes)?;
            let sha256 = hex::encode(Sha256::digest(&bytes));
            PcPulledFile {
                file_name: fallback_name,
                path,
                size: bytes.len() as u64,
                sha256,
            }
        };
        // 上报成功（`status.type = 1`）。
        let seq = self.next_action_seq;
        self.next_action_seq += 1;
        let action = serde_json::json!({
            "taskId": task.task_id,
            "type": ws_status_type::COMPLETED,
        });
        let text = format!("action:{seq}:{}?{action}", ws_name::STATUS);
        self.send_text(text.as_bytes()).await?;
        Ok(pulled)
    }

    async fn simple_exchange(
        &self,
        addr: std::net::SocketAddr,
        request: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(request).await?;
        stream.flush().await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        let header_end = find_subslice(&response, b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("truncated PC push download response"))?;
        let head = String::from_utf8_lossy(&response[..header_end]).to_ascii_lowercase();
        if !head.starts_with("http/1.1 200") {
            bail!(
                "PC push download failed: {}",
                head.lines().next().unwrap_or("")
            );
        }
        Ok(response[header_end + 4..].to_vec())
    }
}

impl PcPushClient {
    /// 便捷入口：等待单个任务并拉取其文件。
    pub async fn receive_one(
        addr: std::net::SocketAddr,
        dest_dir: &Path,
    ) -> anyhow::Result<PcPulledFile> {
        let mut client = Self::connect(addr).await?;
        let task = client.next_send_request().await?;
        client.download(addr, &task, dest_dir).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_announcement_reads_urls_and_supplies_defaults() {
        let task = PcIncomingTask::from_json(&serde_json::json!({
            "taskId": "example-task",
            "fileUrl": "content://example/file-a##content://example/file-b",
        }))
        .unwrap();
        assert_eq!(task.task_id, "example-task");
        assert_eq!(task.file_name, "received_file");
        assert_eq!(task.mime_type, "application/octet-stream");
        assert_eq!(task.file_count, 2);
        assert_eq!(task.total_size, 0);
        assert_eq!(
            task.file_urls,
            ["content://example/file-a", "content://example/file-b"]
        );
    }
}
