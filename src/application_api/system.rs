use super::{client::SystemApi, AppError, AppResult, FirewallView};
use std::path::Path;

impl SystemApi<'_> {
    pub(crate) fn shutdown(&self) {
        if let Some(ipc) = self.0.ipc_client() {
            // 服务端可能在处理退出命令时立即断开连接，忽略断连错误即可。
            let _ = ipc.request_blocking(crate::ipc::protocol::RpcRequest::SystemShutdown);
            return;
        }
        if let Some(rt) = self.0.runtime() {
            rt.shutdown_daemon_runtime();
        }
    }

    /// 等待提示或设置变化。禁用时返回 None 并丢弃未消费的提示。
    pub(crate) async fn next_tray_flash(&self) -> Option<bool> {
        let Some(rt) = self.0.runtime() else {
            return std::future::pending().await;
        };
        rt.wait_for_tray_flash_change().await;
        rt.tray_flash_enabled()
            .then_some(rt.take_tray_flash_requested())
    }

    /// 从交互式桌面会话发起 UAC 提权以放行本程序 Windows 防火墙入站规则；
    /// 执行完成后同步失效守护进程探测缓存并通知设备/诊断域刷新。
    pub(crate) async fn configure_firewall(&self) -> AppResult<FirewallView> {
        let snapshot = crate::host::async_rt::shared_runtime()
            .spawn_blocking(crate::platform::firewall::elevate_and_configure_current_exe_firewall)
            .await
            .map_err(|err| {
                if err.is_cancelled() {
                    AppError::Cancelled
                } else {
                    AppError::Internal("firewall_worker".into())
                }
            })?
            .map_err(|err| {
                let message = err.to_string();
                if message.contains("已取消管理员授权") {
                    AppError::Cancelled
                } else {
                    tracing::warn!(error = %err, "配置 Windows 防火墙失败");
                    AppError::Internal("firewall_configure_failed".into())
                }
            })?;

        if let Some(ipc) = self.0.ipc_client() {
            let _ = ipc
                .request_async(crate::ipc::protocol::RpcRequest::SystemRefreshFirewallCache)
                .await;
        } else if let Some(rt) = self.0.runtime() {
            crate::platform::firewall::invalidate_firewall_cache();
            rt.changes.notify(crate::application_events::Domain::Device);
        }

        Ok(FirewallView::from_profile(snapshot))
    }

    pub(crate) fn open_local_path(path: &Path) -> AppResult<()> {
        crate::host::file_manager::open_path(path).map_err(anyhow::Error::from)?;
        Ok(())
    }

    pub(crate) fn open_external_url(url: &str) {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return;
        }
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("open").arg(url).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        #[cfg(windows)]
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use crate::application_api::test_support::TestBackend;
    use std::time::Duration;

    #[tokio::test]
    async fn tray_flash_coalesces_requests_and_wakes_on_disable() {
        let backend = TestBackend::new();
        let rt = backend.client.test_runtime();
        let system = backend.client.system();
        let next = || tokio::time::timeout(Duration::from_secs(1), system.next_tray_flash());
        rt.set_tray_flash_enabled(true).unwrap();
        rt.trigger_tray_flash();
        rt.trigger_tray_flash();
        assert_eq!(next().await.unwrap(), Some(true));
        tokio::select! {
            biased;
            _ = system.next_tray_flash() => panic!("重复提示未合并"),
            _ = std::future::ready(()) => {}
        }
        rt.set_tray_flash_enabled(false).unwrap();
        assert_eq!(next().await.unwrap(), None);
        rt.trigger_tray_flash();
        assert_eq!(next().await.unwrap(), None);
        rt.set_tray_flash_enabled(true).unwrap();
        assert_eq!(next().await.unwrap(), Some(false));
    }
}
