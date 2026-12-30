//! 在文件页可见期间跟进当前设备的建连结果。缓存目录不代表实时连接已就绪。

use super::RemoteFilesView;
use crate::application_api::{AppResult, RemoteDeviceFileState};
use crate::i18n::tr;
use gpui::{App, Context};
use std::time::Duration;

// 覆盖 WLAN 认证等待和控制通道冷启动重试，后台未能给出终态时仍允许用户手动重试。
const MAX_STATUS_CHECKS: usize = 120;

pub(super) fn pending(state: &RemoteDeviceFileState) -> bool {
    state.auth_status == "waiting_phone_confirm"
        || (!state.mount_ready && state.auth_status == "connecting" && state.last_error.is_none())
}

/// 手机端控制面已响应但 `onInitResult` 返回非 0 状态（如 522），处于只读目录索引模式。
pub(super) fn smb_init_failed(state: &RemoteDeviceFileState) -> bool {
    state.auth_status.starts_with("rejected(")
}

/// 已授权后通道仍可能断开，保留的授权标记不能覆盖本轮错误或手机确认请求。
pub(super) fn ready(state: &RemoteDeviceFileState) -> bool {
    state.last_error.is_none()
        && !pending(state)
        && (state.mount_ready || state.auth_status == "authorized")
}

impl RemoteFilesView {
    fn pending_device(&self, generation: u64, cx: &App) -> Option<&str> {
        if self.request_generation != generation
            || self.account_generation != self.runtime.read(cx).account_generation()
        {
            return None;
        }
        let device = self.remote_file_device_id.as_deref().or_else(|| {
            self.remote_file_states
                .iter()
                .find(|s| s.reachable)
                .or_else(|| self.remote_file_states.first())
                .map(|s| s.device_id.as_str())
        })?;
        self.remote_file_states
            .iter()
            .find(|s| s.device_id.eq_ignore_ascii_case(device) && pending(s))
            .map(|s| s.device_id.as_str())
    }

    /// 只跟进这一轮查询的目标，换号、导航、重新查询或离开页面后不再请求或回写。
    pub(super) fn watch_connection(&self, cx: &mut Context<Self>) {
        let generation = self.request_generation;
        let Some(device) = self.pending_device(generation, cx).map(str::to_owned) else {
            return;
        };
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            for attempt in 1..=MAX_STATUS_CHECKS {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if !this
                    .read_with(cx, |this, cx| {
                        this.pending_device(generation, cx) == Some(device.as_str())
                    })
                    .unwrap_or(false)
                {
                    break;
                }
                let states = client.remote_file().status_snapshot().await;
                let again = this
                    .update(cx, |this, cx| {
                        this.apply_connection_snapshot(
                            generation,
                            &device,
                            states,
                            attempt == MAX_STATUS_CHECKS,
                            cx,
                        )
                    })
                    .unwrap_or(false);
                if !again {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn apply_connection_snapshot(
        &mut self,
        generation: u64,
        device: &str,
        result: AppResult<Vec<RemoteDeviceFileState>>,
        expired: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_device(generation, cx) != Some(device) {
            return false;
        }
        let Some(current) = self
            .remote_file_states
            .iter_mut()
            .find(|s| s.device_id == device)
        else {
            return false;
        };
        let failure = match result {
            Ok(states) => {
                if let Some(next) = states
                    .into_iter()
                    .find(|s| s.device_id.eq_ignore_ascii_case(device))
                {
                    if *current != next {
                        *current = next;
                        cx.notify();
                    }
                    if ready(current) {
                        self.reload_current_query(cx);
                        return false;
                    }
                    if !pending(current) && smb_init_failed(current) {
                        if current.indexed_file_count > 0 {
                            self.reload_current_query(cx);
                        } else if self.remote_file_entries.is_empty() && !expired {
                            let path = self.remote_file_current_path.clone();
                            let cat = self.remote_file_category;
                            let account_generation = self.runtime.read(cx).account_generation();
                            self.spawn_index_follow_up(
                                device.to_owned(),
                                path,
                                cat,
                                generation,
                                account_generation,
                                true,
                                cx,
                            );
                        }
                        return false;
                    }
                    if !pending(current) || !expired {
                        return pending(current);
                    }
                    tr(
                        "等待手机文件服务超时，请检查网络后重试",
                        "Timed out waiting for phone file service. Check your network and retry.",
                    )
                } else {
                    tr(
                        "无法找到手机，请检查设备连接后重试",
                        "Phone not found. Check the device connection and retry.",
                    )
                }
            }
            Err(_) if !expired => return true,
            Err(_) => tr(
                "无法读取手机文件服务状态，请重试",
                "Failed to read phone file service status. Please retry.",
            ),
        };
        current.auth_status = "error".into();
        current.last_error = Some(failure.into());
        cx.notify();
        false
    }
}
