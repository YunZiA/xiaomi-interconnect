//! Unix 单实例唤醒及兼容控制请求：网络读写和同步后端命令不占用 GPUI 前台线程。

use crate::runtime::Runtime;
use std::{io, os::unix::net::UnixListener, sync::{Arc, Weak, atomic::{AtomicBool, Ordering}}, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const MAX_CONNECTIONS: usize = 16;
const MAX_COMMAND_BYTES: usize = 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct UiSocketWorker {
    activated: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl UiSocketWorker {
    pub(super) fn start(listener: UnixListener, runtime: &Arc<Runtime>) -> Self {
        let activated = Arc::new(AtomicBool::new(false));
        let signal = activated.clone();
        let owner = Arc::downgrade(runtime);
        let task = crate::host::async_rt::spawn(async move {
            let listener = match tokio::net::UnixListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => { tracing::warn!(%error, "无法启动单实例控制监听"); return; }
            };
            serve_listener(listener, owner, signal).await;
        });
        Self { activated, task }
    }

    pub(super) fn take_activation(&self) -> bool {
        self.activated.swap(false, Ordering::AcqRel)
    }
}

impl Drop for UiSocketWorker {
    fn drop(&mut self) { self.task.abort(); }
}

async fn serve_listener(listener: tokio::net::UnixListener, owner: Weak<Runtime>, signal: Arc<AtomicBool>) {
    // 慢连接不得阻塞后续唤醒请求；JoinSet 限制在途连接数，监听器退出时会取消子任务。
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    if connections.len() < MAX_CONNECTIONS {
                        connections.spawn(serve_connection(stream, owner.clone(), signal.clone()));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
                Err(error) => {
                    tracing::warn!(%error, "单实例控制监听暂时失败，稍后重试");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = connections.join_next(), if !connections.is_empty() => {},
        }
    }
}

async fn serve_connection(mut stream: tokio::net::UnixStream, owner: Weak<Runtime>, signal: Arc<AtomicBool>) {
    let Ok(Ok(Some(line))) = tokio::time::timeout(COMMAND_TIMEOUT, read_command(&mut stream)).await else {
        return;
    };
    let line = line.trim();
    if line == "activate" {
        signal.store(true, Ordering::Release);
    } else if line.starts_with('{') {
        let Some(runtime) = owner.upgrade() else { return; };
        let request = line.to_string();
        let response = tokio::task::spawn_blocking(move || runtime.dispatch_daemon_request(&request)).await;
        if let Ok(response) = response {
            if let Ok(mut out) = serde_json::to_vec(&response) {
                out.push(b'\n');
                let _ = tokio::time::timeout(COMMAND_TIMEOUT, stream.write_all(&out)).await;
            }
        }
    }
}

/// 单连接只处理一条命令，优先支持换行/EOF 分隔；兼容旧客户端直接发送完整 JSON 后等待应答。
async fn read_command(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = reader.read(&mut chunk).await?;
        let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
        let part = &chunk[..newline.unwrap_or(count)];
        if bytes.len().saturating_add(part.len()) > MAX_COMMAND_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "单实例控制命令超过长度上限"));
        }
        bytes.extend_from_slice(part);
        if count == 0 || newline.is_some() {
            break;
        }
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let text = text.trim();
            if text == "activate"
                || (text.starts_with('{') && text.ends_with('}') &&
                    serde_json::from_str::<serde_json::Value>(text).is_ok())
            {
                break;
            }
        }
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    String::from_utf8(bytes).map(Some).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_read_waits_for_complete_fragmented_json() {
        let (mut reader, mut writer) = tokio::io::duplex(32);
        let expected = r#"{"version":1,"method":"service.snapshot","params":{}}"#;
        let reading = tokio::spawn(async move { read_command(&mut reader).await.unwrap().unwrap() });
        writer.write_all(&expected.as_bytes()[..20]).await.unwrap();
        tokio::task::yield_now().await;
        assert!(!reading.is_finished());
        writer.write_all(&expected.as_bytes()[20..]).await.unwrap();
        assert_eq!(reading.await.unwrap(), expected);
    }

    #[tokio::test]
    async fn command_read_rejects_oversized_or_invalid_utf8() {
        let oversized = vec![b'x'; MAX_COMMAND_BYTES + 1];
        assert_eq!(read_command(&mut oversized.as_slice()).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_command(&mut &[0xff, b'\n'][..]).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn idle_connection_does_not_block_following_activation() {
        let path = std::env::temp_dir().join(format!("ui-socket-fixture-{}", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let signal = Arc::new(AtomicBool::new(false));
        let server = tokio::spawn(serve_listener(listener, Weak::new(), signal.clone()));
        let idle = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut activating = tokio::net::UnixStream::connect(&path).await.unwrap();
        activating.write_all(b"activate\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !signal.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        drop(idle);
        server.abort();
        let _ = server.await;
        std::fs::remove_file(path).unwrap();
    }
}
