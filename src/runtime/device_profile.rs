//! 身份切换复用账号授权事务和服务生命周期锁。证书只读预检通过后才撤销当前运行代次。

use super::Runtime;
use crate::continuity::{
    identity::{bootstrap::BootstrapPaths, profile::LinuxDeviceProfile},
    sdk::host_adapter::{HostAdapter, HostSnapshot, LocalDeviceDescriptor},
};
use crate::host::device_profile::{
    derive_legacy_preferences, DeviceMode, DeviceProfileState, IdentityCredentials,
    NetworkAdvancedSettings, TransferPreferences, WifiDirectMode,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::Ordering}};

/// SDK 在实例根下保存 xiaomi 子目录。账号索引用完整摘要，避免路径注入和两字节发现哈希冲突。
pub(super) fn identity_root(root: &Path, mode: DeviceMode, uid: &str) -> PathBuf {
    match mode {
        DeviceMode::XiaomiPc | DeviceMode::XiaomiPad => root.to_owned(),
        DeviceMode::OtherPc => lan_receiver::root(root, uid),
        DeviceMode::MacBook => root.join("identities").join("macbook")
            .join(hex::encode(Sha256::digest(uid.as_bytes()))),
    }
}

pub(super) fn snapshot_root(root: &Path, snapshot: &HostSnapshot) -> Result<PathBuf> {
    let mode = DeviceMode::from_device_type(snapshot.local_device.device_type)
        .context("不支持的设备身份")?;
    let account = snapshot.account.as_ref().context("设备身份尚未绑定账号")?;
    Ok(identity_root(root, mode, &account.user_id))
}

impl Runtime {
    pub(crate) fn device_profile_state(&self) -> DeviceProfileState {
        let snapshot = self.sdk_host.snapshot();
        let mode = DeviceMode::from_device_type(snapshot.local_device.device_type).unwrap_or_default();
        let identity_ready = self.sdk_host.identity_enrolled();
        let assignment = self.sdk_host.assignment();
        let secondary_ready = self.secondary_engine().is_some();
        let lan_receiver = self.lan_receiver_state(snapshot.account.as_ref());
        let credentials = |target| match snapshot.account.as_ref() {
            None => IdentityCredentials::SignedOut,
            Some(_) if (mode == target && identity_ready)
                || (secondary_ready && assignment.and_then(|p| p.secondary) == Some(target)) => IdentityCredentials::Ready,
            Some(account) => {
                let root = identity_root(&self.config.data_dir, target, &account.user_id);
                let paths = BootstrapPaths::for_data_dir(&root);
                if !paths.profile.exists() && !paths.identity.exists() {
                    IdentityCredentials::Missing
                } else if mode == target || !paths.profile.is_file() || !paths.identity.is_file() {
                    IdentityCredentials::Invalid
                } else {
                    IdentityCredentials::Present
                }
            }
        };
        let (wifi_direct_mode, network_advanced) = self
            .settings
            .read()
            .map(|s| {
                let id_cfg = s.network_direct.get(mode);
                (id_cfg.wifi_direct_mode, id_cfg.network_advanced)
            })
            .unwrap_or_default();
        DeviceProfileState {
            mode,
            identity_revision: snapshot.identity_revision,
            identity_ready,
            identity_plan: assignment.unwrap_or_default(),
            custom_identities: assignment.is_some(),
            secondary_ready,
            pc_credentials: credentials(DeviceMode::XiaomiPc),
            macbook_credentials: credentials(DeviceMode::MacBook),
            other_pc_credentials: credentials(DeviceMode::OtherPc),
            lan_receiver,
            wifi_direct_mode,
            network_advanced,
            preferences: derive_legacy_preferences(wifi_direct_mode, network_advanced),
            confirm_network_switch: false,
        }
    }

    pub(crate) fn device_mode(&self) -> DeviceMode {
        DeviceMode::from_device_type(self.sdk_host.snapshot().local_device.device_type)
            .expect("宿主仅发布已知的设备身份")
    }

    pub(crate) fn local_application_id(&self) -> String {
        self.sdk_host.snapshot().local_device.device_id
    }

    /// 投屏、应用接续和 MiPlay 共用一个业务归属。切换时一起替换标识，清除旧身份的待发回包。
    pub(super) fn bind_mirror_identity(&self, local: &LocalDeviceDescriptor) {
        use crate::services::mirror::lyra_adv::crc16_miplay_id;
        let id = &local.device_id;
        let host = &self.plugin_host;
        host.handoff.replace_local_id(id);
        let mode = DeviceMode::from_device_type(local.device_type).unwrap_or(DeviceMode::XiaomiPc);
        host.mirror_cast.replace_local_identity(id, mode);
        host.mirror_cast.set_local_device_name(&local.device_name);
        host.miplay_signaling.replace_local_id(crc16_miplay_id(id));
    }

    /// 同步跨端解锁信任服务的账号、设备标识与密钥目录。
    pub(super) fn sync_trust_identity(&self, local: &LocalDeviceDescriptor, data_dir: PathBuf) {
        let account_uid = self
            .sdk_host
            .snapshot()
            .account
            .map(|account| account.user_id);
        self.plugin_host
            .trust_service
            .update_identity(account_uid, &local.device_id, data_dir);
    }

    /// 旧会话停止后同步业务层标识。电脑沿用安装时的业务 ID，远程文件和通知使用 Lyra 短标识。
    pub(super) fn replace_plugin_identity(&self) {
        use crate::continuity::networking::registry::OS_TYPE_PC;
        let local = self.sdk_host.snapshot().local_device;
        let host = &self.plugin_host;
        host.kv_sync.replace_local_id(&local.device_id);
        host.messenger.replace_local_id(&local.device_id);
        self.bind_mirror_identity(&local);
        self.sync_trust_identity(&local, self.identity_data_dir());
        host.remote_file.set_local_device_id(local.local_ble_short_id.to_string());
        host.set_notification_id(local.local_ble_short_id.to_string());
        host.hotspot.clear_runtime_state();
        let (os, market) = if local.device_type == DeviceMode::MacBook.device_type() {
            (i64::from(DeviceMode::MacBook.os_type()), "Apple")
        } else {
            (OS_TYPE_PC, "Xiaomi")
        };
        host.properties.set_system_profile(os, market, &local.model_name);
    }

    /// 读取当前生效身份的单源无线直连模式。
    pub(crate) fn wifi_direct_mode(&self) -> WifiDirectMode {
        self.settings
            .read()
            .map(|c| c.network_direct.wifi_direct_mode(c.device_mode))
            .unwrap_or(WifiDirectMode::LanOnly)
    }

    /// 读取当前生效身份的正交高级网络体验设置。
    pub(crate) fn network_advanced_settings(&self) -> NetworkAdvancedSettings {
        self.settings
            .read()
            .map(|c| c.network_direct.network_advanced(c.device_mode))
            .unwrap_or_default()
    }

    /// 兼容旧调用点：由单源网络设置单向派生 `TransferPreferences` 只读视图。
    pub(crate) fn transfer_preferences(&self) -> TransferPreferences {
        derive_legacy_preferences(self.wifi_direct_mode(), self.network_advanced_settings())
    }

    /// 无账号的独立身份不得回落小米电脑的认证缓存。
    pub(crate) fn identity_data_dir(&self) -> PathBuf {
        let snapshot = self.sdk_host.snapshot();
        if snapshot.account.is_none() && !DeviceMode::from_device_type(snapshot.local_device.device_type)
            .is_some_and(DeviceMode::is_independent) {
            return self.config.data_dir.clone();
        }
        snapshot_root(&self.config.data_dir, &snapshot)
            .unwrap_or_else(|_| self.config.data_dir.join("identities").join("inactive"))
    }

    pub(super) fn existing_profile(&self, mode: DeviceMode, uid: &str) -> Result<LinuxDeviceProfile> {
        let root = identity_root(&self.config.data_dir, mode, uid);
        let paths = BootstrapPaths::for_data_dir(&root);
        let (profile, _) = paths.load_bound_identity(uid, mode.certificate_type())
            .context(if mode == DeviceMode::MacBook {
                "当前账号没有可用的 MacBook 独立证书或档案，未申请新证书"
            } else if mode == DeviceMode::OtherPc {
                "当前账号没有可用的其他电脑证书或档案，未申请新证书"
            } else {
                "当前账号没有可用的小米电脑证书或档案"
            })?;
        if mode.is_independent() {
            let pc = BootstrapPaths::for_data_dir(&self.config.data_dir);
            if let Ok(old) = LinuxDeviceProfile::load(&pc.profile) {
                ensure!(profile.device_id_short_hex() != old.device_id_short_hex(),
                    "独立身份与小米电脑的发现标识冲突");
            }
        }
        Ok(profile)
    }

    pub(super) fn bind_profile(&self, profile: &LinuxDeviceProfile) -> Result<()> {
        self.sdk_host.bind_profile(profile)?;
        self.replace_plugin_identity();
        self.engine.notify_host_changed()?;
        Ok(())
    }

    pub(crate) fn set_device_mode(self: &Arc<Self>, next: DeviceMode) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        ensure!(!self.is_closed(), "互联服务已关闭");
        let old = self.device_mode();
        if old == next { return Ok(()); }
        let changes_store = old.certificate_type() != next.certificate_type();
        let account = self.sdk_host.snapshot().account;
        let (target, previous) = if changes_store && account.is_none() && !next.is_independent() {
            // 退出后仍允许选回兼容模式，登录时再由原账号流程恢复电脑档案。
            (None, None)
        } else if changes_store {
            let Some(account) = account.as_ref() else {
                return Err(super::CommandError::new(
                    "identity_precondition_failed",
                    "请先登录小米账号，再切换独立设备身份",
                )
                .into());
            };
            let uid = &account.user_id;
            if next == DeviceMode::MacBook {
                let root = identity_root(&self.config.data_dir, DeviceMode::MacBook, uid);
                let paths = BootstrapPaths::for_data_dir(&root);
                if !paths.profile.exists() && !paths.identity.exists() {
                    return Err(super::CommandError::new(
                        "macbook_credentials_missing",
                        "尚未申请 MacBook 独立证书，请先在下方申请独立证书后再切换",
                    )
                    .into());
                }
            }
            let target = self.existing_profile(next, uid).map_err(|err| {
                super::CommandError::new("identity_precondition_failed", err.to_string())
            })?;
            let previous = self.sdk_host.identity_enrolled().then(|| self.existing_profile(old, uid).ok()).flatten();
            (Some(target), previous)
        } else {
            (None, None)
        };
        let old_plan = self.sdk_host.assignment();
        let next_plan = account.as_ref().map(|a| self.load_assignment(next, &a.user_id)).transpose()?.flatten();
        // 平板与小米电脑共用证书，但业务可能刚从另一台电脑身份收回。
        let rebind = changes_store || old_plan.is_some() || next_plan.is_some();
        let _lifecycle = self.transport.lifecycle.lock()?;
        self.identities.stop_all()?;
        // 主身份与副身份都可能接管原局域网接收档案，须先等旧监听完全退出。
        self.lan_receiver.stop()?;
        if changes_store {
            self.account.bootstrap_epoch.invalidate();
        }
        self.stop_for_identity_change(rebind);
        let apply = |mode, profile: Option<&LinuxDeviceProfile>| -> Result<()> {
            self.sdk_host.set_assignment(if mode == next { next_plan } else { old_plan })?;
            self.update_config(|config| config.device_mode = mode)?;
            self.configure_transfer_channels()?;
            if changes_store {
                let Some(account) = account.as_ref() else {
                    self.sdk_host.replace_account(None)?;
                    self.replace_plugin_identity();
                    self.engine.notify_host_changed()?;
                    return Ok(());
                };
                self.sdk_host.replace_account(Some(&account.user_id))?;
                self.transport.client.mark_account_ready();
                *self.account.same_account_hash.lock()? = None;
                if let Some(profile) = profile {
                    self.bind_profile(profile)?;
                    self.write_account_cache_owner(&account.user_id)?;
                    *self.account.same_account_hash.lock()? = Some(account.account_hash);
                    self.transport.client.mark_identity_ready();
                } else {
                    self.replace_plugin_identity();
                    self.engine.notify_host_changed()?;
                }
                self.activate_notification_session(&account.user_id);
            } else if rebind {
                self.replace_plugin_identity();
                if let Some(account) = &account {
                    self.activate_notification_session(&account.user_id);
                }
            }
            if self.transport.service_requested.load(Ordering::Acquire) && self.cross_device_flow_enabled() {
                self.start_mdns_service()?;
            }
            Ok(())
        };
        if let Err(error) = apply(next, target.as_ref()) {
            self.stop_for_identity_change(rebind);
            if let Err(rollback) = apply(old, previous.as_ref()) {
                self.stop_xiaomi_inbound_service();
                self.set_last_error(format!("设备身份恢复失败：{rollback}"));
                anyhow::bail!("身份切换失败：{error}，恢复失败：{rollback}");
            }
            self.account_changed();
            return Err(error).context("身份切换失败，已恢复原身份");
        }
        self.account_changed();
        Ok(())
    }

    pub(super) fn stop_for_identity_change(self: &Arc<Self>, changes_store: bool) {
        self.stop_all_mirror_sessions();
        self.file_transfer.cancel_active_transfers();
        self.stop_xiaomi_inbound_service();
        self.transport.mishare_tcp_listener.teardown(|listener| listener.stop());
        if changes_store {
            #[cfg(target_os = "windows")]
            let _ = self.plugin_host.virtual_drive_manager.clear();
            self.plugin_host.remote_file.clear_account_state();
            self.plugin_host.ringfind.impl_handle().clear_remote();
            self.plugin_host.trust_service.clear_account_state();
            crate::services::notify_trans::mipush_cloud::deactivate_account_session(&self.plugin_host.notify_trans.cloud);
            self.plugin_host.notify_trans.clear_account_peers();
        }
    }

    pub(super) fn configure_transfer_channels(&self) -> Result<()> {
        self.file_transfer.set_device_mode(self.device_mode());
        self.plugin_host.registry.set_enabled(
            crate::services::trust_service::SERVICE,
            self.owns_business(crate::host::device_profile::Business::Mirror)
                && self.device_mode().supports_phone_unlock(),
        )?;
        let direct_mode = self.wifi_direct_mode();
        let advanced = self.network_advanced_settings();
        if direct_mode == WifiDirectMode::LanOnly {
            self.p2p_policy.revoke_active_p2p_sessions();
        }
        self.p2p_policy.rate_coordinator().set_settings(advanced);
        let prefer_lan_on_same_subnet =
            direct_mode == WifiDirectMode::LanOnly || advanced.prefer_lan_when_concurrent;
        crate::services::file_transfer::channel_adapter::configure_primary(
            &self.plugin_host.registry,
            self.device_mode(),
            self.pcmanager_lan_probe,
            self.owns_business(crate::host::device_profile::Business::Receive),
        )?;
        crate::services::mirror::channel_adapter::configure_wlan_profile(
            &self.plugin_host.registry,
            self.device_mode(),
            prefer_lan_on_same_subnet,
        )
    }

    /// 更新当前身份的单源无线直连模式，并实时同步业务线路配置与界面通知。
    pub(crate) fn set_wifi_direct_mode(
        &self,
        mode: DeviceMode,
        direct_mode: WifiDirectMode,
    ) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        ensure!(mode == self.device_mode(), "设备身份已切换，请刷新后再试");
        ensure!(mode != DeviceMode::OtherPc || direct_mode == WifiDirectMode::LanOnly,
            "其他电脑身份仅支持局域网");
        self.update_config(|c| c.network_direct.set_wifi_direct_mode(mode, direct_mode))?;
        self.configure_transfer_channels()
    }

    /// 更新当前身份的正交高级网络体验开关，并实时同步速率协调器与投屏局域网优先策略。
    pub(crate) fn set_network_advanced_settings(
        &self,
        mode: DeviceMode,
        advanced: NetworkAdvancedSettings,
    ) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        ensure!(mode == self.device_mode(), "设备身份已切换，请刷新后再试");
        self.update_config(|c| c.network_direct.set_network_advanced(mode, advanced))?;
        self.configure_transfer_channels()
    }

    /// 兼容 v1 偏好写入：内部无损映射至单源 `NetworkDirectSettings`，绝不保存双份状态。
    pub(crate) fn set_transfer_preferences(
        &self,
        mode: DeviceMode,
        preferences: TransferPreferences,
    ) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        ensure!(mode == self.device_mode(), "设备身份已切换，请刷新后再试");
        ensure!(mode != DeviceMode::OtherPc || !preferences.allow_cross_network,
            "其他电脑身份仅支持局域网");
        self.update_config(|c| c.network_direct.set_from_legacy_preferences(mode, preferences))?;
        self.configure_transfer_channels()
    }
}

#[cfg(test)]
mod tests;
mod enrolment;
pub(super) mod lan_receiver;
