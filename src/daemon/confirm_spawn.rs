//! 入站小米互传接收确认弹窗（`--mishare-confirm`）子进程拉起与 fail-closed 生命周期管理。
//!
//! 守护进程本身零 GPUI / 零 GPU 依赖：收到入站互传确认请求后，登记一次性确认令牌并拉起独立弹窗子进程；
//! 若拉起失败或子进程未作决策即退出，立即撤销令牌（fail-closed），避免发送端空等超时。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock, Weak};

use crate::application_api::{ReceivePrompt, ReceivePromptHandler};
use crate::daemon::supervisor::ChildSupervisor;
use crate::ipc::IpcServer;

struct PromptSpawnTarget {
    ipc_server: Weak<IpcServer>,
    supervisor: Weak<ChildSupervisor>,
    custom_data_dir: Option<PathBuf>,
}

/// 延迟绑定槽位：启动 `Runtime` 时先注入处理器，待 `IpcServer` 与 `ChildSupervisor` 就绪后绑定真实拉起目标。
pub(crate) struct PromptSpawnSlot {
    target: OnceLock<PromptSpawnTarget>,
}

impl PromptSpawnSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            target: OnceLock::new(),
        })
    }

    /// 绑定已就绪的本地 IPC 服务、子进程监管器与可选自定义数据目录。
    pub(crate) fn bind(
        &self,
        ipc_server: &Arc<IpcServer>,
        supervisor: &Arc<ChildSupervisor>,
        custom_data_dir: Option<PathBuf>,
    ) {
        let _ = self.target.set(PromptSpawnTarget {
            ipc_server: Arc::downgrade(ipc_server),
            supervisor: Arc::downgrade(supervisor),
            custom_data_dir,
        });
    }

    /// 构造注入 `bootstrap::start_runtime` 的互传确认回调。
    pub(crate) fn into_handler(self: &Arc<Self>) -> ReceivePromptHandler {
        let slot = Arc::clone(self);
        Arc::new(move |prompt: ReceivePrompt| {
            let Some(target) = slot.target.get() else {
                if let Some(reply) = prompt.reply {
                    let _ = reply.decide(false);
                }
                return;
            };
            let (Some(ipc_server), Some(supervisor)) =
                (target.ipc_server.upgrade(), target.supervisor.upgrade())
            else {
                if let Some(reply) = prompt.reply {
                    let _ = reply.decide(false);
                }
                return;
            };
            spawn_confirm_window(
                &ipc_server,
                &supervisor,
                target.custom_data_dir.as_deref(),
                prompt,
            );
        })
    }
}

fn spawn_confirm_window(
    ipc_server: &Arc<IpcServer>,
    supervisor: &Arc<ChildSupervisor>,
    custom_data_dir: Option<&Path>,
    prompt: ReceivePrompt,
) {
    let prompt_id = uuid::Uuid::new_v4().to_string();
    let auto_accept = prompt.reply.is_none();
    if let Some(reply) = prompt.reply {
        ipc_server.register_prompt(prompt_id.clone(), reply);
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            tracing::warn!(%err, "无法解析当前可执行文件路径，拒绝入站互传确认请求");
            ipc_server.cancel_prompt(&prompt_id);
            return;
        }
    };

    let mut cmd = Command::new(exe);
    let trace = crate::host::logging::Trace::background(crate::host::logging::Operation::Confirm);
    trace.pass_to(&mut cmd);
    trace.run(|| tracing::info!("准备互传确认窗口"));
    cmd.arg("--mishare-confirm")
        .arg("--prompt-id")
        .arg(&prompt_id)
        .arg("--file-name")
        .arg(&prompt.file_name)
        .arg("--file-size")
        .arg(prompt.file_size.to_string())
        .arg("--sender")
        .arg(&prompt.sender_name);
    if prompt.network_switch {
        cmd.arg("--network-switch");
    } else if auto_accept {
        cmd.arg("--auto-accept");
    }
    if let Some(dir) = custom_data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    match cmd.spawn() {
        Ok(child) => {
            tracing::info!(
                pid = child.id(),
                prompt_id = %prompt_id,
                auto_accept,
                "已拉起独立 --mishare-confirm 确认弹窗子进程"
            );
            let server_for_wait = Arc::clone(ipc_server);
            let id_for_wait = prompt_id.clone();
            // 交由 `ChildSupervisor` 单一所有权监管：子进程退出或后台退出时立即 fail-closed 撤销令牌。
            supervisor.track_child_with_cleanup(
                child,
                Box::new(move || {
                    server_for_wait.cancel_prompt(&id_for_wait);
                }),
            );
        }
        Err(err) => {
            tracing::warn!(%err, prompt_id = %prompt_id, "拉起 --mishare-confirm 子进程失败");
            ipc_server.cancel_prompt(&prompt_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::application_api::AppClient;
    use crate::ipc::client::IpcClient;
    use crate::ipc::protocol::ClientRole;
    use crate::ipc::server::IpcServer;
    use crate::runtime::Runtime;

    struct ConfirmTestHarness {
        dir: PathBuf,
        runtime: Arc<Runtime>,
        server: Arc<IpcServer>,
        client: AppClient,
    }

    impl ConfirmTestHarness {
        async fn start() -> Self {
            let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let dir = PathBuf::from(format!("/tmp/xi-confirm-{hex}"));
            std::fs::create_dir_all(&dir).expect("创建确认测试临时目录");
            let runtime = Runtime::open(&dir).expect("打开测试运行时");
            let server = IpcServer::start(
                Arc::clone(&runtime),
                Arc::new(|| {}),
                Arc::new(|| {}),
            )
            .expect("启动 IpcServer");
            let ipc = IpcClient::connect(&dir, ClientRole::ConfirmWindow)
                .await
                .expect("连接 IpcServer");
            let client = AppClient::from_ipc(ipc);
            Self {
                dir,
                runtime,
                server,
                client,
            }
        }
    }

    impl Drop for ConfirmTestHarness {
        fn drop(&mut self) {
            self.server.stop();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn ipc_reply_receive_prompt_accepts_and_rejects_registered_prompt() {
        let harness = ConfirmTestHarness::start().await;

        // 1. 同意路径：登记令牌后经 IPC 回传 true，确认端口立即放行，且二次回传返回 false。
        let server_accept = Arc::clone(&harness.server);
        let ready_accept = Arc::new(tokio::sync::Notify::new());
        let ready_accept_tx = Arc::clone(&ready_accept);
        harness
            .runtime
            .file_transfer
            .install_confirmation_handler(Arc::new(move |prompt| {
                if let Some(reply) = prompt.reply {
                    server_accept.register_prompt("prompt-accept".into(), reply);
                    ready_accept_tx.notify_one();
                }
            }));
        let rt_accept = Arc::clone(&harness.runtime);
        let wait_accept = tokio::task::spawn_blocking(move || {
            rt_accept
                .file_transfer
                .prompt_mishare_inbound_confirmation("photo.jpg", 2048, "示例手机")
        });
        tokio::time::timeout(Duration::from_secs(3), ready_accept.notified())
            .await
            .expect("应及时登记确认令牌");
        assert!(harness
            .client
            .transfer()
            .reply_receive_prompt("prompt-accept".into(), true)
            .await
            .unwrap());
        assert!(wait_accept.await.unwrap());
        assert!(!harness
            .client
            .transfer()
            .reply_receive_prompt("prompt-accept".into(), true)
            .await
            .unwrap());

        // 2. 拒绝路径：经 IPC 回传 false，确认端口立即拒绝。
        let server_reject = Arc::clone(&harness.server);
        let ready_reject = Arc::new(tokio::sync::Notify::new());
        let ready_reject_tx = Arc::clone(&ready_reject);
        harness
            .runtime
            .file_transfer
            .install_confirmation_handler(Arc::new(move |prompt| {
                if let Some(reply) = prompt.reply {
                    server_reject.register_prompt("prompt-reject".into(), reply);
                    ready_reject_tx.notify_one();
                }
            }));
        let rt_reject = Arc::clone(&harness.runtime);
        let wait_reject = tokio::task::spawn_blocking(move || {
            rt_reject
                .file_transfer
                .prompt_mishare_inbound_confirmation("doc.pdf", 4096, "示例手机")
        });
        tokio::time::timeout(Duration::from_secs(3), ready_reject.notified())
            .await
            .expect("应及时登记拒绝测试令牌");
        assert!(harness
            .client
            .transfer()
            .reply_receive_prompt("prompt-reject".into(), false)
            .await
            .unwrap());
        assert!(!wait_reject.await.unwrap());
    }

    #[tokio::test]
    async fn cancel_prompt_fails_closed_immediately_without_waiting_timeout() {
        let harness = ConfirmTestHarness::start().await;
        let server_cancel = Arc::clone(&harness.server);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        harness
            .runtime
            .file_transfer
            .install_confirmation_handler(Arc::new(move |prompt| {
                if let Some(reply) = prompt.reply {
                    server_cancel.register_prompt("prompt-crash".into(), reply);
                    ready_tx.notify_one();
                }
            }));

        let started = Instant::now();
        let rt = Arc::clone(&harness.runtime);
        let wait_confirm = tokio::task::spawn_blocking(move || {
            rt.file_transfer
                .prompt_mishare_inbound_confirmation("video.mp4", 8192, "示例手机")
        });
        tokio::time::timeout(Duration::from_secs(3), ready.notified())
            .await
            .expect("应及时登记异常退出测试令牌");

        // 模拟确认弹窗子进程未作决策即异常退出，监控线程调用 cancel_prompt 应立即 fail-closed。
        harness.server.cancel_prompt("prompt-crash");
        let accepted = tokio::time::timeout(Duration::from_secs(2), wait_confirm)
            .await
            .expect("cancel_prompt 后不应阻塞至 28s 超时")
            .unwrap();
        assert!(!accepted);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!harness
            .client
            .transfer()
            .reply_receive_prompt("prompt-crash".into(), true)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn server_stop_fails_closed_pending_and_late_registered_prompts() {
        let harness = ConfirmTestHarness::start().await;
        let server_pending = Arc::clone(&harness.server);
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_tx = Arc::clone(&ready);
        harness
            .runtime
            .file_transfer
            .install_confirmation_handler(Arc::new(move |prompt| {
                if let Some(reply) = prompt.reply {
                    server_pending.register_prompt("prompt-before-stop".into(), reply);
                    ready_tx.notify_one();
                }
            }));

        let started = Instant::now();
        let rt = Arc::clone(&harness.runtime);
        let wait_before_stop = tokio::task::spawn_blocking(move || {
            rt.file_transfer
                .prompt_mishare_inbound_confirmation("before-stop.bin", 1024, "示例手机")
        });
        tokio::time::timeout(Duration::from_secs(3), ready.notified())
            .await
            .expect("应及时登记 stop 前的待决令牌");

        // 调用 IpcServer::stop() 必须立即 fail-close 待决令牌，不干等 28s。
        harness.server.stop();
        let accepted = tokio::time::timeout(Duration::from_secs(2), wait_before_stop)
            .await
            .expect("IpcServer::stop() 后不应阻塞至 28s 超时")
            .unwrap();
        assert!(!accepted);
        assert!(started.elapsed() < Duration::from_secs(2));

        // stop() 之后迟到登记的令牌也必须立即拒绝，不得挂起等待超时。
        let server_late = Arc::clone(&harness.server);
        harness
            .runtime
            .file_transfer
            .install_confirmation_handler(Arc::new(move |prompt| {
                if let Some(reply) = prompt.reply {
                    server_late.register_prompt("prompt-after-stop".into(), reply);
                }
            }));
        let late_started = Instant::now();
        let rt_late = Arc::clone(&harness.runtime);
        let late_accepted = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                rt_late
                    .file_transfer
                    .prompt_mishare_inbound_confirmation("after-stop.bin", 1024, "示例手机")
            }),
        )
        .await
        .expect("stop() 后迟到登记的令牌不应阻塞超时")
        .unwrap();
        assert!(!late_accepted);
        assert!(late_started.elapsed() < Duration::from_secs(2));
    }
}
