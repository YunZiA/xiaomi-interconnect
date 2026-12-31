//! 设置领域 RPC 分发。

use crate::application_api::{AppClient, AppResult};
use crate::ipc::protocol::{BoolSettingKey, RpcResponse, SettingsRpc};

pub(super) async fn handle(client: AppClient, req: SettingsRpc) -> AppResult<RpcResponse> {
    match req {
        SettingsRpc::Snapshot => Ok(RpcResponse::SettingsState(client.settings().snapshot())),
        SettingsRpc::EnrolNewMacbook { account_generation } => {
            client
                .settings()
                .enrol_new_macbook(account_generation)
                .await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::EnrolOtherPc { account_generation } => {
            client.settings().enrol_other_pc(account_generation).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::EnrolLanReceiver { account_generation } => {
            client.settings().enrol_lan_receiver(account_generation).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetLanReceiver { account_generation, enabled } => {
            client.settings().set_lan_receiver(account_generation, enabled).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::DeviceJoinCode => Ok(RpcResponse::DeviceJoinCode(
            client.settings().device_join_code().await?,
        )),
        SettingsRpc::CheckJoinCode { scope } => Ok(RpcResponse::Bool(
            client.settings().is_join_code_current(scope).await?,
        )),
        SettingsRpc::SetIdentityPlan { account_generation, primary, plan } => {
            client.settings().set_identity_plan(account_generation, primary, plan).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetDeviceMode { mode } => {
            client.settings().set_device_mode(mode).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetTransferPreferences { mode, preferences } => {
            client
                .settings()
                .set_transfer_preferences(mode, preferences)
                .await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetWifiDirectMode { mode, direct_mode } => {
            client
                .settings()
                .set_wifi_direct_mode(mode, direct_mode)
                .await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetNetworkAdvanced { mode, advanced } => {
            client
                .settings()
                .set_network_advanced_settings(mode, advanced)
                .await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetBool { key, value } => {
            let settings = client.settings();
            match key {
                BoolSettingKey::Notifications => settings.set_notifications(value).await?,
                BoolSettingKey::NotificationCategory(category) => {
                    settings.set_notification_category(category, value).await?
                }
                BoolSettingKey::TrayFlash => settings.set_tray_flash(value).await?,
                BoolSettingKey::CrossDeviceFlow => {
                    settings.set_cross_device_flow_enabled(value).await?
                }
                BoolSettingKey::NotificationRelay => {
                    settings.set_notification_relay_enabled(value).await?
                }
                BoolSettingKey::MirrorRelay => settings.set_mirror_relay_enabled(value).await?,
                BoolSettingKey::SpoofAsPad => settings.set_spoof_as_pad(value).await?,
                BoolSettingKey::HistoryPersistence => {
                    settings.set_history_persistence(value).await?
                }
                BoolSettingKey::Autostart => settings.set_autostart(value).await?,
                BoolSettingKey::WindowsContextMenu => {
                    settings.set_windows_context_menu(value).await?
                }
                BoolSettingKey::WindowsSendTo => settings.set_windows_sendto(value).await?,
                BoolSettingKey::ClipboardSync => settings.set_clipboard_sync_enabled(value).await?,
            }
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetHistoryTtl { seconds } => {
            client.settings().set_history_ttl(seconds).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetDeviceName { name } => {
            client.settings().set_device_name(name).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetMishareSaveDir { path } => {
            client.settings().set_mishare_save_dir(path).await?;
            Ok(RpcResponse::Unit)
        }
        SettingsRpc::SetLanguage { language } => {
            client.settings().set_language(language).await?;
            Ok(RpcResponse::Unit)
        }
    }
}
