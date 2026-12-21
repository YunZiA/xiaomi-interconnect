use std::future::Future;
use std::path::{Path, PathBuf};

use super::models::{
    AppSnapshot, BleView, ClipboardItemView, HotspotDeviceView, MiShareTransferView,
    NotificationHistoryView, P2pView, RecentAppView, SyncDeviceView,
};
use super::passport::XiaomiLoginCredential;
use super::profile_cache::ProfileCache;

pub const RETENTION_OPTIONS: &[(i32, &str)] = &[
    (3600, "1 小时"),
    (43200, "12 小时"),
    (86400, "24 小时"),
    (604800, "7 天"),
    (2592000, "30 天"),
];

#[derive(Clone)]
pub struct DaemonClient {
    runtime: std::sync::Arc<crate::runtime::Runtime>,
    cloud_scope: Option<(u64, String)>,
    profile: std::sync::Arc<ProfileCache>,
}

impl DaemonClient {
    pub(crate) fn migrate_saved_login(&self) -> anyhow::Result<()> {
        super::migrate_saved_login(&self.runtime.config.data_dir)
    }
    pub(crate) fn load_saved_login_metadata(&self) -> (String, bool) {
        super::load_saved_login_metadata(&self.runtime.config.data_dir)
    }
    pub(crate) fn load_saved_login_credentials(&self) -> (String, String, bool) {
        super::load_saved_login_credentials(&self.runtime.config.data_dir)
    }
    pub(crate) fn save_login_credentials(
        &self,
        account: &str,
        password: &str,
        remember: bool,
    ) -> anyhow::Result<()> {
        super::save_login_credentials(&self.runtime.config.data_dir, account, password, remember)
    }
    pub(crate) fn load_cloud_snapshot(&self, uid: &str) -> Option<super::CloudSnapshot> {
        super::load_cached_cloud_snapshot(&self.runtime.config.data_dir, uid)
    }

    pub(crate) fn save_cloud_snapshot(&self, snapshot: &super::CloudSnapshot) {
        self.runtime
            .with_account_cache_write(&snapshot.user_id, || {
                super::save_cached_cloud_snapshot(&self.runtime.config.data_dir, snapshot)
            });
    }
    pub(crate) fn map_tile_cache(&self) -> std::sync::Arc<super::map_tiles::TileCache> {
        std::sync::Arc::new(super::map_tiles::TileCache::new(
            self.runtime.config.data_dir.join("map_tiles"),
        ))
    }
    pub(crate) fn new(runtime: std::sync::Arc<crate::runtime::Runtime>) -> Self {
        Self {
            runtime,
            cloud_scope: None,
            profile: Default::default(),
        }
    }

    fn active_runtime(&self) -> anyhow::Result<&std::sync::Arc<crate::runtime::Runtime>> {
        self.runtime.require_open()?;
        Ok(&self.runtime)
    }

    pub(crate) fn subscribe_runtime_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.runtime.subscribe_ui_changes()
    }

    pub fn fetch_snapshot(&self) -> AppSnapshot {
        use crate::runtime::sync_state::SyncState;
        let full = self.runtime.ui_full_snapshot_typed();
        let (phase, diagnostic) = match &full.service.state {
            SyncState::DiscoveryOnly { .. } => ("discovery_only".to_owned(), None),
            SyncState::IdentityBootstrapping { .. } => ("identity_bootstrapping".to_owned(), None),
            SyncState::AwaitingTrustedIdentity { reason, .. } => (
                "awaiting_trusted_identity".to_owned(),
                (!reason.is_empty()).then(|| reason.clone()),
            ),
            SyncState::MessageCenterReady { .. } => ("message_center_ready".to_owned(), None),
            SyncState::Failed { reason, .. } => (
                "failed".to_owned(),
                (!reason.is_empty()).then(|| reason.clone()),
            ),
        };
        let mut mirror_device_frames = std::collections::HashMap::new();
        let mut mirror_device_audio = std::collections::HashMap::new();
        for (k, stats) in &full.mirror_device_stats {
            mirror_device_frames.insert(k.clone(), stats.video_frames);
            mirror_device_audio.insert(k.clone(), stats.audio_enabled);
        }

        let mut snap = AppSnapshot {
            logged_in: full.service.logged_in,
            service_running: full.service.service_running,
            transport_ready: full.service.transport_ready,
            local_monitor_running: full.service.clipboard_monitor_running,
            phase,
            connected_device_count: full.service.connected_device_count,
            device_name: if full.local_device_name.is_empty() {
                crate::paths::platform_name().to_owned()
            } else {
                full.local_device_name
            },
            device_id: full.local_device_id,
            app_version: full.service.app_version.to_owned(),
            build_id: full.service.build_id.to_owned(),
            service_start_count: full.service.service_start_count,
            pending_event_count: full.service.pending_event_count as u64,
            diagnostic: diagnostic.or_else(|| full.service.wlan_listener_error.clone()),
            last_error: full.service.last_error.clone().filter(|s| !s.is_empty()),
            devices: full
                .service
                .devices
                .iter()
                .map(SyncDeviceView::from_snapshot_item)
                .collect(),
            history: full
                .history
                .iter()
                .map(ClipboardItemView::from_record)
                .collect(),
            transfers: full
                .transfers
                .iter()
                .map(MiShareTransferView::from_transfer_progress)
                .collect(),
            notifications: full
                .notifications
                .iter()
                .map(NotificationHistoryView::from_snapshot_item)
                .collect(),
            notification_relay: full.notification_relay,
            notifications_enabled: full.notifications_enabled,
            tray_flash_enabled: full.tray_flash_enabled,
            cross_device_flow_enabled: full.service.cross_device_flow_enabled,
            notification_relay_enabled: full.service.notification_relay_enabled,
            mirror_relay_enabled: full.service.mirror_relay_enabled,
            spoof_as_pad: full.spoof_as_pad,
            history_persistence_enabled: full.history_persistence_enabled,
            history_ttl_seconds: i32::try_from(full.history_ttl_seconds)
                .unwrap_or(crate::host::config::DEFAULT_TTL_SECONDS as i32),
            autostart_enabled: full.autostart_enabled,
            clipboard_sync_enabled: full.clipboard_sync_enabled,
            mishare_save_dir: full.mishare_save_dir,
            account_user_id: String::new(),
            account_nickname: String::new(),
            account_avatar_path: None,
            ringfind_active: full.ringfind_active,
            ringfind_operations: full.ringfind_operations,
            ringfind_status_event_id: full.ringfind_status_event_id,
            ringfind_status_message: full.ringfind_status_message.filter(|s| !s.is_empty()),
            mirror_active: full.mirror_active,
            mirror_operation_states: full.mirror_operation_states,
            mirror_device: full.mirror_device.filter(|s| !s.is_empty()),
            mirror_devices: full
                .mirror_devices
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            mirror_video_frames: full.mirror_stats.as_ref().map_or(0, |s| s.video_frames),
            mirror_device_frames,
            mirror_audio_enabled: full.mirror_stats.as_ref().is_none_or(|s| s.audio_enabled),
            mirror_device_audio,
            hotspot_devices: full
                .hotspot_devices
                .iter()
                .map(HotspotDeviceView::from_device_state)
                .collect(),
            recent_apps: full
                .recent_apps
                .iter()
                .map(RecentAppView::from_snapshot_item)
                .collect(),
            ble: BleView::from_typed_snapshot(&full.service),
            p2p: P2pView::from_typed_snapshot(&full.service.p2p),
        };

        if snap.logged_in {
            let uid = full.account_user_name.trim();
            if !uid.is_empty() && uid != "未登录" {
                let (nick, avatar) = self.profile.get(uid);
                snap.account_user_id = uid.to_owned();
                snap.account_nickname = nick;
                snap.account_avatar_path = avatar;
            }
        }
        snap
    }

    /// 独立刷新资料缓存，快照读取本身不触发网络请求或服务启动。
    pub(crate) fn refresh_account_profile(&self) {
        if let Some(credential) = self.runtime.current_credential() {
            let runtime = std::sync::Arc::downgrade(&self.runtime);
            self.profile
                .request(self.runtime.config.data_dir.clone(), credential.user_id, move || {
                    if let Some(runtime) = runtime.upgrade() {
                        runtime.notify_ui_changed();
                    }
                });
        } else {
            self.profile.clear();
        }
    }

    pub fn set_clipboard_sync_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_clipboard_sync_enabled(enabled)
    }

    pub fn set_mishare_save_dir(&self, path: &Path) -> anyhow::Result<()> {
        self.active_runtime()?.set_mishare_save_dir(path)
    }

    /// 触发局域网/蓝牙设备发现主动刷新。
    pub fn refresh_devices(&self) -> anyhow::Result<()> {
        self.active_runtime()?.request_ble_refresh();
        Ok(())
    }

    /// 写入纯文本到本机及对端剪贴板。
    pub fn write_clipboard_text(&self, text: &str) -> anyhow::Result<()> {
        self.active_runtime()?.write_clipboard_text(text)
    }

    /// 将本地缓存文件修改写回远端手机文档。
    pub fn remote_file_writeback(&self, remote_url: &str, local_path: &str) -> anyhow::Result<()> {
        self.active_runtime()?
            .remote_file_writeback(remote_url, Path::new(local_path))?;
        Ok(())
    }

    /// 获取强类型的 MiShare 文件传输列表（供独立确认窗口实时轮询进度）。
    pub fn list_mishare_transfers(&self) -> Vec<MiShareTransferView> {
        self.runtime
            .file_transfer
            .list_transfers()
            .iter()
            .map(MiShareTransferView::from_transfer_progress)
            .collect()
    }

    /// 解析当前生效的 MiShare 接收保存目录。
    pub fn resolve_mishare_save_dir(&self) -> PathBuf {
        self.runtime
            .mishare_save_dir()
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_mishare_save_dir)
    }

    /// 返回默认的 MiShare 接收保存目录（用于无运行时客户端句柄时的兜底）。
    pub fn default_mishare_save_dir() -> PathBuf {
        crate::host::config::default_system_download_dir()
    }

    /// 在系统文件管理器或默认应用中打开本地路径。
    pub fn open_local_path(path: &Path) -> anyhow::Result<()> {
        Ok(crate::host::file_manager::open_path(path)?)
    }

    /// 使用系统默认浏览器打开外部链接。
    pub fn open_external_url(url: &str) {
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(url).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .spawn();
        }
    }

    pub fn clear_mishare_transfers(&self) -> anyhow::Result<()> {
        self.active_runtime()?.clear_mishare_transfers()
    }

    /// 取消一条进行中（或等待对端确认）的互传任务。
    pub fn cancel_mishare_transfer(&self, transfer_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.cancel_mishare_transfer(transfer_id)
    }

    /// 删除一条已完成/失败的互传记录。
    pub fn remove_mishare_transfer(&self, transfer_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.remove_mishare_transfer(transfer_id)
    }

    /// 修改本机对外显示的名称，并持久化到后台配置。
    pub fn set_device_name(&self, device_name: &str) -> anyhow::Result<()> {
        self.active_runtime()?.set_device_name(device_name)
    }

    /// 切换跨设备流转总开关。
    pub fn set_cross_device_flow_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?
            .set_cross_device_flow_enabled(enabled)
    }

    /// 切换跨设备通知流转分项开关。
    pub fn set_notification_relay_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?
            .set_notification_relay_enabled(enabled)
    }

    /// 切换投屏与应用流转分项开关。
    pub fn set_mirror_relay_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_mirror_relay_enabled(enabled)
    }

    /// 切换本机向手机上报的设备类型（`true` = 平板 Pad `2`，`false` = 电脑 PC `4`）。
    pub fn set_spoof_as_pad(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_spoof_as_pad(enabled)
    }
    pub fn delete_notification(&self, id: i64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.active_runtime()?.delete_notification(id)?,
            "通知已不存在或无法删除"
        );
        Ok(())
    }

    pub fn clear_notifications(&self) -> anyhow::Result<()> {
        self.active_runtime()?.clear_notifications()
    }
    pub fn start_ringfind(&self, device_id: &str, device_name: &str) -> anyhow::Result<()> {
        self.active_runtime()?.start_ringfind(
            crate::paths::platform_name(),
            device_name,
            device_id,
        )?;
        Ok(())
    }

    pub fn stop_ringfind(&self, device_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.stop_ringfind(device_id);
        Ok(())
    }

    pub fn start_mirror_cast(&self, device_id: &str, ip: Option<&str>) -> anyhow::Result<()> {
        self.active_runtime()?
            .open_mirror_screen(device_id, ip.unwrap_or(""))?;
        Ok(())
    }

    pub fn stop_mirror_cast(&self) -> anyhow::Result<()> {
        self.active_runtime()?.stop_mirror_screen("", "");
        Ok(())
    }

    /// 停止指定设备的镜像投屏会话，不影响其他正在投屏的设备。
    pub fn stop_mirror_cast_for_device(
        &self,
        device_id: &str,
        ip: Option<&str>,
    ) -> anyhow::Result<()> {
        self.active_runtime()?
            .stop_mirror_screen(device_id, ip.unwrap_or(""));
        Ok(())
    }

    pub fn send_mirror_command(
        &self,
        device_id: &str,
        command: super::MirrorNavigation,
    ) -> anyhow::Result<()> {
        let command = command.wire_command();
        let runtime = self.active_runtime()?;
        runtime.inject_mirror_command(device_id, command, true, 0);
        runtime.inject_mirror_command(device_id, command, false, 0);
        Ok(())
    }

    pub fn request_mirror_idr(&self, device_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.request_mirror_idr(device_id)?;
        Ok(())
    }

    /// 切换指定设备的镜像投屏声音输出端（`audio_to_pc = true` 为电脑发声，`false` 为手机发声）。
    pub fn set_mirror_audio_routing(
        &self,
        device_id: &str,
        ip: Option<&str>,
        audio_to_pc: bool,
    ) -> anyhow::Result<bool> {
        Ok(self
            .active_runtime()?
            .set_mirror_audio_routing(device_id, ip.unwrap_or(""), Some(audio_to_pc), false)
            .0)
    }

    /// 请求查询手机最近任务列表（`mirror.query_recent_apps`）。
    pub fn query_recent_apps(&self, device_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.query_recent_apps(device_id)?;
        Ok(())
    }

    /// 请求在桌面独立投屏窗口中打开指定手机应用（`mirror.open_recent_app`）。
    pub fn open_recent_app(&self, device_id: &str, package_name: &str) -> anyhow::Result<()> {
        self.active_runtime()?
            .open_recent_app(device_id, 1, package_name)?;
        Ok(())
    }

    /// 请求开启手机个人热点（`hotspot.start`）。
    pub fn start_hotspot(&self, device_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.start_hotspot(device_id, 0, 0)?;
        Ok(())
    }

    /// 请求关闭手机个人热点（`hotspot.stop`）。
    pub fn stop_hotspot(&self, device_id: &str) -> anyhow::Result<()> {
        self.active_runtime()?.stop_hotspot(device_id);
        Ok(())
    }
    pub fn copy_item(&self, item: &ClipboardItemView) -> anyhow::Result<()> {
        if item.is_image_or_file_write(self)? {
            return Ok(());
        }
        self.write_clipboard_text(&item.content)
    }

    pub fn toggle_favorite(&self, id: i64) -> anyhow::Result<()> {
        self.active_runtime()?
            .toggle_clipboard_favorite(id)
            .map(|_| ())
    }

    pub fn delete_record(&self, id: i64) -> anyhow::Result<()> {
        self.active_runtime()?.delete_clipboard_history_record(id)
    }

    pub fn clear_history(&self) -> anyhow::Result<()> {
        self.active_runtime()?.clear_clipboard_history().map(|_| ())
    }

    pub fn set_history_persistence(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?
            .set_clipboard_history_persistence(enabled)
    }

    pub fn set_history_ttl(&self, seconds: i32) -> anyhow::Result<()> {
        self.active_runtime()?.set_clipboard_history_ttl(seconds)
    }

    pub fn set_notifications(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_notifications_enabled(enabled)
    }

    pub fn set_tray_flash(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_tray_flash_enabled(enabled)
    }

    pub fn set_autostart(&self, enabled: bool) -> anyhow::Result<()> {
        self.active_runtime()?.set_autostart_enabled(enabled)
    }

    pub fn send_mishare_files(
        &self,
        paths: &[PathBuf],
        target_device_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        anyhow::ensure!(
            paths.iter().all(|path| path.to_str().is_some()),
            "文件路径不是有效 UTF-8"
        );
        let result = self
            .active_runtime()?
            .send_mishare_files(paths, target_device_id.unwrap_or(""))?;
        Ok(result.transfer_ids.len())
    }

    pub fn logout(&self) -> anyhow::Result<()> {
        self.active_runtime()?.logout_account()
    }

    pub fn store_credential(&self, cred: &XiaomiLoginCredential) -> anyhow::Result<()> {
        let runtime = self.active_runtime()?;
        runtime.install_credential(
            interconnect_core::sdk::identity_provider::ServiceToken {
                sid: crate::runtime::sync_state::XIAOMI_ACCOUNT_SID.into(),
                user_id: cred.user_id.clone(),
                service_token: cred.service_token.clone(),
                c_user_id: cred.c_user_id.clone(),
                ssecurity: cred.ssecurity.clone(),
                pass_token: (!cred.pass_token.is_empty()).then(|| cred.pass_token.clone()),
                user_name: Some(cred.user_id.clone()),
            },
            true,
        )?;
        if self.runtime.cross_device_flow_enabled() {
            if let Err(error) = runtime.start_unified_service() {
                runtime.set_last_error(format!("启动互联服务失败：{error}"));
            }
        }
        Ok(())
    }

    pub fn shutdown_service(&self) -> anyhow::Result<()> {
        self.runtime.shutdown_daemon_runtime();
        Ok(())
    }

    /// 捕获 UI 发起操作时的账号身份，后台任务不得临时换用另一个账号的凭证。
    pub fn cloud_session(&self, user_id: &str) -> Self {
        let mut bound = self.clone();
        bound.cloud_scope = Some((
            self.runtime.account_session_generation(),
            user_id.to_owned(),
        ));
        bound
    }

    /// 凭证重新签发即使账号 UID 不变，也使旧的云业务请求失效。
    pub(crate) fn account_session_generation(&self) -> u64 {
        self.runtime.account_session_generation()
    }

    pub fn cloud_session_is_current(&self) -> bool {
        self.cloud_scope.as_ref().is_some_and(|(generation, uid)| {
            *generation == self.runtime.account_session_generation()
                && self
                    .runtime
                    .current_credential()
                    .is_some_and(|cred| &cred.user_id == uid)
        })
    }

    pub fn micloud_client(&self) -> anyhow::Result<super::micloud::MiCloudAccountClient> {
        anyhow::ensure!(
            self.cloud_session_is_current(),
            "小米账号已变化，请重新打开云服务"
        );
        let cred = self
            .runtime
            .current_credential()
            .ok_or_else(|| anyhow::anyhow!("尚未登录小米账号"))?;
        anyhow::ensure!(
            self.cloud_scope
                .as_ref()
                .is_some_and(|(_, uid)| uid == &cred.user_id),
            "小米账号已变化"
        );
        let pass_token = cred
            .pass_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("当前登录凭证不含 passToken，请退出后重新登录一次以启用小米云服务")
            })?;
        let runtime = std::sync::Arc::downgrade(&self.runtime);
        let user_id = cred.user_id.clone();
        let generation = self.runtime.account_session_generation();
        Ok(super::micloud::MiCloudAccountClient::new(
            cred.user_id,
            pass_token,
            cred.c_user_id,
            self.runtime.config.data_dir.clone(),
        )
        .with_cache_gate(std::sync::Arc::new(move |write| {
            runtime.upgrade().is_some_and(|rt| {
                rt.with_account_cache_write_for_generation(&user_id, generation, write)
            })
        })))
    }

    pub fn run_micloud_blocking<T, F, Fut>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(super::micloud::MiCloudAccountClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let mc = self.micloud_client()?;
        let result = crate::host::async_rt::block_on_borrowed(f(mc));
        anyhow::ensure!(
            self.cloud_session_is_current(),
            "小米账号已变化，已忽略旧请求结果"
        );
        result
    }

    pub fn remote_file_status(
        &self,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteDeviceFileState>> {
        Ok(self.active_runtime()?.remote_file_status())
    }

    pub fn remote_file_connect(
        &self,
        device_id: &str,
    ) -> anyhow::Result<(
        String,
        Vec<crate::services::remote_file::RemoteDeviceFileState>,
    )> {
        Ok(self.active_runtime()?.remote_file_connect(device_id)?)
    }

    pub fn remote_file_list(
        &self,
        device_id: &str,
        path: &str,
    ) -> anyhow::Result<(String, Vec<crate::services::remote_file::RemoteFileEntry>)> {
        Ok(self.active_runtime()?.remote_file_list(device_id, path)?)
    }

    pub fn remote_file_category(
        &self,
        device_id: &str,
        category: crate::services::remote_file::RemoteFileCategory,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteFileEntry>> {
        Ok(self
            .active_runtime()?
            .remote_file_category(device_id, category))
    }

    pub fn remote_file_search(
        &self,
        device_id: &str,
        query: &str,
    ) -> anyhow::Result<Vec<crate::services::remote_file::RemoteFileEntry>> {
        Ok(self.active_runtime()?.remote_file_search(device_id, query))
    }

    pub fn remote_file_mkdir(&self, device_id: &str, path: &str) -> anyhow::Result<()> {
        self.active_runtime()?.remote_file_mkdir(device_id, path)?;
        Ok(())
    }

    pub fn remote_file_delete(
        &self,
        device_id: &str,
        path: &str,
        is_dir: bool,
    ) -> anyhow::Result<()> {
        self.active_runtime()?
            .remote_file_delete(device_id, path, is_dir)?;
        Ok(())
    }

    pub fn remote_file_rename(
        &self,
        device_id: &str,
        src_path: &str,
        dst_path: &str,
    ) -> anyhow::Result<()> {
        self.active_runtime()?
            .remote_file_rename(device_id, src_path, dst_path)?;
        Ok(())
    }

    pub fn remote_file_download(
        &self,
        device_id: &str,
        remote_path: &str,
        dest_dir: Option<&Path>,
    ) -> anyhow::Result<PathBuf> {
        Ok(self
            .active_runtime()?
            .remote_file_download(device_id, remote_path, dest_dir)?)
    }

    pub fn remote_file_upload(
        &self,
        device_id: &str,
        local_path: &Path,
        remote_dir: &str,
    ) -> anyhow::Result<String> {
        Ok(self
            .active_runtime()?
            .remote_file_upload(device_id, local_path, remote_dir)?)
    }

    pub fn remote_file_mount_open(&self, device_id: &str) -> anyhow::Result<String> {
        Ok(self.active_runtime()?.remote_file_mount_open(device_id)?)
    }
}

impl ClipboardItemView {
    pub(super) fn is_image_or_file_write(&self, client: &DaemonClient) -> anyhow::Result<bool> {
        if self.is_image() {
            client
                .active_runtime()?
                .copy_clipboard_history_image(&self.content)?;
            return Ok(true);
        }
        if self.is_file() {
            client
                .active_runtime()?
                .copy_clipboard_history_file(&self.content)?;
            return Ok(true);
        }
        Ok(false)
    }
}
