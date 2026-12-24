use super::{client::SettingsApi, AppClient, AppResult, SettingsState};
use crate::ipc::protocol::{BoolSettingKey, RpcRequest, RpcResponse};
use std::path::PathBuf;

pub(crate) const RETENTION_OPTIONS: &[(i32, &str)] = &[
    (3600, "1 小时"),
    (43200, "12 小时"),
    (86400, "24 小时"),
    (604800, "7 天"),
    (2592000, "30 天"),
];

macro_rules! bool_setters {
    ($($name:ident => ($key:ident, $command:ident)),+ $(,)?) => {
        $(pub(crate) async fn $name(&self, value: bool) -> AppResult<()> {
            if let Some(ipc) = self.0.ipc_client() {
                return match ipc
                    .request_async(RpcRequest::SettingsSetBool {
                        key: BoolSettingKey::$key,
                        value,
                    })
                    .await?
                {
                    RpcResponse::Unit => Ok(()),
                    _ => Err(AppClient::unexpected_ipc_response()),
                };
            }
            self.0.run(move |rt| Ok(rt.$command(value)?)).await
        })+
    };
}

impl SettingsApi<'_> {
    pub(crate) fn snapshot(&self) -> SettingsState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::SettingsSnapshot) {
                Ok(RpcResponse::SettingsState(state)) => state,
                _ => SettingsState {
                    device_name: crate::paths::platform_name().into(),
                    notifications_enabled: true,
                    tray_flash_enabled: true,
                    cross_device_flow_enabled: true,
                    notification_relay_enabled: true,
                    mirror_relay_enabled: true,
                    spoof_as_pad: false,
                    history_persistence_enabled: true,
                    history_ttl_seconds: ipc.history_ttl_seconds(),
                    autostart_enabled: false,
                    clipboard_sync_enabled: true,
                    mishare_save_dir: ipc.mishare_save_dir().to_string_lossy().into_owned(),
                },
            };
        }
        let rt = self
            .0
            .runtime()
            .expect("SettingsApi::snapshot 进程内路径缺少 Runtime");
        let name = rt.device_name();
        SettingsState {
            device_name: if name.is_empty() {
                crate::paths::platform_name().into()
            } else {
                name
            },
            notifications_enabled: rt.notifications_enabled(),
            tray_flash_enabled: rt.tray_flash_enabled(),
            cross_device_flow_enabled: rt.cross_device_flow_enabled(),
            notification_relay_enabled: rt.notification_relay_enabled(),
            mirror_relay_enabled: rt.mirror_relay_enabled(),
            spoof_as_pad: rt.spoof_as_pad(),
            history_persistence_enabled: rt.history_persistence_enabled(),
            history_ttl_seconds: rt.get_history_ttl_seconds(),
            autostart_enabled: crate::host::autostart::is_enabled().unwrap_or(false),
            clipboard_sync_enabled: rt.clipboard_sync_enabled(),
            mishare_save_dir: rt.mishare_save_dir().unwrap_or_else(|| {
                rt.file_transfer
                    .download_dir()
                    .to_string_lossy()
                    .into_owned()
            }),
        }
    }

    bool_setters! {
        set_notifications => (Notifications, set_notifications_enabled),
        set_tray_flash => (TrayFlash, set_tray_flash_enabled),
        set_cross_device_flow_enabled => (CrossDeviceFlow, set_cross_device_flow_enabled),
        set_notification_relay_enabled => (NotificationRelay, set_notification_relay_enabled),
        set_mirror_relay_enabled => (MirrorRelay, set_mirror_relay_enabled),
        set_spoof_as_pad => (SpoofAsPad, set_spoof_as_pad),
        set_history_persistence => (HistoryPersistence, set_clipboard_history_persistence),
        set_autostart => (Autostart, set_autostart_enabled),
        set_clipboard_sync_enabled => (ClipboardSync, set_clipboard_sync_enabled),
    }

    pub(crate) async fn set_history_ttl(&self, value: i32) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::SettingsSetHistoryTtl { seconds: value })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.set_clipboard_history_ttl(value)?))
            .await
    }

    pub(crate) async fn set_device_name(&self, name: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::SettingsSetDeviceName { name })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0.run(move |rt| Ok(rt.set_device_name(&name)?)).await
    }

    pub(crate) async fn set_mishare_save_dir(&self, path: PathBuf) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::SettingsSetMishareSaveDir { path })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| Ok(rt.set_mishare_save_dir(&path)?))
            .await
    }
}
