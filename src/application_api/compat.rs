//! Unix 单实例唤醒及 v1 兼容入口。只接受当前用户的本地连接，读写与命令不占用界面线程。

use crate::runtime::Runtime;
use std::{
    io,
    os::unix::net::UnixListener,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

const MAX_CONNECTIONS: usize = 16;
const MAX_COMMAND_BYTES: usize = 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct UiSocketWorker {
    activated: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl UiSocketWorker {
    #[allow(dead_code)]
    pub(crate) fn start(listener: UnixListener, client: &super::AppClient) -> Self {
        let activated = Arc::new(Notify::new());
        let signal = activated.clone();
        let owner = client.runtime().map(Arc::downgrade).unwrap_or_default();
        let on_activate: Arc<dyn Fn() + Send + Sync> = Arc::new(move || signal.notify_one());
        let task = spawn_socket_worker(listener, owner, on_activate);
        Self { activated, task }
    }

    /// 供后台守护进程挂载 Unix v1 兼容套接字；收到 `"activate"` 时直接触发宿主激活回调。
    pub(crate) fn start_for_daemon(
        listener: UnixListener,
        runtime: Arc<Runtime>,
        on_activate: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let activated = Arc::new(Notify::new());
        let signal = activated.clone();
        let owner = Arc::downgrade(&runtime);
        let combined: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            signal.notify_one();
            on_activate();
        });
        let task = spawn_socket_worker(listener, owner, combined);
        Self { activated, task }
    }

    /// 连续启动只需抬窗一次，窗口准备好之前收到的激活请求也会保留。
    #[allow(dead_code)]
    pub(crate) async fn activation(&self) {
        self.activated.notified().await;
    }
}

fn spawn_socket_worker(
    listener: UnixListener,
    owner: Weak<Runtime>,
    on_activate: Arc<dyn Fn() + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    crate::host::async_rt::spawn(async move {
        let listener = match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "无法启动单实例控制监听");
                return;
            }
        };
        serve_listener(listener, owner, on_activate).await;
    })
}

impl Drop for UiSocketWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_listener(
    listener: tokio::net::UnixListener,
    owner: Weak<Runtime>,
    on_activate: Arc<dyn Fn() + Send + Sync>,
) {
    // 慢连接不得阻塞后续唤醒请求；JoinSet 限制在途连接数，监听器退出时会取消子任务。
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    if connections.len() < MAX_CONNECTIONS {
                        connections.spawn(serve_connection(stream, owner.clone(), on_activate.clone()));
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

async fn serve_connection(
    mut stream: tokio::net::UnixStream,
    owner: Weak<Runtime>,
    on_activate: Arc<dyn Fn() + Send + Sync>,
) {
    // 文件权限可能被外部修改，读取请求前还要验证内核报告的对端身份。
    let Ok(peer) = stream.peer_cred() else {
        return;
    };
    // SAFETY: `libc::geteuid()` 为 POSIX 无参只读系统调用，无指针解引用、无数据竞争且永不失败。
    if peer.uid() != unsafe { libc::geteuid() } {
        return;
    }
    let Ok(Ok(Some(line))) = tokio::time::timeout(COMMAND_TIMEOUT, read_command(&mut stream)).await
    else {
        return;
    };
    let line = line.trim();
    if line == "activate" {
        on_activate();
    } else if line.starts_with('{') {
        let Some(runtime) = owner.upgrade() else {
            return;
        };
        let request = line.to_string();
        let response = tokio::task::spawn_blocking(move || {
            use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
            Trace::background(Operation::System).run(|| {
                let timer = Timer::start(Stage::Server);
                let response = runtime.dispatch_daemon_request(&request);
                timer.finish(response.error.as_ref().map(|e| Reason::from_code(e.code).unwrap_or(Reason::Internal)));
                response
            })
        }).await;
        if let Ok(mut response) = response {
            if let Some(result) = &mut response.result {
                redact_credentials(result);
            }
            if let Ok(mut out) = serde_json::to_vec(&response) {
                out.push(b'\n');
                let _ = tokio::time::timeout(COMMAND_TIMEOUT, stream.write_all(&out)).await;
            }
        }
    }
}

/// v1 保留热点和挂载状态的字段形状，不对本地调试连接导出可重复使用的口令。
fn redact_credentials(result: &mut serde_json::Value) {
    for field in ["devices", "hotspot_devices"] {
        let Some(devices) = result
            .get_mut(field)
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for device in devices {
            if let Some(secret) = device.get_mut("password") {
                *secret = "".into();
            }
            if let Some(info) = device.get_mut("samba_info") {
                for key in ["mPassword", "password"] {
                    if let Some(secret) = info.get_mut(key) {
                        *secret = "".into();
                    }
                }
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "单实例控制命令超过长度上限",
            ));
        }
        bytes.extend_from_slice(part);
        if count == 0 || newline.is_some() {
            break;
        }
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let text = text.trim();
            if text == "activate"
                || (text.starts_with('{')
                    && text.ends_with('}')
                    && serde_json::from_str::<serde_json::Value>(text).is_ok())
            {
                break;
            }
        }
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 仅在主动执行时查询已启动的桌面实例，输出统计值，不读取剪贴板、通知和账号凭据。
    #[test]
    #[ignore = "需要本机已启动的桌面实例"]
    fn live_desktop_device_snapshot() {
        use std::io::{BufRead, BufReader, Write};
        let path =
            std::env::var_os("INTERCONNECT_TEST_UI_SOCKET").expect("请指定待测实例的 ui.sock 路径");
        let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(
            socket,
            "{}",
            serde_json::json!({"version":1,"method":"service.snapshot","params":{}})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).unwrap();
        let response: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["version"], 1);
        assert_eq!(response["ok"], true);
        let result = &response["result"];
        let devices = result["devices"].as_array().unwrap();
        let projected: Vec<_> = devices
            .iter()
            .map(crate::application_api::DeviceInfo::from_json)
            .collect();
        assert!(projected.iter().all(|device| !device.id.is_empty()));
        println!(
            "服务运行中 {}，可见设备数 {}，已连接数 {}",
            result["service_running"].as_bool().unwrap(),
            projected.len(),
            projected.iter().filter(|device| device.connected()).count()
        );
    }

    #[tokio::test]
    async fn same_user_socket_rejects_write_commands_and_allows_readonly_diagnostics_and_activate()
    {
        use super::super::{events::Domain, test_support::TestBackend};
        use std::sync::atomic::{AtomicBool, Ordering};

        let backend = TestBackend::new();
        let settings = backend.client.subscribe(Domain::Settings);
        let history = backend.client.subscribe(Domain::Clipboard);
        let runtime = backend.client.test_runtime();
        let initial_notifications = backend.client.settings().snapshot().notifications_enabled;

        let send_json = |payload: &'static [u8]| {
            let owner = Arc::downgrade(runtime);
            async move {
                let (server, mut peer) = tokio::net::UnixStream::pair().unwrap();
                let task = tokio::spawn(serve_connection(server, owner, Arc::new(|| {})));
                peer.write_all(payload).await.unwrap();
                let mut reply = Vec::new();
                peer.read_to_end(&mut reply).await.unwrap();
                task.await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&reply).unwrap()
            }
        };

        // 写命令必须统一返回 unsupported_method 且不改变运行态。
        for payload in [
            br#"{"version":1,"method":"config.notifications.set","params":{"enabled":false}}"#
                .as_slice(),
            br#"{"version":1,"method":"service.start","params":{}}"#.as_slice(),
            br#"{"version":1,"method":"mishare.send","params":{"path":"/tmp/fixture.txt"}}"#
                .as_slice(),
        ] {
            let response = send_json(payload).await;
            assert_eq!(response["ok"], false, "{response}");
            assert_eq!(
                response["error"]["code"], "unsupported_method",
                "{response}"
            );
        }
        assert_eq!(
            backend.client.settings().snapshot().notifications_enabled,
            initial_notifications
        );
        assert!(!settings.pending());
        assert!(!history.pending());

        // 四个只读诊断方法保持放行。
        for payload in [
            br#"{"version":1,"method":"service.snapshot","params":{}}"#.as_slice(),
            br#"{"version":1,"method":"service.capabilities","params":{}}"#.as_slice(),
            br#"{"version":1,"method":"plugin.capabilities","params":{}}"#.as_slice(),
            br#"{"version":1,"method":"ui.full_snapshot","params":{}}"#.as_slice(),
        ] {
            let response = send_json(payload).await;
            assert_eq!(response["version"], 1, "{response}");
            assert_eq!(response["ok"], true, "{response}");
        }

        // 单实例唤醒 "activate" 保持放行。
        let activated = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&activated);
        let (server, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let task = tokio::spawn(serve_connection(
            server,
            Arc::downgrade(runtime),
            Arc::new(move || flag.store(true, Ordering::SeqCst)),
        ));
        peer.write_all(b"activate\n").await.unwrap();
        task.await.unwrap();
        assert!(activated.load(Ordering::SeqCst));
    }

    #[test]
    fn socket_redacts_hotspot_and_mount_secrets_but_preserves_v1_shapes() {
        let mut result = serde_json::json!({
            "devices": [{"samba_info": {"mPassword": "fixture-secret", "mPort": 1}}, {"password":"fixture-secret"}],
            "hotspot_devices": [{"ssid": "fixture-wifi", "password":"fixture-secret"}],
        });
        redact_credentials(&mut result);
        assert!(!result.to_string().contains("fixture-secret"));
        assert_eq!(result["devices"][0]["samba_info"]["mPort"], 1);
        assert_eq!(result["hotspot_devices"][0]["ssid"], "fixture-wifi");
        assert_eq!(result["hotspot_devices"][0]["password"], "");
    }

    #[tokio::test]
    async fn command_read_waits_for_complete_fragmented_json() {
        let (mut reader, mut writer) = tokio::io::duplex(32);
        let expected = r#"{"version":1,"method":"service.snapshot","params":{}}"#;
        let reading =
            tokio::spawn(async move { read_command(&mut reader).await.unwrap().unwrap() });
        writer.write_all(&expected.as_bytes()[..20]).await.unwrap();
        tokio::task::yield_now().await;
        assert!(!reading.is_finished());
        writer.write_all(&expected.as_bytes()[20..]).await.unwrap();
        assert_eq!(reading.await.unwrap(), expected);
    }

    #[tokio::test]
    async fn command_read_rejects_oversized_or_invalid_utf8() {
        let oversized = vec![b'x'; MAX_COMMAND_BYTES + 1];
        assert_eq!(
            read_command(&mut oversized.as_slice())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_command(&mut &[0xff, b'\n'][..])
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn idle_connection_does_not_block_following_activation() {
        let path = std::env::temp_dir().join(format!("ui-socket-fixture-{}", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let signal = Arc::new(Notify::new());
        let trigger = signal.clone();
        let server = tokio::spawn(serve_listener(
            listener,
            Weak::new(),
            Arc::new(move || trigger.notify_one()),
        ));
        let idle = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut activating = tokio::net::UnixStream::connect(&path).await.unwrap();
        activating.write_all(b"activate\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), signal.notified())
            .await
            .unwrap();
        drop(idle);
        server.abort();
        let _ = server.await;
        std::fs::remove_file(path).unwrap();
    }
}
