use super::{client::SettingsApi, AppResult, SettingsState};
use super::{
    AppError, DeviceJoinCode, DeviceMode, NetworkAdvancedSettings, NotificationCategory,
    NotificationPreferences, TransferPreferences, WifiDirectMode,
};
use crate::ipc::protocol::{settings_rpc, BoolSettingKey};
use std::path::PathBuf;

/// 剪贴板历史保留时长可选秒数列表（文案经 `retention_label` 按当前语言动态派生）。
pub(crate) const RETENTION_SECONDS: &[i32] = &[3600, 43200, 86400, 604800, 2592000];

/// 返回保留时长秒数对应的双语展示标签。
pub(crate) fn retention_label(seconds: i32) -> &'static str {
    crate::i18n::common::retention_label(seconds)
}

macro_rules! bool_setters {
    ($($name:ident => ($key:ident, $command:ident)),+ $(,)?) => {
        $(pub(crate) async fn $name(&self, value: bool) -> AppResult<()> {
            if let Some(ipc) = self.0.ipc_client() {
                return ipc
                    .call_async(settings_rpc::SetBool {
                        key: BoolSettingKey::$key,
                        value,
                    })
                    .await;
            }
            self.0.run(move |rt| Ok(rt.$command(value)?)).await
        })+
    };
}

fn lan_receiver_error(error: anyhow::Error, fallback: &'static str) -> AppError {
    match error.downcast_ref::<crate::runtime::CommandError>() {
        Some(command) => AppError::from_code(command.code),
        None => AppError::Internal(fallback.into()),
    }
}

impl SettingsApi<'_> {
    pub(crate) fn snapshot(&self) -> SettingsState {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_blocking(settings_rpc::Snapshot)
                .unwrap_or_else(|_| SettingsState {
                    device_profile: Default::default(),
                    device_name: crate::paths::platform_name().into(),
                    notification_preferences: NotificationPreferences::DISABLED,
                    tray_flash_enabled: true,
                    cross_device_flow_enabled: true,
                    notification_relay_enabled: true,
                    mirror_relay_enabled: true,
                    spoof_as_pad: false,
                    history_persistence_enabled: true,
                    history_ttl_seconds: ipc.history_ttl_seconds(),
                    autostart_enabled: false,
                    windows_context_menu_enabled: false,
                    windows_sendto_enabled: false,
                    clipboard_sync_enabled: true,
                    mishare_save_dir: ipc.mishare_save_dir().to_string_lossy().into_owned(),
                    language: ipc.language(),
                });
        }
        let rt = self
            .0
            .runtime()
            .expect("SettingsApi::snapshot 进程内路径缺少 Runtime");
        let name = rt.device_name();
        SettingsState {
            device_profile: rt.device_profile_state(),
            device_name: if name.is_empty() {
                crate::paths::platform_name().into()
            } else {
                name
            },
            notification_preferences: rt.notification_preferences(),
            tray_flash_enabled: rt.tray_flash_enabled(),
            cross_device_flow_enabled: rt.cross_device_flow_enabled(),
            notification_relay_enabled: rt.notification_relay_enabled(),
            mirror_relay_enabled: rt.mirror_relay_enabled(),
            spoof_as_pad: rt.spoof_as_pad(),
            history_persistence_enabled: rt.history_persistence_enabled(),
            history_ttl_seconds: rt.get_history_ttl_seconds(),
            autostart_enabled: crate::host::autostart::is_enabled().unwrap_or(false),
            windows_context_menu_enabled:
                crate::host::windows_context_menu::is_context_menu_enabled().unwrap_or(false),
            windows_sendto_enabled: crate::host::windows_context_menu::is_sendto_enabled()
                .unwrap_or(false),
            clipboard_sync_enabled: rt.clipboard_sync_enabled(),
            mishare_save_dir: rt.mishare_save_dir().unwrap_or_else(|| {
                rt.file_transfer
                    .download_dir()
                    .to_string_lossy()
                    .into_owned()
            }),
            language: rt.language(),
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
        set_windows_context_menu => (WindowsContextMenu, set_windows_context_menu_enabled),
        set_windows_sendto => (WindowsSendTo, set_windows_sendto_enabled),
        set_clipboard_sync_enabled => (ClipboardSync, set_clipboard_sync_enabled),
    }

    /// 只提交用户点击的分类，总开关关闭期间也可独立保存偏好。
    pub(crate) async fn set_notification_category(
        &self,
        category: NotificationCategory,
        enabled: bool,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetBool {
                    key: BoolSettingKey::NotificationCategory(category),
                    value: enabled,
                })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_notification_category(category, enabled)?))
            .await
    }

    /// 必须由用户单独确认。没有凭据时选中身份、保存偏好或展示二维码都不会调用此操作。
    pub(crate) async fn enrol_new_macbook(&self, account_generation: u64) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::EnrolNewMacbook { account_generation })
                .await;
        }
        let runtime = self.0.active_runtime()?.clone();
        crate::host::async_rt::spawn(async move {
            let _permit = crate::host::slow_io::acquire_slow_permit(
                crate::host::slow_io::SlowSubsystem::CloudHttp,
            )
            .await;
            runtime.enrol_new_macbook(account_generation).await
        }).await.map_err(|_| AppError::Cancelled)?
            .map_err(|_| AppError::Internal("macbook_enrolment_failed".into()))
    }

    /// 单独申请其他电脑身份，用户稍后可手动切换。申请不改变双身份接收偏好。
    pub(crate) async fn enrol_other_pc(&self, account_generation: u64) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::EnrolOtherPc { account_generation }).await;
        }
        let runtime = self.0.active_runtime()?.clone();
        crate::host::async_rt::spawn(async move {
            let _permit = crate::host::slow_io::acquire_slow_permit(
                crate::host::slow_io::SlowSubsystem::CloudHttp,
            ).await;
            runtime.enrol_other_pc(account_generation).await
        }).await.map_err(|_| AppError::Cancelled)?
            .map_err(|_| AppError::Internal("other_pc_enrolment_failed".into()))
    }

    /// 用户单独确认后申请接收证书并启用。切换开关无权申请证书。
    pub(crate) async fn enrol_lan_receiver(&self, account_generation: u64) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::EnrolLanReceiver { account_generation }).await;
        }
        let runtime = self.0.active_runtime()?.clone();
        crate::host::async_rt::spawn(async move {
            let _permit = crate::host::slow_io::acquire_slow_permit(
                crate::host::slow_io::SlowSubsystem::CloudHttp,
            )
            .await;
            runtime.enrol_lan_receiver(account_generation).await
        }).await.map_err(|_| AppError::Cancelled)?
            .map_err(|error| lan_receiver_error(error, "lan_receiver_enrolment_failed"))
    }

    pub(crate) async fn set_lan_receiver(&self, account_generation: u64, enabled: bool) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::SetLanReceiver { account_generation, enabled }).await;
        }
        self.0.run(move |rt| rt.set_lan_receiver(account_generation, enabled)
            .map_err(|error| lan_receiver_error(error, "lan_receiver_update_failed"))).await
    }

    pub(crate) async fn device_join_code(&self) -> AppResult<DeviceJoinCode> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::DeviceJoinCode).await;
        }
        self.0.run(|rt| rt.device_join_code()
            .map_err(|_| AppError::Internal("join_code_unavailable".into()))).await
    }

    pub(crate) async fn is_join_code_current(&self, scope: [u8; 32]) -> AppResult<bool> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::CheckJoinCode { scope }).await;
        }
        self.0.run(move |rt| Ok(rt.is_join_code_current(scope))).await
    }

    /// 一次提交当前账号、当前主身份的完整业务分配。清除后恢复旧接收开关。
    pub(crate) async fn set_identity_plan(
        &self, account_generation: u64, primary: DeviceMode, plan: Option<super::IdentityPlan>,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::SetIdentityPlan { account_generation, primary, plan }).await;
        }
        self.0.run(move |rt| rt.set_identity_plan(account_generation, primary, plan)
            .map_err(|error| AppError::from_code_with_message("identity_precondition_failed", error.to_string()))).await
    }

    /// 仅切换已有凭据，失败时保留原身份。
    pub(crate) async fn set_device_mode(&self, mode: DeviceMode) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::SetDeviceMode { mode }).await;
        }
        self.0.run(move |rt| {
            rt.set_device_mode(mode).map_err(|err| {
                if let Some(command) = err.downcast_ref::<crate::runtime::CommandError>() {
                    return AppError::from_code_with_message(command.code, command.message.clone());
                }
                let state = rt.device_profile_state();
                if state.macbook_credentials == super::IdentityCredentials::SignedOut {
                    AppError::NotLoggedIn
                } else if mode == DeviceMode::MacBook {
                    AppError::Internal("macbook_switch_failed".into())
                } else {
                    AppError::Internal("identity_switch_failed".into())
                }
            })
        }).await
    }

    pub(crate) async fn set_transfer_preferences(
        &self, mode: DeviceMode, preferences: TransferPreferences,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetTransferPreferences { mode, preferences })
                .await;
        }
        self.0.run(move |rt| Ok(rt.set_transfer_preferences(mode, preferences)?)).await
    }

    /// 设置指定设备身份下的核心网络与 Wi-Fi Direct 连接模式（单一事实源）。
    pub(crate) async fn set_wifi_direct_mode(
        &self,
        mode: DeviceMode,
        direct_mode: WifiDirectMode,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetWifiDirectMode { mode, direct_mode })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_wifi_direct_mode(mode, direct_mode)?))
            .await
    }

    /// 设置指定设备身份下与连接模式正交的高级网络体验调节项。
    pub(crate) async fn set_network_advanced_settings(
        &self,
        mode: DeviceMode,
        advanced: NetworkAdvancedSettings,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetNetworkAdvanced { mode, advanced })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_network_advanced_settings(mode, advanced)?))
            .await
    }

    pub(crate) async fn set_history_ttl(&self, value: i32) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetHistoryTtl { seconds: value })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_clipboard_history_ttl(value)?))
            .await
    }

    pub(crate) async fn set_device_name(&self, name: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::SetDeviceName { name }).await;
        }
        self.0.run(move |rt| Ok(rt.set_device_name(&name)?)).await
    }

    pub(crate) async fn set_mishare_save_dir(&self, path: PathBuf) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc
                .call_async(settings_rpc::SetMishareSaveDir { path })
                .await;
        }
        self.0
            .run(move |rt| Ok(rt.set_mishare_save_dir(&path)?))
            .await
    }

    pub(crate) async fn set_language(
        &self,
        language: crate::i18n::LanguagePreference,
    ) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return ipc.call_async(settings_rpc::SetLanguage { language }).await;
        }
        self.0.run(move |rt| Ok(rt.set_language(language)?)).await
    }
}
