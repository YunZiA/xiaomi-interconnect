//! 独立证书只接受用户单独确认的首次申请。登录、启动和切换身份不会进入这里。
//! 申请只写入准备目录，完成校验后整体移入空位置或用硬链接补充已有缓存目录，绝不续签旧证书。

use super::{identity_root, BootstrapPaths, DeviceMode, HostAdapter, Runtime};
use crate::continuity::identity::{
    account::ServiceToken, bootstrap::bootstrap_account_for_device, bootstrap_epoch::BootstrapTicket,
    cert_enrol::DeviceIdentity,
    profile::LinuxDeviceProfile,
};
use crate::host::lock_policy::lock_required;
use anyhow::{ensure, Context, Result};
use std::{fs, path::PathBuf, sync::Arc};

pub(super) struct Preparation {
    root: PathBuf,
    pub(super) pending: PathBuf,
    ticket: BootstrapTicket,
    identity_revision: u64,
    _lock: fs::File,
}

impl Preparation {
    /// 所有检查都在宿主账号事务中执行。跨进程互斥只作用于同一账号的新档案。
    pub(super) fn begin(runtime: &Runtime, uid: &str, account_generation: u64) -> Result<Self> {
        let snapshot = runtime.sdk_host.snapshot();
        ensure!(!runtime.is_closed()
            && runtime.account_session_generation() == account_generation
            && snapshot.account.is_some_and(|a| a.user_id == uid), "申请所属账号已变化");
        let root = identity_root(&runtime.config.data_dir, DeviceMode::MacBook, uid);
        let active = BootstrapPaths::for_data_dir(&root);
        let mut directory = fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(&root)?;
        let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(root.join("enrolment.lock"))?;
        lock.try_lock().context("该账号已有申请进行中")?;
        ensure!(!active.identity.try_exists()? && !active.profile.try_exists()?,
            "已存在独立证书或档案，拒绝覆盖");
        let pending = root.join("pending");
        Ok(Self {
            root, pending, _lock: lock,
            ticket: runtime.account.bootstrap_epoch.current_ticket(),
            identity_revision: snapshot.identity_revision,
        })
    }

    /// 仅接受本轮账号的完整签发结果。发布中断可保留准备目录，不覆盖任何既有材料。
    pub(super) fn publish(
        &self,
        runtime: &Arc<Runtime>,
        uid: &str,
        refreshed: Option<ServiceToken>,
    ) -> Result<()> {
        let snapshot = runtime.sdk_host.snapshot();
        ensure!(!runtime.is_closed() && snapshot.identity_revision == self.identity_revision
            && snapshot.account.is_some_and(|a| a.user_id == uid), "签发期间账号或身份已切换");
        let ready = BootstrapPaths::for_data_dir(&self.pending);
        let active = BootstrapPaths::for_data_dir(&self.root);
        let (profile, _) = ready.load_bound_identity(uid, DeviceMode::MacBook.certificate_type())?;
        let pc = BootstrapPaths::for_data_dir(&runtime.config.data_dir);
        if let Ok(old) = LinuxDeviceProfile::load(&pc.profile) {
            ensure!(old.device_id_short_hex() != profile.device_id_short_hex(), "独立身份与电脑短标识冲突");
        }
        self.ticket.persist(|| {
            ensure!(!active.profile.try_exists()? && !active.identity.try_exists()?, "独立档案已存在");
            // 凭据保存失败时留在准备目录。用户重试可继续使用已签发结果，避免正式目录
            // 已有证书、当前身份却未激活且界面无法再次申请的状态。
            if let Some(fresh) = refreshed {
                ensure!(fresh.user_id == uid, "返回的账号凭据不匹配");
                runtime.persist_refreshed_credential(fresh)?;
            }
            if !active.directory.try_exists()? {
                fs::rename(&ready.directory, &active.directory)?;
                return Ok(());
            }
            // 已有账号缓存时保留目录，只建立两个此前不存在的文件。
            fs::hard_link(&ready.profile, &active.profile)?;
            if let Err(error) = fs::hard_link(&ready.identity, &active.identity) {
                // 只回收此次新建且仍指向当前档案的链接，不接触任何证书文件。
                if LinuxDeviceProfile::load(&active.profile).is_ok_and(|p| p.did() == profile.did()) {
                    let _ = fs::remove_file(&active.profile);
                }
                return Err(error.into());
            }
            let _ = fs::remove_file(&ready.profile);
            let _ = fs::remove_file(&ready.identity);
            Ok(())
        })
    }
}

impl Runtime {
    /// 仅由“确认向小米申请”操作调用。申请与切换分开，旧电脑服务可以持续运行。
    pub(crate) async fn enrol_new_macbook(self: &Arc<Self>, account_generation: u64) -> Result<()> {
        let (preparation, token, device_name, descriptor) = {
            let _account = lock_required(&self.account.credential_update, "账号更新事务")?;
            let token = self.current_credential().context("请先登录小米账号")?;
            let preparation = Preparation::begin(self, &token.user_id, account_generation)?;
            (preparation, token, self.device_name(), self.sdk_host.hardware_descriptor())
        };
        let pending = BootstrapPaths::for_data_dir(&preparation.pending);
        let issued = pending.identity.try_exists()? && DeviceIdentity::load(&pending.identity)?.is_enrolled();
        let mut refreshed = None;
        if !issued {
            ensure!(self.account.online_enrolment_enabled(), "测试环境禁止在线申请");
            preparation.ticket.persist(|| Ok(()))?;
            let result = bootstrap_account_for_device(
                &token, &preparation.pending, &device_name, &descriptor, DeviceMode::MacBook.certificate_type(),
                &preparation.ticket, |_| {},
            ).await?;
            ensure!(result.certificate_enrolled, "小米未签发可用的独立证书");
            refreshed = result.refreshed_credential;
        }
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || {
            let _account = lock_required(&runtime.account.credential_update, "账号更新事务")?;
            preparation.publish(&runtime, &token.user_id, refreshed)?;
            runtime.account_changed();
            if runtime.device_mode() == DeviceMode::MacBook {
                runtime.schedule_identity_bootstrap()?;
                ensure!(runtime.sdk_host.identity_enrolled(), "证书已保存，无法激活当前身份");
                runtime.activate_notification_session(&token.user_id);
                runtime.ensure_realtime_service()?;
                runtime.account_changed();
            }
            Ok(())
        }).await?
    }
}
