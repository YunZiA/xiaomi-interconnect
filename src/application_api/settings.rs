use super::{client::SettingsApi, AppResult, SettingsState};
use std::path::PathBuf;

pub(crate) const RETENTION_OPTIONS: &[(i32, &str)] = &[
    (3600, "1 小时"),
    (43200, "12 小时"),
    (86400, "24 小时"),
    (604800, "7 天"),
    (2592000, "30 天"),
];

macro_rules! setters {
    ($($name:ident($ty:ty) => $command:ident),+ $(,)?) => {
        $(pub(crate) async fn $name(&self, value: $ty) -> AppResult<()> {
            self.0.run(move |rt| Ok(rt.$command(value)?)).await
        })+
    };
}

impl SettingsApi<'_> {
    pub(crate) fn snapshot(&self) -> SettingsState {
        let rt = &self.0.runtime;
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

    setters! {
        set_notifications(bool) => set_notifications_enabled,
        set_tray_flash(bool) => set_tray_flash_enabled,
        set_cross_device_flow_enabled(bool) => set_cross_device_flow_enabled,
        set_notification_relay_enabled(bool) => set_notification_relay_enabled,
        set_mirror_relay_enabled(bool) => set_mirror_relay_enabled,
        set_spoof_as_pad(bool) => set_spoof_as_pad,
        set_history_persistence(bool) => set_clipboard_history_persistence,
        set_history_ttl(i32) => set_clipboard_history_ttl,
        set_autostart(bool) => set_autostart_enabled,
        set_clipboard_sync_enabled(bool) => set_clipboard_sync_enabled,
    }

    pub(crate) async fn set_device_name(&self, name: String) -> AppResult<()> {
        self.0.run(move |rt| Ok(rt.set_device_name(&name)?)).await
    }

    pub(crate) async fn set_mishare_save_dir(&self, path: PathBuf) -> AppResult<()> {
        self.0
            .run(move |rt| Ok(rt.set_mishare_save_dir(&path)?))
            .await
    }
}
