//! 云定位和设备命令动作。

use super::CloudFindView;
use crate::application_api::{CloudFindDeviceView, FindCommand};
use crate::i18n::{current_locale, Locale};
use gpui::Context;

impl CloudFindView {
    pub(crate) fn trigger_cloud_find_command(
        &mut self,
        dev: CloudFindDeviceView,
        cmd: FindCommand,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let name = dev.display_name.clone();
        cx.spawn(async move |this, cx| {
            let res = client.send_find_command(dev, cmd).await;
            let _ = this.update(cx, |this, cx| {
                if !session.is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("已向「{name}」发送{label}指令"),
                                Locale::EnUs => format!("Sent \"{label}\" command to {name}"),
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("发送{label}指令失败：{err}"),
                                Locale::EnUs => {
                                    format!("Failed to send \"{label}\" command: {err}")
                                }
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_cloud_find_device(
        &mut self,
        dev: CloudFindDeviceView,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let name = dev.display_name.clone();
        cx.spawn(async move |this, cx| {
            let res = client.refresh_find_device(dev).await;
            let _ = this.update(cx, |this, cx| {
                if !session.is_current() {
                    return;
                }
                match res {
                    Ok(updated) => {
                        let still_selected =
                            this.selected_cloud_find_fid.as_ref() == Some(&updated.fid);
                        this.update_cloud(cx, false, |snapshot| {
                            if let Some(slot) = snapshot
                                .find_devices
                                .iter_mut()
                                .find(|d| d.fid == updated.fid)
                            {
                                *slot = updated;
                            }
                        });
                        this.persist_cloud(cx);
                        if still_selected {
                            this.sync_find_map_markers(true, cx);
                        }
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("已刷新「{name}」定位与电量状态"),
                                Locale::EnUs => format!("Refreshed location and battery for {name}"),
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("刷新「{name}」状态失败：{err}"),
                                Locale::EnUs => format!("Failed to refresh {name}: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
