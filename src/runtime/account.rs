//! 显式绑定到单个 [`Runtime`] 实例的账号凭据与身份引导操作。

use super::safe_error_chain;
use super::Runtime;
use crate::continuity::identity::account::ServiceToken;
use crate::continuity::identity::bootstrap::bootstrap_account;
use crate::continuity::identity::bootstrap::BootstrapStage;
use crate::continuity::identity::bootstrap_epoch::BootstrapEpoch;
use crate::continuity::sdk::{host_adapter::HostAdapter, identity_provider::IdentityProvider};
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use anyhow::Context;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

/// 状态归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct AccountState {
    pub(super) same_account_hash: Mutex<Option<[u8; 2]>>,
    pub(super) credential: Arc<Mutex<Option<ServiceToken>>>,
    pub(super) credential_update: Mutex<()>,
    pub(super) bootstrap_epoch: Arc<BootstrapEpoch>,
    pub(super) session_generation: AtomicU64,
}

pub(super) fn validate_credential(token: &ServiceToken) -> anyhow::Result<()> {
    token.validate_credential()
}

pub(super) fn credentials_match(left: &ServiceToken, right: &ServiceToken) -> bool {
    left.sid == right.sid
        && left.service_token == right.service_token
        && left.user_id == right.user_id
        && left.c_user_id == right.c_user_id
        && left.ssecurity == right.ssecurity
        && left.pass_token == right.pass_token
        && left.user_name == right.user_name
}

impl Runtime {
    pub(crate) fn persist_refreshed_credential(
        self: &Arc<Self>,
        token: ServiceToken,
    ) -> anyhow::Result<()> {
        let app = self;
        validate_credential(&token)?;
        crate::host::credential_vault::system_vault(&app.config.device_id)
            .save(&app.history.db, &token)?;
        *app.account.credential.lock().unwrap() = Some(token);
        Ok(())
    }

    pub(crate) fn install_credential(
        self: &Arc<Self>,
        token: ServiceToken,
        persist: bool,
    ) -> anyhow::Result<()> {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        self.install_credential_locked(token, persist)
    }

    pub(crate) fn install_credential_locked(
        self: &Arc<Self>,
        token: ServiceToken,
        persist: bool,
    ) -> anyhow::Result<()> {
        let app = self;
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("runtime is closed");
        }
        validate_credential(&token)?;

        if persist {
            crate::host::credential_vault::system_vault(&app.config.device_id)
                .save(&app.history.db, &token)?;
        }

        // 重复加载当前凭据不能重启身份引导或替换仍然有效的认证会话。
        let credential_changed = app
            .account
            .credential
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|current| !credentials_match(current, &token));
        if !credential_changed {
            return Ok(());
        }
        app.account.bootstrap_epoch.invalidate();

        let previous_user = app
            .account
            .credential
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.user_id.clone());
        let cache_owner = app.account_cache_owner();
        if let Some(uid) = previous_user.as_ref().filter(|uid| *uid != &token.user_id) {
            app.account
                .session_generation
                .fetch_add(1, Ordering::AcqRel);
            crate::services::notify_trans::mipush_cloud::deactivate_account_session();
            self.stop_unified_service();
            self.clear_account_session(uid);
        } else if previous_user.is_none() && cache_owner.as_deref() != Some(token.user_id.as_str())
        {
            // 旧版本没有所有者标记时也不能把跨设备会话缓存直接交给新登录账号。
            self.clear_account_session(cache_owner.as_deref().unwrap_or(""));
        }

        // 若切换为真正不同的账号凭据，旧账号名下的全部路由均随之失效；
        // 必须先停止服务再发布新凭据，防止旧的已认证路由被误判为新账号可用。
        if app.account.credential.lock().unwrap().is_some() {
            self.stop_xiaomi_inbound_service();
        }

        *app.account.same_account_hash.lock().unwrap() = None;
        *app.account.credential.lock().unwrap() = Some(token.clone());
        app.sdk_host.replace_account(Some(&token.user_id));
        app.engine.notify_host_changed()?;
        if let Err(error) = app.write_account_cache_owner(&token.user_id) {
            tracing::warn!(%error, "未能记录账号缓存所有者，下次登录将重新建立缓存");
        }
        crate::services::notify_trans::mipush_cloud::activate_account_session(
            &app.config.data_dir,
            &token.user_id,
            &app.plugin_host.notify_trans,
        );
        app.transport.client.lock().unwrap().mark_account_ready();
        self.schedule_identity_bootstrap()?;
        if let Err(error) = self.ensure_realtime_service() {
            tracing::warn!(%error, "身份引导期间 SDK 发现服务启动失败");
        }
        Ok(())
    }

    pub(crate) fn schedule_identity_bootstrap(self: &Arc<Self>) -> anyhow::Result<()> {
        let snapshot = self.sdk_host.snapshot();
        let account = snapshot.account.as_ref().context("当前没有账号授权上下文")?;
        let token = self.identity_provider.enrollment_credential(account)?;
        let ticket = self.account.bootstrap_epoch.begin();
        let generation = ticket.generation();
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_identity_bootstrapping(BootstrapStage::LoadingLocalIdentity);

        let data_dir = self.config.data_dir.clone();
        let device_name = snapshot.local_device.device_name;
        let hardware = self.sdk_host.hardware_descriptor();
        let owner = Arc::clone(self);
        crate::host::async_rt::spawn(async move {
            let runtime_owner = owner;
            let result = bootstrap_account(&token, &data_dir, &device_name, &hardware, &ticket, |stage| {
                runtime_owner.update_identity_bootstrap_stage(generation, stage)
            })
            .await;
            runtime_owner.finish_identity_bootstrap(generation, result);
        });
        Ok(())
    }

    pub(crate) fn update_identity_bootstrap_stage(
        self: &Arc<Self>,
        generation: u64,
        stage: BootstrapStage,
    ) {
        let app = self;
        if self.is_closed()
            || !app.account.bootstrap_epoch.is_current(generation)
        {
            return;
        }
        app.transport
            .client
            .lock()
            .unwrap()
            .mark_identity_bootstrapping(stage);
    }

    pub(crate) fn finish_identity_bootstrap(
        self: &Arc<Self>,
        generation: u64,
        result: anyhow::Result<crate::continuity::identity::bootstrap::BootstrapResult>,
    ) {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        if self.is_closed()
            || !app.account.bootstrap_epoch.is_current(generation)
        {
            return;
        }

        match result {
            Ok(mut result) if result.certificate_enrolled => {
                if let Some(token) = result.refreshed_credential.take() {
                    if let Err(error) = self
                        .persist_refreshed_credential(token)
                        .context("commit automatically refreshed Xiaomi credential")
                    {
                        let details = safe_error_chain(&error);
                        eprintln!("[clipboard-sync] {details}");
                        let reason = format!("Xiaomi identity bootstrap failed: {details}");
                        app.transport
                            .client
                            .lock()
                            .unwrap()
                            .mark_identity_failed(reason.clone());
                        *app.last_error.lock().unwrap() = Some(reason);
                        return;
                    }
                }
                let short_id = crate::continuity::identity::profile::LinuxDeviceProfile::load_or_create(
                    &crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(&self.config.data_dir).profile,
                    &crate::continuity::identity::profile::LinuxHardwareDescriptor::from(crate::host::device_descriptor::hardware_identity_strings()),
                ).ok().and_then(|profile| crate::continuity::netbus::peer::ShortDeviceId::from_hex(&profile.device_id_short_hex()));
                app.sdk_host.identity_ready(short_id);
                if let Err(error) = app.engine.notify_host_changed() {
                    tracing::warn!(%error, "SDK 身份快照刷新失败");
                }
                *app.account.same_account_hash.lock().unwrap() = Some(result.account_hash);
                app.refresh_ble_device_advertisement();
                app.transport.client.lock().unwrap().mark_identity_ready();
                *app.last_error.lock().unwrap() = None;
                // 运行时启动时异步小米身份引导尚未完成；一旦身份可用即在此直接拉起实时服务，
                // 无需等待 UI 快照轮询或用户再次切换同步开关。
                if let Err(error) = self.ensure_realtime_service() {
                    self.set_last_error(format!(
                        "Start Xiaomi realtime service after identity bootstrap failed: {error}"
                    ));
                }
            }
            Ok(_) => {
                let reason = "Xiaomi identity bootstrap completed without an enrolled certificate";
                app.transport
                    .client
                    .lock()
                    .unwrap()
                    .mark_identity_failed(reason);
                *app.last_error.lock().unwrap() = Some(reason.into());
            }
            Err(error) => {
                // 传输层生成的错误刻意剔除了响应体、请求头、Cookie 与请求表单；
                // 因此在此保留有界错误链，可在不泄露凭据的前提下定位失败阶段（DNS/TLS/HTTP/解密/API 错误码）。
                let details = safe_error_chain(&error);
                eprintln!("[clipboard-sync] {details}");
                let reason = format!("Xiaomi identity bootstrap failed: {details}");
                app.transport
                    .client
                    .lock()
                    .unwrap()
                    .mark_identity_failed(reason.clone());
                *app.last_error.lock().unwrap() = Some(reason);
            }
        }
    }

    pub(crate) fn load_credential(self: &Arc<Self>) -> i32 {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        if self.is_closed() {
            return -1;
        }
        // 重新附着 UI 视图时不得触发密钥环弹窗或重复执行身份引导。
        if self.is_logged_in() == 1 {
            return 1;
        }
        let loaded = crate::host::credential_vault::system_vault(&app.config.device_id)
            .load(&app.history.db);
        match loaded {
            Ok(Some(token)) => match self.install_credential_locked(token, false) {
                Ok(()) => 1,
                Err(error) => {
                    self.set_last_error(format!("Xiaomi credential load failed: {error}"));
                    -1
                }
            },
            Ok(None) => 0,
            Err(error) => {
                self.set_last_error(format!("读取小米账号失败：{error}"));
                -1
            }
        }
    }

    pub(crate) fn is_logged_in(self: &Arc<Self>) -> i32 {
        match self.account.credential.lock().unwrap().as_ref() {
            Some(token) if token.sid == XIAOMI_ACCOUNT_SID && token.service_token != "EXPIRED" => 1,
            _ => 0,
        }
    }

    pub(crate) fn current_credential(&self) -> Option<ServiceToken> {
        self.account.credential.lock().unwrap().clone()
    }

    pub(crate) fn account_session_generation(&self) -> u64 {
        self.account.session_generation.load(Ordering::Acquire)
    }

    /// 与退出登录串行化快照写入，避免已完成的旧请求重新创建已清理的缓存。
    pub(crate) fn with_account_cache_write(&self, user_id: &str, write: impl FnOnce()) {
        let _ = self.with_account_cache_write_for_generation(
            user_id,
            self.account_session_generation(),
            write,
        );
    }

    pub(crate) fn with_account_cache_write_for_generation(
        &self,
        user_id: &str,
        generation: u64,
        write: impl FnOnce(),
    ) -> bool {
        let _update = self.account.credential_update.lock().unwrap();
        if self.account_session_generation() == generation
            && self
                .current_credential()
                .is_some_and(|c| c.user_id == user_id)
        {
            write();
            true
        } else {
            false
        }
    }

    fn account_cache_owner(&self) -> Option<String> {
        crate::continuity::discovery::endpoint_cache::account_cache_owner(&self.config.data_dir)
    }

    fn write_account_cache_owner(&self, user_id: &str) -> anyhow::Result<()> {
        crate::continuity::discovery::endpoint_cache::set_account_cache_owner(
            &self.config.data_dir,
            user_id,
        )
    }

    fn clear_account_session(&self, user_id: &str) {
        crate::services::notify_trans::mipush_cloud::clear_account_session(&self.config.data_dir);
        self.plugin_host.notify_trans.clear_account_peers();
        self.transport.ble_learned_d2d.lock().unwrap().clear();
        self.plugin_host.remote_file.clear_account_state();
        if !user_id.is_empty() {
            crate::services::micloud::clear_cached_cloud_tokens(&self.config.data_dir, user_id);
            crate::services::micloud::clear_cached_cloud_snapshot(&self.config.data_dir, user_id);
        }
        crate::continuity::discovery::endpoint_cache::clear_account_endpoints(
            &self.config.data_dir,
        );
    }

    /// 退出登录: 清除内存与数据库中的小米账号凭证。
    /// 设备身份 (keys) 保留, 下次登录复用同一设备, 避免重复注册。
    pub(crate) fn logout(self: &Arc<Self>) -> i32 {
        let app = self;
        let _credential_update = app.account.credential_update.lock().unwrap();
        // 使旧登录会话及其身份引导结果失效，避免退登后重新安装凭证。
        app.account.bootstrap_epoch.invalidate();
        app.account
            .session_generation
            .fetch_add(1, Ordering::AcqRel);
        crate::services::notify_trans::mipush_cloud::deactivate_account_session();
        self.stop_unified_service();
        *app.account.same_account_hash.lock().unwrap() = None;
        let old_credential = app.account.credential.lock().unwrap().take();
        app.sdk_host.replace_account(None);
        if let Err(error) = app.engine.notify_host_changed() {
            tracing::warn!(%error, "SDK 退登身份快照刷新失败");
        }
        let owner = old_credential
            .map(|old| old.user_id)
            .or_else(|| self.account_cache_owner());
        self.clear_account_session(owner.as_deref().unwrap_or(""));
        app.transport.client.lock().unwrap().mark_logged_out();
        match crate::host::credential_vault::system_vault(&app.config.device_id)
            .clear(&app.history.db)
        {
            Ok(()) => {
                *app.last_error.lock().unwrap() = None;
                0
            }
            Err(error) => {
                self.set_last_error(format!("clear xiaomi credential failed: {error}"));
                -1
            }
        }
    }
}
