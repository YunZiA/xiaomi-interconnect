//! 身份切换复用账号授权事务和服务生命周期锁。证书只读预检通过后才撤销当前运行代次。

use super::Runtime;
use crate::continuity::{
    identity::{bootstrap::BootstrapPaths, profile::LinuxDeviceProfile},
    sdk::host_adapter::{HostAdapter, HostSnapshot},
};
use crate::host::{
    device_profile::{
        requires_network_switch_confirmation, DeviceMode, DeviceProfileState, MacBookCredentials,
        TransferPreferences,
    },
    lock_policy::lock_required,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::Ordering}};

/// SDK 在实例根下保存 xiaomi 子目录。账号索引用完整摘要，避免路径注入和两字节发现哈希冲突。
pub(super) fn identity_root(root: &Path, mode: DeviceMode, uid: &str) -> PathBuf {
    match mode {
        DeviceMode::XiaomiPc | DeviceMode::XiaomiPad => root.to_owned(),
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
        let lan_receiver = self.lan_receiver_state(snapshot.account.as_ref());
        let macbook_credentials = match snapshot.account {
            None => MacBookCredentials::SignedOut,
            Some(_) if mode == DeviceMode::MacBook && identity_ready => MacBookCredentials::Ready,
            Some(account) => {
                let root = identity_root(&self.config.data_dir, DeviceMode::MacBook, &account.user_id);
                let paths = BootstrapPaths::for_data_dir(&root);
                if !paths.profile.exists() && !paths.identity.exists() {
                    MacBookCredentials::Missing
                } else if mode == DeviceMode::MacBook || !paths.profile.is_file() || !paths.identity.is_file() {
                    MacBookCredentials::Invalid
                } else {
                    MacBookCredentials::Present
                }
            }
        };
        let explicit = self.settings.read().ok().and_then(|s| s.transfer_settings.explicit(mode));
        let switches_primary_wifi = self.sdk_host.p2p_switches_primary_wifi();
        DeviceProfileState {
            mode,
            identity_ready,
            macbook_credentials,
            lan_receiver,
            preferences: explicit.unwrap_or_else(|| TransferPreferences::defaults(mode)),
            confirm_network_switch: requires_network_switch_confirmation(
                mode,
                explicit,
                switches_primary_wifi,
            ),
        }
    }

    pub(crate) fn device_mode(&self) -> DeviceMode {
        DeviceMode::from_device_type(self.sdk_host.snapshot().local_device.device_type)
            .expect("宿主仅发布已知的设备身份")
    }

    pub(crate) fn local_application_id(&self) -> String {
        self.sdk_host.snapshot().local_device.device_id
    }

    /// 旧会话停止后同步业务层标识。电脑沿用安装时的业务 ID，远程文件和通知使用 Lyra 短标识。
    pub(super) fn replace_plugin_identity(&self) {
        use crate::continuity::networking::registry::OS_TYPE_PC;
        use crate::services::mirror::lyra_adv::crc16_miplay_id;
        let local = self.sdk_host.snapshot().local_device;
        let id = &local.device_id;
        let host = &self.plugin_host;
        host.kv_sync.replace_local_id(id);
        host.messenger.replace_local_id(id);
        host.handoff.replace_local_id(id);
        host.mirror_cast.replace_local_identity(id, local.device_type == DeviceMode::MacBook.device_type());
        host.miplay_signaling.replace_local_id(crc16_miplay_id(id));
        host.remote_file.set_local_device_id(local.local_ble_short_id.to_string());
        host.hotspot.clear_runtime_state();
        let (os, market) = if local.device_type == DeviceMode::MacBook.device_type() {
            (i64::from(DeviceMode::MacBook.os_type()), "Apple")
        } else {
            (OS_TYPE_PC, "Xiaomi")
        };
        host.properties.set_system_profile(os, market, &local.model_name);
    }

    pub(crate) fn transfer_preferences(&self) -> TransferPreferences {
        self.settings.read().map(|c| c.transfer_settings.get(c.device_mode))
            .unwrap_or_else(|_| TransferPreferences::defaults(DeviceMode::MacBook))
    }

    /// 业务工作者在启动时取得所属目录。无账号的 Mac 不得回落电脑的认证缓存。
    pub(crate) fn identity_data_dir(&self) -> PathBuf {
        let snapshot = self.sdk_host.snapshot();
        if snapshot.account.is_none() && snapshot.local_device.device_type != DeviceMode::MacBook.device_type() {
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
            } else {
                "当前账号没有可用的小米电脑证书或档案"
            })?;
        if mode == DeviceMode::MacBook {
            let pc = BootstrapPaths::for_data_dir(&self.config.data_dir);
            if let Ok(old) = LinuxDeviceProfile::load(&pc.profile) {
                ensure!(profile.device_id_short_hex() != old.device_id_short_hex(),
                    "MacBook 与电脑的发现标识冲突");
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
        let _account = lock_required(&self.account.credential_update, "账号更新事务")?;
        ensure!(!self.is_closed(), "互联服务已关闭");
        let old = self.device_mode();
        if old == next { return Ok(()); }
        let changes_store = old.certificate_type() != next.certificate_type();
        let account = self.sdk_host.snapshot().account;
        let (target, previous) = if changes_store && account.is_none() && next != DeviceMode::MacBook {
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
        let _lifecycle = lock_required(&self.transport.lifecycle, "互联服务生命周期")?;
        if changes_store {
            self.account.bootstrap_epoch.invalidate();
        }
        self.stop_for_identity_change(changes_store);
        let apply = |mode, profile: Option<&LinuxDeviceProfile>| -> Result<()> {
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
                *lock_required(&self.account.same_account_hash, "账号发现状态")? = None;
                if let Some(profile) = profile {
                    self.bind_profile(profile)?;
                    self.write_account_cache_owner(&account.user_id)?;
                    *lock_required(&self.account.same_account_hash, "账号发现状态")? = Some(account.account_hash);
                    self.transport.client.mark_identity_ready();
                } else {
                    self.replace_plugin_identity();
                    self.engine.notify_host_changed()?;
                }
                self.activate_notification_session(&account.user_id);
            }
            if self.transport.service_requested.load(Ordering::Acquire) && self.cross_device_flow_enabled() {
                self.start_mdns_service()?;
            }
            Ok(())
        };
        if let Err(error) = apply(next, target.as_ref()) {
            self.stop_for_identity_change(changes_store);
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
        self.transport.mishare_tcp_listener.lock().unwrap_or_else(|e| e.into_inner()).stop();
        self.transport.lan_cast_takeover.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if changes_store {
            self.transport.ble_learned_d2d.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.transport.ble_clipboard_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.plugin_host.remote_file.clear_account_state();
            self.plugin_host.ringfind.impl_handle().clear_remote();
            crate::services::notify_trans::mipush_cloud::deactivate_account_session(&self.plugin_host.notify_trans.cloud);
            self.plugin_host.notify_trans.clear_account_peers();
        }
    }

    fn configure_transfer_channels(&self) -> Result<()> {
        self.file_transfer.set_express_enabled(self.device_mode() != DeviceMode::MacBook);
        self.plugin_host.registry.set_enabled(
            crate::services::trust_service::SERVICE,
            self.device_mode() == DeviceMode::XiaomiPc,
        )?;
        let preferences = self.transfer_preferences();
        crate::services::file_transfer::channel_adapter::configure(
            &self.plugin_host.registry, self.device_mode(), preferences,
            self.pcmanager_lan_probe,
        )?;
        crate::services::mirror::channel_adapter::configure_wlan_profile(
            &self.plugin_host.registry,
            self.device_mode(),
            preferences,
        )
    }

    /// 命令附带界面所见身份，防止旧窗口把异网许可写入刚切换到的另一身份。
    pub(crate) fn set_transfer_preferences(
        &self, mode: DeviceMode, preferences: TransferPreferences,
    ) -> Result<()> {
        let _account = lock_required(&self.account.credential_update, "账号更新事务")?;
        ensure!(mode == self.device_mode(), "设备身份已切换，请刷新后再试");
        self.update_config(|c| c.transfer_settings.set(mode, preferences))?;
        self.configure_transfer_channels()
    }
}

#[cfg(test)]
mod tests;
mod enrolment;
pub(super) mod lan_receiver;
