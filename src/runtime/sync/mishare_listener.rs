//! 单个 Runtime 的 MiShare TCP 监听生命周期；成功绑定后才持有任务，失败可重新启动。

use crate::services::file_transfer::FileTransferEngine;
use interconnect_core::driver_api::StopToken;
use std::{net::SocketAddr, sync::Arc};
use tokio::task::JoinHandle;

#[derive(Default)]
pub(in crate::runtime) struct MiShareListener(Option<ListenerTask>);

struct ListenerTask {
    stop: StopToken,
    handle: JoinHandle<()>,
}

impl MiShareListener {
    pub(super) fn start(&mut self, engine: Arc<FileTransferEngine>, addr: SocketAddr, stop: StopToken) -> anyhow::Result<()> {
        if self.0.as_ref().is_some_and(|task| !task.stop.is_stopped() && !task.handle.is_finished()) {
            return Ok(());
        }
        self.stop();
        stop.check()?;
        let stop = stop.child();
        let handle = crate::host::async_rt::block_on(engine.start_tcp_listener(addr, stop.clone()))?;
        self.0 = Some(ListenerTask { stop, handle });
        Ok(())
    }

    pub(in crate::runtime) fn stop(&mut self) {
        if let Some(task) = self.0.take() {
            task.stop.request_stop();
            // 确保返回时监听 Socket 已释放，后续服务代次可立即重新绑定。
            let _ = crate::host::async_rt::block_on(task.handle);
        }
    }
}

impl Drop for MiShareListener {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.stop.request_stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_bind_is_retryable_and_stop_releases_port() {
        let blocker = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = blocker.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("mishare-listener-fixture-{}", uuid::Uuid::new_v4()));
        let engine = Arc::new(FileTransferEngine::new(&dir, &dir));
        let mut listener = MiShareListener::default();
        let stop = StopToken::default();
        assert!(listener.start(engine.clone(), addr, stop.clone()).is_err());
        assert!(listener.0.is_none());
        drop(blocker);
        engine.set_primary_routing(true, false);
        assert!(listener.start(engine.clone(), addr, stop.clone()).is_err());
        assert!(listener.0.is_none());
        engine.set_primary_routing(false, true);
        listener.start(engine.clone(), addr, stop).unwrap();
        listener.stop();
        // 使用实际监听入口的 Socket 选项验证，允许系统存在已关闭连接的 TIME_WAIT 记录。
        listener.start(engine, addr, StopToken::default()).unwrap();
        listener.stop();
        let _ = std::fs::remove_dir_all(dir);
    }
}
