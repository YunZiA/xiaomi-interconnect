//! 设备互联动作、设备状态刷新与响铃/投屏/热点状态的更新。

use super::*;

impl InterconnectView {
    pub(crate) fn toggle_device_ring(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let is_ringing_this = self.snapshot(cx).ringfind_operations.iter()
            .any(|operation| operation.target.eq_ignore_ascii_case(&device_id) && operation.wants_ringing());
        let next_ring = !is_ringing_this;
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (result, snap) = cx
                .background_executor()
                .spawn(async move {
                    let result = if next_ring {
                        client.start_ringfind(&device_id, &device_name)
                    } else {
                        client.stop_ringfind(&device_id)
                    };
                    (result, client.fetch_snapshot())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                if let Err(error) = result {
                    this.show_toast(format!("响铃操作失败：{error}"), cx);
                } else { this.show_toast(
                    if next_ring {
                        format!("已向「{dev_name_toast}」发起响铃查找（再按一次停止）")
                    } else {
                        format!("已请求停止「{dev_name_toast}」响铃查找，等待手机确认")
                    },
                    cx,
                ); }
                cx.notify();
            });
        })
        .detach();
    }

    /// 判断指定设备是否存在可停止的投屏操作。
    pub(crate) fn is_device_mirroring(
        &self,
        device_id: &str,
        ip_addresses: &[String],
        cx: &App,
    ) -> bool {
        self.snapshot(cx)
            .is_device_mirroring(device_id, ip_addresses)
    }

    pub(crate) fn toggle_device_mirror(
        &mut self,
        device_id: String,
        device_name: String,
        peer_ip: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ip_slice: Vec<String> = peer_ip.iter().cloned().collect();
        let is_mirroring_this = self.is_device_mirroring(&device_id, &ip_slice, cx);
        let next_mirror = !is_mirroring_this;
        let client = self.client.clone();
        let dev_id_for_call = device_id.clone();
        let dev_name_toast = device_name.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = if next_mirror {
                        client.start_mirror_cast(&dev_id_for_call, peer_ip.as_deref())
                    } else {
                        client.stop_mirror_cast_for_device(&dev_id_for_call, peer_ip.as_deref())
                    };
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_mirror {
                                format!("已向「{dev_name_toast}」发起镜像投屏请求")
                            } else {
                                format!("已请求停止「{dev_name_toast}」投屏")
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("投屏操作失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn send_mirror_nav_command(
        &mut self,
        device_id: String,
        command: crate::gpui_app::backend::MirrorNavigation,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.send_mirror_command(&device_id, command) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    this.show_toast(format!("发送「{label}」指令失败：{err}"), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_mirror_keyframe(&mut self, device_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request_mirror_idr(&device_id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.show_toast("已请求手机编码关键帧 (IDR)", cx),
                    Err(err) => this.show_toast(format!("请求关键帧失败：{err}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换指定设备的镜像投屏发声位置（电脑发声 <-> 手机发声）。
    pub(crate) fn toggle_mirror_audio_routing(
        &mut self,
        device_id: String,
        peer_ip: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ip_slice: Vec<String> = peer_ip.iter().cloned().collect();
        let current = self
            .snapshot(cx)
            .mirror_audio_for_device(&device_id, &ip_slice);
        let next = !current;
        self.update_snapshot(cx, |snapshot| {
            snapshot.mirror_audio_enabled = next;
            if !device_id.is_empty() {
                snapshot.mirror_device_audio.insert(device_id.clone(), next);
            }
            if let Some(ip) = &peer_ip {
                snapshot.mirror_device_audio.insert(ip.clone(), next);
            }
        });
        cx.notify();

        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.set_mirror_audio_routing(&device_id, peer_ip.as_deref(), next);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                match res {
                    Ok(on_pc) => {
                        this.show_toast(
                            if on_pc {
                                "投屏声音已切换至电脑播放"
                            } else {
                                "投屏声音已切换回手机播放"
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("切换发声设备失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换指定设备的手机个人热点开关（`hotspot.start` / `hotspot.stop`）。
    pub(crate) fn toggle_device_hotspot(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let currently_active = self
            .snapshot(cx)
            .hotspot_for_device(&device_id)
            .is_some_and(|h| h.is_active_or_opening())
            || self.runtime.read(cx).hotspot_target_device_id() == Some(device_id.as_str());
        let next_open = !currently_active;
        let target = next_open.then(|| device_id.clone());
        self.runtime
            .update(cx, |store, cx| store.set_hotspot_target(target, cx));
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name;
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = if next_open {
                        client.start_hotspot(&device_id)
                    } else {
                        client.stop_hotspot(&device_id)
                    };
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                if !next_open {
                    this.runtime
                        .update(cx, |store, cx| store.set_hotspot_target(None, cx));
                }
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_open {
                                format!("已向「{dev_name_toast}」请求开启手机热点")
                            } else {
                                format!("已向「{dev_name_toast}」请求关闭手机热点")
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.runtime
                            .update(cx, |store, cx| store.set_hotspot_target(None, cx));
                        this.show_toast(format!("手机热点操作失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 请求同步指定设备的手机最近任务列表（`mirror.query_recent_apps`）。
    pub(crate) fn refresh_recent_apps(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.recent_apps_loading {
            return;
        }
        self.recent_apps_loading = true;
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name;
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.query_recent_apps(&device_id);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.recent_apps_loading = false;
                this.replace_snapshot(&command, snap, cx);
                match res {
                    Ok(()) => {
                        this.show_toast(
                            format!("已向「{dev_name_toast}」请求同步最近应用列表"),
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("同步最近应用失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 请求在桌面独立小窗中打开手机指定应用（`mirror.open_recent_app`）。
    pub(crate) fn launch_recent_app(
        &mut self,
        device_id: String,
        package_name: String,
        app_label: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.open_recent_app(&device_id, &package_name);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.replace_snapshot(&command, snap, cx);
                match res {
                    Ok(()) => {
                        this.show_toast(format!("已请求在独立窗口打开「{app_label}」"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("打开「{app_label}」失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 强制刷新设备状态：请求 BLE 运行时立即重做一次 `00150323` 设备信息交换，
    /// 再拉取完整快照。与 `refresh_now`（仅重取快照）不同，本方法会主动更新端点/通道状态。
    pub(crate) fn request_device_refresh(&mut self, cx: &mut Context<Self>) {
        if self.device_refresh_in_flight {
            return;
        }
        self.device_refresh_in_flight = true;
        self.show_toast("正在强制刷新设备状态…", cx);
        let client = self.client.clone();
        let command = self.begin_snapshot_command(cx);
        cx.spawn(async move |this, cx| {
            let client_for_request = client.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    client_for_request.refresh_devices()
                })
                .await;
            let snap = cx
                .background_executor()
                .spawn(async move { client.fetch_snapshot() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.device_refresh_in_flight = false;
                this.replace_snapshot(&command, snap, cx);
                match result {
                    Ok(_) => this.show_toast("已强制刷新设备状态", cx),
                    Err(error) => this.show_toast(format!("强制刷新失败：{error:#}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
