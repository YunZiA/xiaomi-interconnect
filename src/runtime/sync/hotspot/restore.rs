//! macOS 本机回连只响应显式关闭的那次操作。服务停止、换号、重新开热点都会撤销旧任务。

use super::{HotspotToken, Runtime};
use crate::platform::net_interfaces::WifiReturnPath;
use std::sync::Arc;

pub(in crate::runtime) struct HotspotReturn {
    target: String,
    path: WifiReturnPath,
    close: Option<HotspotToken>,
}

impl HotspotReturn {
    pub(super) fn new(target: String, path: WifiReturnPath) -> Self {
        Self { target, path, close: None }
    }
}

impl Runtime {
    pub(super) fn prepare_hotspot_return(&self, token: &HotspotToken) {
        self.transport.hotspot_return.with(|pending| {
            if let Some(previous) = pending.as_mut().filter(|old| old.target == token.target) {
                previous.close = Some(token.clone());
            }
        });
    }

    pub(super) fn reconcile_hotspot_return(self: &Arc<Self>) {
        let Some((previous, token)) = self.transport.hotspot_return.with(|pending| {
            let token = pending.as_ref().and_then(|item| item.close.clone())?;
            if self.plugin_host.hotspot.is_operation_current(&token) {
                return None;
            }
            Some((pending.take().expect("已匹配关闭操作"), token))
        }) else {
            return;
        };
        let Some(stop) = self.engine.stop_token() else { return };
        let runtime = self.clone();
        let worker = std::thread::Builder::new().name("hotspot-return".into()).spawn(move || {
            let cancelled = || {
                stop.is_stopped() || runtime.is_closed()
                    || !runtime.plugin_host.hotspot.closed_for_return(&token)
            };
            if previous.path.restore(&cancelled).is_err() && !cancelled() {
                runtime.set_last_error("无法恢复原 Wi-Fi，请在系统设置中选择网络");
            }
        });
        if worker.is_err() {
            self.set_last_error("无法启动 Wi-Fi 恢复任务，请在系统设置中选择网络");
        }
    }
}
