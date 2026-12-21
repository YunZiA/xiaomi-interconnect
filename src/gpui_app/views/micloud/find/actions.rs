//! 云定位和设备命令动作。

use super::CloudFindView;
use crate::gpui_app::backend::{CloudFindDeviceView, FIND_CMD_LOCATE};
use gpui::Context;

impl CloudFindView {
    pub(crate) fn trigger_cloud_find_command(
        &mut self,
        dev: CloudFindDeviceView,
        cmd: i32,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.cloud_session(cx);
        let session = client.clone();
        let name = dev.display_name.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        mc.send_find_device_command(
                            &dev.user_id,
                            &dev.fid,
                            dev.default_component_id,
                            cmd,
                        )
                        .await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(()) => {
                        this.show_toast(format!("已向「{name}」发送{label}指令"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("发送{label}指令失败：{err}"), cx);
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
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.run_micloud_blocking(|mc| async move {
                        if dev.can_locate {
                            let _ = mc
                                .send_find_device_command(
                                    &dev.user_id,
                                    &dev.fid,
                                    dev.default_component_id,
                                    FIND_CMD_LOCATE,
                                )
                                .await;
                        }
                        mc.get_find_device_status(&dev.user_id, &dev.fid, true)
                            .await
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !session.cloud_session_is_current() {
                    return;
                }
                match res {
                    Ok(updated) => {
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
                        this.sync_find_map_markers(true, cx);
                        this.show_toast(format!("已刷新「{name}」定位与电量状态"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("刷新「{name}」状态失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
