//! 远程文件业务的 Runtime 门面，保持发现资格、身份解析和业务授权职责在后端。
use super::{CommandError, CommandResult, Runtime};
use crate::services::remote_file::{
    RemoteDeviceFileState, RemoteFileCategory, RemoteFileEntry, RemoteFileService,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

impl Runtime {
    pub(crate) fn remote_file_status(self: &Arc<Self>) -> Vec<RemoteDeviceFileState> {
        let mut eligible: Vec<_> = self
            .current_visible_discovered_devices()
            .into_iter()
            .filter(|device| device.capabilities().remote_files)
            .collect();
        // 远程文件控制与数据通道均使用 SDK 认证身份分桶，而不是发现别名。
        for device in &mut eligible {
            if let Some(id) = self.resolve_sdk_peer(&device.device_id) {
                device.device_id = id.to_string();
            }
        }
        let mut unique = std::collections::HashSet::new();
        eligible.retain(|device| unique.insert(device.device_id.clone()));
        let visible_id = |id: &str| {
            eligible.iter().any(|d| {
                crate::continuity::discovery::endpoint_cache::same_device_id(&d.device_id, id)
            })
        };
        for d in &eligible {
            let ip = d.ip_addresses.first().map(String::as_str).unwrap_or("");
            self.plugin_host
                .remote_file
                .register_peer(&d.device_id, &d.device_name, ip);
        }
        let now_ms = crate::host::clock::unix_ms_i64();
        let mut devices = self.plugin_host.remote_file.device_states();
        devices.retain(|state| visible_id(&state.device_id));
        let lan_target = eligible.iter().find(|d| {
            !d.ip_addresses.is_empty()
                && devices.iter().any(|state| {
                    crate::continuity::discovery::endpoint_cache::same_device_id(
                        &d.device_id,
                        &state.device_id,
                    ) && state.should_auto_connect(now_ms)
                })
        });
        let selected = lan_target.or_else(|| {
            devices
                .iter()
                .all(|state| state.should_auto_connect(now_ms))
                .then(|| crate::runtime::sync::default_automatic_device(&eligible))
                .flatten()
        });
        if let Some(target) = selected {
            self.plugin_host
                .remote_file
                .auto_connect_if_needed(&target.device_id);
            devices = self.plugin_host.remote_file.device_states();
            devices.retain(|state| visible_id(&state.device_id));
        }
        devices
    }

    /// 仅注册支持远程文件管理的当前可见账号设备；返回 SDK 身份与自动建立会话的资格。
    fn register_visible_remote_file_target(
        self: &Arc<Self>,
        device_id: &str,
        no_target_message: &str,
    ) -> CommandResult<(String, bool)> {
        let visible = self.current_visible_discovered_devices();
        let target = if device_id.trim().is_empty() || device_id == "default" {
            let eligible: Vec<_> = visible
                .iter()
                .filter(|device| device.capabilities().remote_files)
                .cloned()
                .collect();
            crate::runtime::sync::default_automatic_device(&eligible).cloned()
        } else {
            match crate::runtime::sync::resolve_visible_device(&visible, device_id) {
                Ok(Some(device)) if !device.capabilities().remote_files => {
                    return Err(CommandError::new(
                        "device_not_supported",
                        "该设备不支持远程文件管理",
                    ));
                }
                Ok(device) => device.cloned(),
                Err(error) => return Err(CommandError::new("ambiguous_device", error.to_string())),
            }
        };
        let Some(target) = target else {
            return Err(CommandError::new("no_eligible_device", no_target_message));
        };
        let device_id = self
            .resolve_sdk_peer(&target.device_id)
            .map(|id| id.to_string())
            .unwrap_or_else(|| target.device_id.clone());
        self.plugin_host.remote_file.register_peer(
            &device_id,
            &target.device_name,
            target
                .ip_addresses
                .first()
                .map(String::as_str)
                .unwrap_or(""),
        );
        Ok((device_id, target.supports_automatic_session()))
    }

    pub(crate) fn remote_file_connect(
        self: &Arc<Self>,
        device_id: &str,
    ) -> CommandResult<(String, Vec<RemoteDeviceFileState>)> {
        self.require_cross_device_flow()?;
        let (device_id, _) =
            self.register_visible_remote_file_target(device_id, "没有可连接的当前账号设备")?;
        let message = self
            .plugin_host
            .remote_file
            .connect_and_authorize(&device_id)
            .unwrap_or_else(|e| e.to_string());
        let devices = self.plugin_host.remote_file.device_states();
        Ok((message, devices))
    }

    pub(crate) fn remote_file_list(
        self: &Arc<Self>,
        raw_dev_id: &str,
        path: &str,
    ) -> CommandResult<(String, Vec<RemoteFileEntry>)> {
        let (device_id, supports_automatic_session) =
            self.register_visible_remote_file_target(raw_dev_id, "没有可读取的当前账号设备")?;
        let now_ms = crate::host::clock::unix_ms_i64();
        if supports_automatic_session
            && self.has_remote_file_wlan_route(&device_id)
            && self
                .plugin_host
                .remote_file
                .device_states()
                .iter()
                .find(|s| {
                    crate::continuity::discovery::endpoint_cache::same_device_id(
                        &s.device_id,
                        &device_id,
                    )
                })
                .is_none_or(|s| s.should_auto_connect(now_ms))
        {
            self.plugin_host
                .remote_file
                .auto_connect_if_needed(&device_id);
        }
        self.plugin_host
            .remote_file
            .list_directory(&device_id, path)
            .map(|entries| (RemoteFileService::normalize_remote_path(path), entries))
            .map_err(|error| CommandError::new("remote_file_list_failed", error.to_string()))
    }

    pub(crate) fn remote_file_category(
        &self,
        device_id: &str,
        category: RemoteFileCategory,
    ) -> Vec<RemoteFileEntry> {
        let peer = self.resolve_sdk_peer(device_id).map(|id| id.to_string());
        self.plugin_host
            .remote_file
            .list_by_category(peer.as_deref().unwrap_or(device_id), category)
    }

    pub(crate) fn remote_file_search(&self, device_id: &str, query: &str) -> Vec<RemoteFileEntry> {
        let peer = self.resolve_sdk_peer(device_id).map(|id| id.to_string());
        self.plugin_host.remote_file.search_files(peer.as_deref().unwrap_or(device_id), query)
    }

    pub(crate) fn remote_file_mkdir(&self, device_id: &str, path: &str) -> CommandResult<()> {
        self.plugin_host
            .remote_file
            .create_directory(device_id, path)
            .map_err(|error| CommandError::new("remote_file_mkdir_failed", error.to_string()))
    }

    pub(crate) fn remote_file_delete(
        &self,
        device_id: &str,
        path: &str,
        is_dir: bool,
    ) -> CommandResult<()> {
        self.plugin_host
            .remote_file
            .delete_entry(device_id, path, is_dir)
            .map_err(|error| CommandError::new("remote_file_delete_failed", error.to_string()))
    }

    pub(crate) fn remote_file_rename(
        &self,
        device_id: &str,
        source: &str,
        destination: &str,
    ) -> CommandResult<()> {
        let peer = self.resolve_sdk_peer(device_id).map(|id| id.to_string());
        self.plugin_host
            .remote_file
            .rename_or_move_entry(peer.as_deref().unwrap_or(device_id), source, destination)
            .map_err(|error| {
                let code = match error.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
                    Some(std::io::ErrorKind::AlreadyExists) => "remote_file_already_exists",
                    _ => "remote_file_rename_failed",
                };
                CommandError::new(code, error.to_string())
            })
    }

    pub(crate) fn remote_file_download(
        &self,
        device_id: &str,
        remote_path: &str,
        dest_dir: Option<&Path>,
    ) -> CommandResult<PathBuf> {
        let dest_dir = dest_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.file_transfer.download_dir());
        self.plugin_host
            .remote_file
            .download_file(device_id, remote_path, &dest_dir)
            .map_err(|error| CommandError::new("remote_file_download_failed", error.to_string()))
    }

    pub(crate) fn remote_file_upload(
        &self,
        device_id: &str,
        local_path: &Path,
        remote_dir: &str,
    ) -> CommandResult<String> {
        self.plugin_host
            .remote_file
            .upload_file(device_id, local_path, remote_dir)
            .map_err(|error| CommandError::new("remote_file_upload_failed", error.to_string()))
    }

    /// 判断远程文件目标当前是否具备可用的局域网连接线索（已登记有效 IP 或已有常规 WLAN 认证会话）。
    fn has_remote_file_wlan_route(&self, resolved_id: &str) -> bool {
        let has_peer_ip = self
            .plugin_host
            .remote_file
            .device_states()
            .iter()
            .any(|state| {
                crate::continuity::discovery::endpoint_cache::same_device_id(
                    &state.device_id,
                    resolved_id,
                ) && !state.peer_ip.trim().is_empty()
            });
        if has_peer_ip {
            return true;
        }
        let resolved_peer = self.resolve_sdk_peer(resolved_id);
        self.engine
            .snapshot()
            .message_center_peers
            .into_iter()
            .any(|entry| {
                entry.medium == interconnect_core::sdk::MediumKind::Wlan
                    && (entry.peer.matches(resolved_id)
                        || resolved_peer == Some(entry.peer.short_id))
            })
    }

    pub(crate) fn remote_file_mount_open(
        self: &Arc<Self>,
        device_id: &str,
    ) -> CommandResult<String> {
        self.require_cross_device_flow()?;
        let (resolved_id, _) =
            self.register_visible_remote_file_target(device_id, "没有可挂载的当前账号设备")?;
        if !self.plugin_host.remote_file.has_active_smb(&resolved_id) {
            if !self.has_remote_file_wlan_route(&resolved_id) {
                return Err(CommandError::new(
                    "device_offline",
                    "当前未建立与手机的局域网连接，无法挂载手机存储",
                ));
            }
            let _ = self
                .plugin_host
                .remote_file
                .connect_and_authorize(&resolved_id);
        }
        self.plugin_host
            .remote_file
            .mount_and_open_in_system_file_manager(&resolved_id)
            .map_err(|error| {
                let code = if self.has_remote_file_wlan_route(&resolved_id) {
                    "remote_file_mount_failed"
                } else {
                    "device_offline"
                };
                CommandError::new(code, error.to_string())
            })
    }

    pub(crate) fn remote_file_writeback(
        &self,
        remote_url: &str,
        local_path: &Path,
    ) -> CommandResult<()> {
        std::fs::read(local_path)
            .and_then(|bytes| {
                self.plugin_host
                    .remote_file
                    .writeback_mirror_resource(remote_url, &bytes)
                    .map_err(std::io::Error::other)
            })
            .map_err(|error| CommandError::new("remote_file_writeback_failed", error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::discovery::mdns::DiscoveredXiaomiDevice;
    use interconnect_core::sdk::ble::{build_fcc0_service_data, XiaomiBleAdvertisement};
    use std::time::{Duration, Instant};

    #[test]
    fn ble_only_remote_file_mount_fails_immediately_with_device_offline() {
        let root =
            std::env::temp_dir().join(format!("remote-mount-offline-{}", uuid::Uuid::new_v4()));
        let runtime = Runtime::open_for_test(&root).unwrap();
        let short_id = [0x12, 0x34, 0x56, 0x78];
        let mut data = build_fcc0_service_data(short_id, [0xAA, 0xBB], "示例手机", &[]);
        data[2] = 1;
        let advert = XiaomiBleAdvertisement::parse_fcc0(Default::default(), None, &data).unwrap();
        let candidate = DiscoveredXiaomiDevice::from_ble_advertisement(&advert).unwrap();
        runtime
            .plugin_host
            .remote_file
            .register_peer(&candidate.device_id, &candidate.device_name, "");

        let started = Instant::now();
        assert!(!runtime.has_remote_file_wlan_route(&candidate.device_id));
        assert!(started.elapsed() < Duration::from_millis(200));

        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn auto_connect_recovers_after_error_cooldown_but_skips_unsupported_channel() {
        use crate::services::remote_file::AUTO_RECONNECT_ERROR_COOLDOWN_MS;

        let mut state = RemoteDeviceFileState {
            device_id: "AABBCCDD".into(),
            auth_status: "idle".into(),
            updated_at_ms: 1_000_000,
            ..Default::default()
        };
        assert!(state.should_auto_connect(1_000_000));

        // 临时失败在冷却窗口内不自动重连，超过冷却窗口后允许恢复。
        state.auth_status = "error".into();
        assert!(!state.should_auto_connect(1_000_000 + AUTO_RECONNECT_ERROR_COOLDOWN_MS - 1));
        assert!(state.should_auto_connect(1_000_000 + AUTO_RECONNECT_ERROR_COOLDOWN_MS));

        // 对端明确不支持时即使超过冷却窗口也不再自动重连。
        state.channel_unsupported = true;
        assert!(!state.should_auto_connect(1_000_000 + AUTO_RECONNECT_ERROR_COOLDOWN_MS * 10));
    }
}
