//! 有配对 Stop 操作的 BlueZ 会话租约。在取消或显式释放时都先停止，再释放同路径的互斥锁。

use super::*;
use tokio::sync::OwnedMutexGuard;

pub(super) struct MethodLease {
    pending: Option<(Proxy<'static>, OwnedMutexGuard<()>)>,
    stop_method: &'static str,
    runtime: tokio::runtime::Handle,
}

impl MethodLease {
    pub(super) fn new(
        bus: &Bus,
        proxy: Proxy<'static>,
        guard: OwnedMutexGuard<()>,
        stop_method: &'static str,
    ) -> Self {
        Self {
            pending: Some((proxy, guard)),
            stop_method,
            runtime: bus.0.runtime.clone(),
        }
    }

    pub(super) async fn stop(mut self) {
        if let Some((proxy, _guard)) = self.pending.take() {
            let _ = proxy.call::<_, _, ()>(self.stop_method, &()).await;
        }
    }
}

impl Drop for MethodLease {
    fn drop(&mut self) {
        if let Some((proxy, guard)) = self.pending.take() {
            let method = self.stop_method;
            self.runtime.spawn(async move {
                let _guard = guard;
                let _ = proxy.call::<_, _, ()>(method, &()).await;
            });
        }
    }
}
