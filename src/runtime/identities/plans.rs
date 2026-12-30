//! 账号和主身份共同决定一份方案。只有显式保存才写入，空方案恢复原接收开关。
//! 使用账号事务与服务生命周期锁串行切换，先验明两个档案，启动成功再原子提交。

use super::*;
use crate::runtime::device_profile::identity_root;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::atomic::Ordering};

impl Runtime {
    fn assignment_path(&self, mode: DeviceMode, uid: &str) -> PathBuf {
        self.config.data_dir.join("identities").join("plans")
            .join(hex::encode(Sha256::digest(uid.as_bytes())))
            .join(format!("{}.json", mode.device_type()))
    }

    /// 在提交账号或撤销旧代次前只读校验。损坏的文件不能让凭据与路由归属分属不同账号。
    pub(in crate::runtime) fn load_assignment(&self, mode: DeviceMode, uid: &str) -> Result<Option<IdentityPlan>> {
        let saved: Option<IdentityPlan> = match std::fs::read(self.assignment_path(mode, uid)) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("身份方案无法读取")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(plan) = saved { plan.validate(mode)?; }
        Ok(saved)
    }

    pub(crate) fn set_identity_plan(
        self: &Arc<Self>, generation: u64, primary: DeviceMode, plan: Option<IdentityPlan>,
    ) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        ensure!(!self.is_closed() && generation == self.account_session_generation()
            && primary == self.device_mode(), "账号或主身份已变化，请重新选择");
        let snapshot = self.sdk_host.snapshot();
        let account = snapshot.account.context("请先登录小米账号")?;
        let uid = &account.user_id;
        if let Some(next) = plan {
            next.validate(primary)?;
            ensure!(self.sdk_host.identity_enrolled(), "请先完成主身份认证");
            let main = self.existing_profile(primary, uid)?;
            ensure!(main.device_id_short_hex() == snapshot.local_device.local_ble_short_id.to_string(),
                "主身份档案已变化");
            for secondary in next.additional_modes() {
                let auxiliary = self.existing_profile(secondary, uid)?;
                ensure!(auxiliary.device_id_short_hex() != main.device_id_short_hex()
                    && identity_root(&self.config.data_dir, secondary, uid)
                        != identity_root(&self.config.data_dir, primary, uid),
                    "主副身份的设备标识或档案冲突");
            }
        }
        let _lifecycle = self.transport.lifecycle.lock()?;
        let old = self.sdk_host.assignment();
        let running = self.transport.service_requested.load(Ordering::Acquire)
            && self.cross_device_flow_enabled();
        let ready = |plan: Option<IdentityPlan>| plan.unwrap_or_default().additional_modes()
            .all(|mode| self.identities.engine(mode).is_some());
        if old == plan && (!running || ready(plan)) {
            return Ok(());
        }
        self.lan_receiver.stop()?;
        self.identities.stop_all()?;
        let apply = |assignment: Option<IdentityPlan>, strict: bool| -> Result<()> {
            self.stop_for_identity_change(true);
            self.identities.stop_all()?;
            self.sdk_host.set_assignment(assignment)?;
            self.replace_plugin_identity();
            self.configure_business_owners()?;
            self.engine.notify_host_changed()?;
            self.activate_notification_session(uid);
            if running {
                self.start_mdns_service()?;
                if strict {
                    ensure!(ready(assignment), "副身份未能启动，请检查证书与局域网");
                }
            }
            Ok(())
        };
        let result = apply(plan, true).and_then(|()| {
            crate::host::atomic_file::write(&self.assignment_path(primary, uid), &serde_json::to_vec(&plan)?)?;
            Ok(())
        });
        if let Err(error) = result {
            if let Err(rollback) = apply(old, false) {
                self.stop_xiaomi_inbound_service();
                self.account_changed();
                anyhow::bail!("保存失败：{error}，恢复原方案失败：{rollback}");
            }
            self.account_changed();
            return Err(error).context("未保存身份方案，已恢复原设置");
        }
        self.account_changed();
        Ok(())
    }
}
