//! 设备详情的最近应用请求。进入详情或恢复局域网连接时同步一次，常规状态轮询不重复请求。

use std::collections::HashSet;

use super::InterconnectView;
use crate::application_api::{events::Domain, Business};
use crate::gpui_app::views::page::available_owner;
use crate::i18n::{current_locale, tr, Locale};
use gpui::Context;

/// 账号代次、对端设备 ID、本机投屏身份。业务重新分配时不能复用原身份的在途请求。
type Target = (u64, String, u32);

#[derive(Default)]
pub(super) struct RecentAppsSync {
    target: Option<Target>,
    pending: HashSet<Target>,
}

impl RecentAppsSync {
    pub(super) fn leave(&mut self) {
        // 离开页面不会中止已经发出的查询，快速返回时可复用在途请求。
        self.target = None;
    }

    pub(super) fn available(&self) -> bool {
        self.target.is_some()
    }

    pub(super) fn loading(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|key| self.pending.contains(key))
    }
}

impl InterconnectView {
    pub(super) fn sync_recent_apps_if_ready(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.detail.as_ref() else {
            return;
        };
        let snapshot = self.snapshot(cx);
        let Some(owner) = available_owner(snapshot.device_profile, Business::Mirror) else {
            self.recent_apps_sync.leave();
            return;
        };
        let ready = snapshot.logged_in
            && snapshot.cross_device_flow_enabled
            && snapshot.mirror_relay_enabled
            && !id.is_empty()
            && snapshot.devices.iter().any(|device| {
                device.id == *id
                    && device.connected()
                    && device.has_wlan()
                    && device.supports_mirror()
            });
        if !ready {
            self.recent_apps_sync.leave();
            return;
        }
        let target = (self.runtime.read(cx).account_generation(), id.clone(), owner.device_type());
        if self.recent_apps_sync.target.as_ref() != Some(&target) {
            self.recent_apps_sync.target = Some(target);
            self.refresh_recent_apps(None, cx);
        }
    }

    /// 仅在手动刷新时传入设备名称，自动同步保留已有图标且不弹出提示。
    pub(super) fn refresh_recent_apps(
        &mut self,
        manual_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.recent_apps_sync.target.clone() else {
            return;
        };
        if !self.recent_apps_sync.pending.insert(target.clone()) {
            return;
        }
        let client = self.client.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = client.mirror().query_recent_apps(target.1.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.recent_apps_sync.pending.remove(&target);
                if this.recent_apps_sync.target.as_ref() != Some(&target) {
                    return;
                }
                if result.is_ok() {
                    this.refresh_now(Domain::Mirror, cx);
                }
                if let Some(name) = manual_name {
                    match result {
                        Ok(()) => this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("已同步「{name}」最近应用列表"),
                                Locale::EnUs => format!("Synced recent apps for {name}"),
                            },
                            cx,
                        ),
                        Err(err) => {
                            this.report_error(tr("同步最近应用", "Sync recent apps"), err, cx)
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
