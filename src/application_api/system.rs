use super::{client::SystemApi, AppResult};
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
