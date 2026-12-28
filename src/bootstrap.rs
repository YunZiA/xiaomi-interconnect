//! 进程启动时的依赖装配。只有获取单实例锁的后台守护进程才打开数据库和启动通信服务。

use crate::application_api::{AppClient, ReceivePromptHandler};
use crate::host::notification_preferences::NotificationPreferences;
use crate::runtime::Runtime;
use crate::services::file_transfer::confirmation::SameAccountReceivePolicy;
use std::{path::Path, sync::Arc};

/// 打开并装配底层运行时（含凭据加载、通知策略、互传确认与剪贴板监听）。
pub(crate) fn start_runtime(
    data_dir: &Path,
    prompt: ReceivePromptHandler,
) -> anyhow::Result<Arc<Runtime>> {
    let runtime = Runtime::open(data_dir)?;
    let _ = runtime.load_credential();
    let owner = Arc::downgrade(&runtime);
    crate::host::notify::install_notification_policy(Box::new(move || {
        owner
            .upgrade()
            .map(|rt| rt.notification_preferences())
            .unwrap_or(NotificationPreferences::DISABLED)
    }));
    runtime.file_transfer.install_confirmation_handler(prompt);

    // 同账号免确认只对当前已认证账号授权，退登、换代或关闭业务后拒绝旧连接。
    let owner = Arc::downgrade(&runtime);
    runtime
        .file_transfer
        .install_same_account_receive_policy(Arc::new(move |uid| {
            if owner.upgrade().is_some_and(|rt| {
                rt.cross_device_flow_enabled()
                    && rt.identity_is_ready_for_realtime()
                    && rt
                        .current_credential()
                        .is_some_and(|cred| cred.user_id == uid)
            }) {
                SameAccountReceivePolicy::Accept
            } else {
                SameAccountReceivePolicy::Reject
            }
        }));
    if runtime.cross_device_flow_enabled() {
        if let Err(error) = runtime.start_unified_service() {
            tracing::warn!(%error, "启动互联服务失败");
            runtime.set_last_error(format!("启动互联服务失败：{error}"));
        }
    }
    let _ = runtime.start_clipboard_monitor_worker();
    runtime.start_update_scheduler();
    Ok(runtime)
}

/// 启动进程内运行时并包装为 [`AppClient`]（供单测及进程内模式使用）。
#[allow(dead_code)]
pub(crate) fn start(data_dir: &Path, prompt: ReceivePromptHandler) -> anyhow::Result<AppClient> {
    Ok(AppClient::new(start_runtime(data_dir, prompt)?))
}
