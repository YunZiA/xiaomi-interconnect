//! 设备互联动作、设备状态刷新与响铃/投屏/热点状态的更新。

use super::*;
use crate::application_api::{events::Domain, Business, DeviceCapabilities, DeviceInfo, SessionId};
use crate::gpui_app::views::page::available_owner;

/// 入口同时检查对端能力与本机业务归属。副身份未就绪时保留设置，暂停向该身份发起新请求。
pub(super) fn action_capabilities(snapshot: &AppSnapshot, device: &DeviceInfo) -> DeviceCapabilities {
    let mut capabilities = device.device_capabilities();
    let profile = snapshot.device_profile;
    let available = |business| available_owner(profile, business).is_some();
    capabilities.screen_mirror &= available(Business::Mirror);
    capabilities.ringfind &= available(Business::Ring);
    capabilities.hotspot &= available(Business::Hotspot);
    capabilities.notification_relay &= available(Business::Notification);
    capabilities.file_transfer &= available(Business::Send);
    capabilities.remote_files &= available(Business::RemoteFile);
    capabilities.clipboard_sync &= available(Business::Clipboard);
    capabilities
}

/// 统一判定指定设备当前是否允许展示跨端解锁入口：
/// 要求设备在线、对端支持手机解锁、投屏业务可用，且投屏归属身份支持跨端解锁（MacBook、小米平板与小米电脑，排除其他电脑）。
pub(super) fn can_unlock_phone(
    snapshot: &AppSnapshot,
    device: &DeviceInfo,
    actions: DeviceCapabilities,
) -> bool {
    device.connected()
        && device.supports_phone_unlock()
        && actions.screen_mirror
        && available_owner(snapshot.device_profile, Business::Mirror)
            .is_some_and(DeviceMode::supports_phone_unlock)
}

impl InterconnectView {
    pub(crate) fn toggle_device_ring(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let is_ringing_this = self
            .snapshot(cx)
            .ringfind_operations
            .iter()
            .any(|operation| {
                operation.target.eq_ignore_ascii_case(&device_id) && operation.wants_ringing()
            });
        let next_ring = !is_ringing_this;
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name.clone();
        cx.spawn(async move |this, cx| {
            let result = if next_ring {
                client.ring().start(device_id, device_name).await
            } else {
                client.ring().stop(device_id).await
            };
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.report_error(tr!(devices::ring_device), error, cx);
                } else {
                    this.show_toast(
                        if next_ring {
                            tr!(devices::ring_requested, dev_name_toast)
                        } else {
                            tr!(devices::stop_ring_requested, dev_name_toast)
                        },
                        cx,
                    );
                }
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
        let dev_name_toast = device_name;
        cx.spawn(async move |this, cx| {
            let res = if next_mirror {
                client.mirror().open_screen(device_id, peer_ip).await
            } else {
                client.mirror().stop_device(device_id, peer_ip).await
            };
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_mirror {
                                tr!(devices::mirror_requested, dev_name_toast)
                            } else {
                                tr!(devices::stop_mirror_requested, dev_name_toast)
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.report_error(tr!(devices::screen_mirroring), err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn close_mirror_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            if let Err(error) = client.mirror().close_session(id).await {
                let _ = this.update(cx, |this, cx| {
                    this.report_error(tr!(devices::close_mirror_window), error, cx)
                });
            }
        })
        .detach();
    }

    pub(crate) fn send_mirror_nav_command(
        &mut self,
        id: SessionId,
        command: crate::application_api::MirrorNavigation,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.mirror().navigate(id, command).await;
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    let action = tr!(devices::send_command, label);
                    this.report_error(&action, err, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_mirror_keyframe(&mut self, id: SessionId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.mirror().request_idr(id).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.show_toast(tr!(devices::requested_frame_refresh), cx)
                    }
                    Err(err) => this.report_error(tr!(devices::request_keyframe), err, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_mirror_audio_routing(
        &mut self,
        id: SessionId,
        next: bool,
        cx: &mut Context<Self>,
    ) {
        self.update_snapshot(Domain::Mirror, cx, |snapshot| {
            if let Some(session) = snapshot.mirror_sessions.iter_mut().find(|s| s.id == id) {
                session.audio_enabled = next;
            }
        });
        cx.notify();

        let client = self.client.clone();
        let command = self.begin_snapshot_command(Domain::Mirror, cx);
        cx.spawn(async move |this, cx| {
            let res = client.mirror().set_audio_routing(id, next).await;
            drop(command);
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    this.report_error(tr!(devices::toggle_window_audio), err, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换指定设备的手机个人热点开关（`hotspot.start` / `hotspot.stop`）。
    /// 界面状态完全派生自后端权威 `HotspotDeviceView`，不维护前端乐观镜像。
    pub(crate) fn toggle_device_hotspot(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let currently_active = self
            .snapshot(cx)
            .hotspot_for_device(&device_id)
            .is_some_and(|h| h.is_active_or_opening());
        let next_open = !currently_active;
        let client = self.client.clone();
        let dev_name_toast = device_name;
        cx.spawn(async move |this, cx| {
            let res = client.hotspot().set_enabled(device_id, next_open).await;
            let _ = this.update(cx, |this, cx| {
                this.runtime.update(cx, |store, _| {
                    store.refresh(crate::application_api::events::Domain::Hotspot);
                });
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_open {
                                tr!(devices::hotspot_requested, dev_name_toast)
                            } else {
                                tr!(devices::stop_hotspot_requested, dev_name_toast)
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.report_error(tr!(devices::phone_hotspot), err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 手动请求本机连接指定设备已开启的手机个人热点 Wi-Fi。
    pub(crate) fn connect_device_hotspot_wifi(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = client.hotspot().connect_wifi(device_id).await;
            let _ = this.update(cx, |this, cx| {
                this.runtime.update(cx, |store, _| {
                    store.refresh(crate::application_api::events::Domain::Hotspot);
                });
                match res {
                    Ok(()) => {
                        this.show_toast(
                            tr!(devices::connecting_hotspot, device_name),
                            cx,
                        );
                    }
                    Err(err) => {
                        this.report_error(tr!(devices::connect_to_hotspot_wifi), err, cx);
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
        cx.spawn(async move |this, cx| {
            let res = client.mirror().open_app(device_id, package_name).await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_now(Domain::Mirror, cx);
                match res {
                    Ok(()) => {
                        this.show_toast(
                            tr!(devices::open_window_requested, app_label),
                            cx,
                        );
                    }
                    Err(err) => {
                        let action = tr!(devices::open_app, app_label);
                        this.report_error(&action, err, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 从电脑端明确请求手机解锁。该动作只在用户点击入口后发送认证请求。
    pub(crate) fn unlock_phone(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let key = device_id.trim().to_ascii_uppercase();
        if !self.unlocking_devices.insert(key.clone()) {
            self.show_toast(
                tr!(devices::unlock_in_progress),
                cx,
            );
            return;
        }
        self.show_toast(
            tr!(devices::unlock_requested, device_name),
            cx,
        );
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.mirror().unlock_phone(device_id).await;
            let _ = this.update(cx, |this, cx| {
                this.unlocking_devices.remove(&key);
                this.refresh_now(Domain::Mirror, cx);
                match result {
                    Ok(()) => this.show_toast(
                        tr!(devices::unlocked, device_name),
                        cx,
                    ),
                    Err(error) => {
                        let action = tr!(devices::unlock_device, device_name);
                        this.report_error(&action, error, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 主动请求发现服务刷新，设备结果通过订阅返回。
    pub(crate) fn request_device_refresh(&mut self, cx: &mut Context<Self>) {
        if self.device_refresh_in_flight {
            return;
        }
        self.device_refresh_in_flight = true;
        self.show_toast(tr!(devices::force_refreshing_status), cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.device().refresh().await;
            let _ = this.update(cx, |this, cx| {
                this.device_refresh_in_flight = false;
                this.refresh_now(Domain::Device, cx);
                match result {
                    Ok(_) => {
                        let snapshot = this.snapshot(cx);
                        let toast = if snapshot.ble.radio_on == Some(false) {
                            tr!(devices::bluetooth_required)
                        } else if !snapshot.device_profile.identity_ready {
                            tr!(devices::certificate_required)
                        } else {
                            tr!(devices::device_refresh_requested)
                        };
                        this.show_toast(toast, cx);
                    }
                    Err(error) => this.report_error(tr!(devices::refresh_devices), error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
