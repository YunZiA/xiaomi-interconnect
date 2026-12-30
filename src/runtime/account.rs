//! 显式绑定到单个 [`Runtime`] 实例的账号凭据与身份引导操作。

use super::safe_error_chain;
use super::Runtime;
use crate::continuity::identity::account::ServiceToken;
use crate::continuity::identity::bootstrap::bootstrap_account;
use crate::continuity::identity::bootstrap::BootstrapStage;
use crate::continuity::identity::bootstrap_epoch::BootstrapEpoch;
use crate::continuity::sdk::{host_adapter::HostAdapter, identity_provider::IdentityProvider};
use crate::runtime::sync_state::XIAOMI_ACCOUNT_SID;
use crate::services::micloud::CloudContentAccess;
use anyhow::Context;
use crate::host::lock_policy::CriticalMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// 状态归属于单个 `Runtime` 实例，不依赖进程级全局查找。
pub(super) struct AccountState {
    db: Arc<crate::host::storage::Database>,
    vault: crate::host::credential_vault::CredentialVault<
        Box<dyn crate::host::credential_vault::SecretStore + Send + Sync>,
    >,
    skip_identity_bootstrap: bool,
    pub(super) same_account_hash: CriticalMutex<Option<[u8; 2]>>,
    pub(super) credential: Arc<CriticalMutex<Option<ServiceToken>>>,
    pub(super) credential_update: CriticalMutex<()>,
    pub(super) bootstrap_epoch: Arc<BootstrapEpoch>,
    pub(super) session_generation: AtomicU64,
    /// 同一账号代次共享云内容授权和普通写入限制，换号后旧请求只能影响旧实例。
    cloud_content: CriticalMutex<(u64, Arc<CloudContentAccess>)>,
    /// 单调递增的云快照写入会话代次，按连接/客户端分配，防止 UI 重启后序号回绕被旧记录拒写。
    pub(super) next_cloud_writer_epoch: AtomicU64,
    /// 记录最近一次已落盘云快照的 `(user_id, account_generation, (writer_epoch, write_seq))`。
    pub(super) committed_cloud_write: CriticalMutex<Option<(String, u64, (u64, u64))>>,
}

impl AccountState {
    pub(super) fn online_enrolment_enabled(&self) -> bool {
        !self.skip_identity_bootstrap
    }

    pub(super) fn new(
        config: &crate::host::config::AppConfig,
        db: Arc<crate::host::storage::Database>,
        credential: Arc<CriticalMutex<Option<ServiceToken>>>,
        test_isolation: bool,
    ) -> Self {
        let vault = if test_isolation {
            crate::host::credential_vault::memory_vault()
        } else {
            crate::host::credential_vault::system_vault(&config.device_id, &config.data_dir)
        };
        Self {
            db,
            vault,
            skip_identity_bootstrap: test_isolation,
            same_account_hash: CriticalMutex::new(None, "账号发现状态"),
            credential,
            credential_update: CriticalMutex::new((), "账号更新事务"),
            bootstrap_epoch: Default::default(),
            session_generation: Default::default(),
            cloud_content: CriticalMutex::new(Default::default(), "云内容写入限制"),
            next_cloud_writer_epoch: AtomicU64::new(1),
            committed_cloud_write: CriticalMutex::new(None, "云快照提交序号"),
        }
    }

    fn current_credential(&self) -> Option<ServiceToken> {
        if self.credential_update.is_poisoned() { return None; }
        self.credential.lock().ok()?.clone()
    }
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
    /// 账号级云服务共用凭据和缓存写入门禁，身份切换不重建小米账号。
    pub(crate) fn cloud_client_for_generation(
        self: &Arc<Self>,
        uid: &str,
        generation: u64,
    ) -> Option<crate::services::micloud::MiCloudAccountClient> {
        let mut content = self.account.cloud_content.lock().ok()?;
        let credential = self.current_credential()?;
        if self.is_closed()
            || credential.user_id != uid
            || self.account_session_generation() != generation
        {
            return None;
        }
        if content.0 != generation {
            *content = (generation, Default::default());
        }
        let pass_token = credential
            .pass_token
            .filter(|token| !token.trim().is_empty())?;
        let owner = Arc::downgrade(self);
        let uid = uid.to_owned();
        let client = crate::services::micloud::MiCloudAccountClient::new(
            credential.user_id,
            pass_token,
            credential.c_user_id,
            self.config.data_dir.clone(),
        );
        Some(client.with_account_session(
            content.1.clone(),
            Arc::new(move |write| {
                owner.upgrade().is_some_and(|rt| {
                    rt.with_account_cache_write_for_generation(&uid, generation, write)
                })
            }),
        ))
    }

    pub(crate) fn persist_refreshed_credential(
        self: &Arc<Self>,
        token: ServiceToken,
    ) -> anyhow::Result<()> {
        let app = self;
        validate_credential(&token)?;
        drop(app.account.credential.lock()?);
        app.account.vault.save(&app.account.db, &token)?;
        *app.account.credential.lock()? = Some(token);
        Ok(())
    }

    pub(crate) fn install_credential(
        self: &Arc<Self>,
        token: ServiceToken,
        persist: bool,
    ) -> anyhow::Result<()> {
        let app = self;
        let _credential_update = app.account.credential_update.lock()?;
        self.install_credential_locked(token, persist)
    }

    /// 登录请求可能跨越一次退出或换号，必须在提交事务中再次验证发起时的代次。
    pub(crate) fn install_login(
        self: &Arc<Self>,
        generation: u64,
        token: ServiceToken,
    ) -> anyhow::Result<()> {
        let _update = self.account.credential_update.lock()?;
        if self.is_closed() || self.account_session_generation() != generation {
            return Err(super::CommandError::new("cancelled", "登录请求已失效").into());
        }
        self.install_credential_locked(token, true)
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
        // 在持久化前确认关键内存状态仍可访问，不使用中断事务留下的凭据。
        drop(app.account.credential.lock()?);
        drop(app.account.same_account_hash.lock()?);
        let assignment = app.load_assignment(app.device_mode(), &token.user_id)?;

        if persist {
            app.account.vault.save(&app.account.db, &token)?;
        }

        // 重复加载当前凭据不能重启身份引导或替换仍然有效的认证会话。
        let credential_changed = app.account.credential.lock()?
            .as_ref()
            .is_none_or(|current| !credentials_match(current, &token));
        if !credential_changed {
            return Ok(());
        }
        app.account.bootstrap_epoch.invalidate();

        let previous_user = app.account.credential.lock()?
            .as_ref()
            .map(|c| c.user_id.clone());
        let cache_owner = crate::continuity::discovery::endpoint_cache::account_cache_owner(
            &super::device_profile::identity_root(&self.config.data_dir, self.device_mode(), &token.user_id),
        );
        if previous_user.as_deref() != Some(token.user_id.as_str()) {
            // 无论是首次登录（None -> Some）还是切换账号（Some(old) -> Some(new)），
            // 均递增会话代次，确保并发在途登录请求在提交事务中被原子拒绝。
            app.account
                .session_generation
                .fetch_add(1, Ordering::AcqRel);
        }
        if let Some(uid) = previous_user.as_ref().filter(|uid| *uid != &token.user_id) {
            crate::services::notify_trans::mipush_cloud::deactivate_account_session(&app.plugin_host.notify_trans.cloud);
            // 换号撤销旧会话，但保留服务启动意图；用户并发关闭服务仍可清除此标志。
            {
                let _lifecycle = self.transport.lifecycle.lock()?;
                self.stop_for_identity_change(true);
            }
            self.clear_account_session(uid);
        } else if previous_user.is_none() && cache_owner.as_deref() != Some(token.user_id.as_str())
        {
            // 旧版本没有所有者标记时也不能把跨设备会话缓存直接交给新登录账号。
            if !self.device_mode().is_independent() {
                self.clear_account_session(cache_owner.as_deref().unwrap_or(""));
            }
        }

        // 若切换为真正不同的账号凭据，旧账号名下的全部路由均随之失效；
        // 必须先停止服务再发布新凭据，防止旧的已认证路由被误判为新账号可用。
        if app.account.credential.lock()?.is_some() {
            self.stop_xiaomi_inbound_service();
        }

        *app.account.same_account_hash.lock()? = None;
        app.sdk_host.replace_account(Some(&token.user_id))?;
        app.sdk_host.set_assignment(assignment)?;
        app.configure_business_owners()?;
        *app.account.credential.lock()? = Some(token.clone());
        app.engine.notify_host_changed()?;
        if let Err(error) = app.write_account_cache_owner(&token.user_id) {
            tracing::warn!(%error, "未能记录账号缓存所有者，下次登录将重新建立缓存");
        }
        app.transport.client.mark_account_ready();
        self.schedule_identity_bootstrap()?;
        if !self.device_mode().is_independent() || self.sdk_host.identity_enrolled() {
            self.activate_notification_session(&token.user_id);
        }
        if let Err(error) = self.ensure_realtime_service() {
            tracing::warn!(error = %format!("{error:#}"), "身份引导期间 SDK 发现服务启动失败");
        }
        self.account_changed();
        Ok(())
    }

    pub(super) fn activate_notification_session(&self, user_id: &str) {
        let Some(mode) = self.business_mode(crate::host::device_profile::Business::Notification) else { return };
        if mode != self.device_mode() && self.identities.engine(mode).is_none() { return; }
        let app = self;
        let credential_ref = Arc::downgrade(&app.account.credential);
        let credential_provider: crate::services::notify_trans::mipush_cloud::CloudCredentialProvider =
            Arc::new(move || {
                let cell = credential_ref.upgrade()?;
                let guard = cell.lock().ok()?;
                let token = guard.as_ref()?;
                let pass_token = token
                    .pass_token
                    .as_deref()
                    .filter(|s| !s.is_empty())?
                    .to_owned();
                Some(
                    crate::services::notify_trans::mipush_cloud::CloudAccountCredential {
                        user_id: token.user_id.clone(),
                        c_user_id: token.c_user_id.clone(),
                        pass_token,
                    },
                )
            });
        crate::services::notify_trans::mipush_cloud::activate_account_session(
            &app.plugin_host.notify_trans.cloud,
            &super::device_profile::identity_root(&app.config.data_dir, mode, user_id),
            user_id,
            &app.plugin_host.notify_trans,
            credential_provider,
        );
    }

    pub(crate) fn schedule_identity_bootstrap(self: &Arc<Self>) -> anyhow::Result<()> {
        // 独立身份仅允许恢复本地签发材料。缺证书时保留账号登录，禁止自动调用在线签发或电脑迁移。
        let mode = self.device_mode();
        if mode.is_independent() {
            let account = self.sdk_host.snapshot().account.context("当前没有账号授权上下文")?;
            match self.existing_profile(mode, &account.user_id) {
                Ok(profile) => {
                    self.bind_profile(&profile)?;
                    *self.account.same_account_hash.lock()? = Some(account.account_hash);
                    self.transport.client.mark_identity_ready();
                }
                Err(error) => {
                    self.replace_plugin_identity();
                    self.transport.client.mark_identity_failed(error.to_string());
                    self.set_last_error(error.to_string());
                }
            }
            return Ok(());
        }
        if self.account.skip_identity_bootstrap {
            return Ok(());
        }
        let snapshot = self.sdk_host.snapshot();
        let account = snapshot.account.as_ref().context("当前没有账号授权上下文")?;
        let token = self.identity_provider.enrollment_credential(account)?;
        let ticket = self.account.bootstrap_epoch.begin();
        let generation = ticket.generation();
        self.transport
            .client
            .mark_identity_bootstrapping(BootstrapStage::LoadingLocalIdentity);

        let data_dir = self.identity_data_dir();
        let device_name = snapshot.local_device.device_name;
        let hardware = self.sdk_host.hardware_descriptor();
        let owner = Arc::clone(self);
        crate::host::async_rt::spawn(async move {
            let runtime_owner = owner;
            let result = bootstrap_account(&token, &data_dir, &device_name, &hardware, &ticket, |stage| {
                runtime_owner.update_identity_bootstrap_stage(generation, stage)
            })
            .await;
            // 收尾阶段包含同步互斥锁、磁盘读取、线程 join 与引擎启停等待，
            // 必须移至阻塞线程池执行，避免占住共享 Tokio worker 引发 `lifo_slot` 自死锁。
            if let Err(error) = tokio::task::spawn_blocking(move || {
                runtime_owner.finish_identity_bootstrap(generation, result);
            })
            .await
            {
                tracing::error!(%error, "身份引导收尾阻塞任务异常退出");
            }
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
            .mark_identity_bootstrapping(stage);
    }

    pub(crate) fn finish_identity_bootstrap(
        self: &Arc<Self>,
        generation: u64,
        result: anyhow::Result<crate::continuity::identity::bootstrap::BootstrapResult>,
    ) {
        let app = self;
        let _credential_update = match app.account.credential_update.lock() {
            Ok(guard) => guard,
            Err(error) => { self.engine.request_stop(); self.set_last_error(error.to_string()); return; }
        };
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
                            .mark_identity_failed(reason.clone());
                        self.set_last_error(reason);
                        return;
                    }
                }
                let short_id = crate::continuity::identity::profile::LinuxDeviceProfile::load(
                    &crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(&self.identity_data_dir()).profile,
                ).ok().and_then(|profile| crate::continuity::netbus::peer::ShortDeviceId::from_hex(&profile.device_id_short_hex()));
                if let Some(id) = short_id {
                    self.plugin_host.remote_file.set_local_device_id(id.to_string());
                }
                if let Err(error) = app.sdk_host.identity_ready(short_id) {
                    self.engine.request_stop();
                    self.set_last_error(error.to_string());
                    return;
                }
                // 扫码登录完成身份签发后立即同步全部业务插件的本机标识，避免各插件仍沿用签发前快照。
                self.replace_plugin_identity();
                if let Err(error) = app.engine.notify_host_changed() {
                    tracing::warn!(%error, "SDK 身份快照刷新失败");
                }
                if let Ok(mut hash) = app.account.same_account_hash.lock() {
                    *hash = Some(result.account_hash);
                } else {
                    self.engine.request_stop();
                    return;
                }
                app.refresh_ble_device_advertisement();
                app.transport.client.mark_identity_ready();
                *app.last_error.lock() = None;
                // 运行时启动时异步小米身份引导尚未完成；一旦身份可用即在此直接拉起实时服务，
                // 无需等待 UI 快照轮询或用户再次切换同步开关。
                if let Err(error) = self.ensure_realtime_service() {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "身份引导完成后启动小米实时服务失败"
                    );
                    self.set_last_error(format!(
                        "Start Xiaomi realtime service after identity bootstrap failed: {error:#}"
                    ));
                }
            }
            Ok(_) => {
                let reason = "Xiaomi identity bootstrap completed without an enrolled certificate";
                app.transport
                    .client
                    .mark_identity_failed(reason);
                *app.last_error.lock() = Some(reason.into());
            }
            Err(error) => {
                // 传输层生成的错误刻意剔除了响应体、请求头、Cookie 与请求表单；
                // 因此在此保留有界错误链，可在不泄露凭据的前提下定位失败阶段（DNS/TLS/HTTP/解密/API 错误码）。
                let details = safe_error_chain(&error);
                tracing::warn!(%details, "小米身份引导失败");
                eprintln!("[clipboard-sync] {details}");
                let reason = format!("Xiaomi identity bootstrap failed: {details}");
                app.transport
                    .client
                    .mark_identity_failed(reason.clone());
                *app.last_error.lock() = Some(reason);
            }
        }
        self.changes.notify(crate::application_events::Domain::Settings);
        self.service_changed();
    }

    pub(crate) fn load_credential(self: &Arc<Self>) -> i32 {
        let app = self;
        let _credential_update = match app.account.credential_update.lock() {
            Ok(guard) => guard,
            Err(error) => { self.engine.request_stop(); self.set_last_error(error.to_string()); return -1; }
        };
        if self.is_closed() {
            return -1;
        }
        // 重新附着 UI 视图时不得触发密钥环弹窗或重复执行身份引导。
        if self.is_logged_in() == 1 {
            return 1;
        }
        let loaded = app.account.vault.load(&app.account.db);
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
        match self.current_credential().as_ref() {
            Some(token) if token.sid == XIAOMI_ACCOUNT_SID && token.service_token != "EXPIRED" => 1,
            _ => 0,
        }
    }

    pub(crate) fn current_credential(&self) -> Option<ServiceToken> {
        self.account.current_credential()
    }

    pub(crate) fn account_session_generation(&self) -> u64 {
        self.account.session_generation.load(Ordering::Acquire)
    }

    /// 与退出登录串行化快照写入，避免已完成的旧请求重新创建已清理的缓存。
    pub(crate) fn with_account_cache_write_for_generation(
        &self,
        user_id: &str,
        generation: u64,
        write: impl FnOnce(),
    ) -> bool {
        let Ok(_update) = self.account.credential_update.lock() else { return false; };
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

    /// 为新的客户端会话或 IPC 连接分配单调递增的云快照写入代次。
    pub(crate) fn allocate_cloud_writer_epoch(&self) -> u64 {
        self.account
            .next_cloud_writer_epoch
            .fetch_add(1, Ordering::AcqRel)
    }

    /// 在账号更新事务锁内按 `(writer_epoch, write_seq)` 严格单调提交云快照缓存。
    ///
    /// - 同一次会话内若乱序到达旧序号会被拒绝；
    /// - UI 重启建立新连接后会获得更大的 `writer_epoch`，序号从 `1` 重新开始仍可正常落盘，
    ///   且旧连接滞后的写任务无法覆盖新连接。
    pub(crate) fn commit_cloud_snapshot(
        &self,
        user_id: &str,
        generation: u64,
        writer_epoch: u64,
        write_seq: u64,
        snapshot: &crate::services::micloud::CloudSnapshot,
    ) -> bool {
        let mut wrote = false;
        self.with_account_cache_write_for_generation(user_id, generation, || {
            let Ok(mut committed) = self.account.committed_cloud_write.lock() else {
                return;
            };
            let candidate = (writer_epoch, write_seq);
            if let Some((last_uid, last_gen, last_order)) = committed.as_ref() {
                if last_uid == user_id && *last_gen == generation && candidate <= *last_order {
                    return;
                }
            }
            let Ok(content) = self.account.cloud_content.lock() else {
                return;
            };
            if content.0 == generation && content.1.protected() {
                *committed = Some((user_id.to_owned(), generation, candidate));
                crate::services::micloud::clear_cached_cloud_snapshot(&self.config.data_dir, user_id);
                wrote = true;
                return;
            }
            // 普通快照的状态未知时只跳过本次落盘，不能消耗后续本地写入的序号。
            if crate::services::micloud::skip_unconfirmed_cache_write(snapshot) {
                return;
            }
            *committed = Some((user_id.to_owned(), generation, candidate));
            crate::services::micloud::save_cached_cloud_snapshot(&self.config.data_dir, snapshot);
            wrote = true;
        });
        wrote
    }

    fn account_cache_owner(&self) -> Option<String> {
        crate::continuity::discovery::endpoint_cache::account_cache_owner(&self.identity_data_dir())
    }

    pub(super) fn write_account_cache_owner(&self, user_id: &str) -> anyhow::Result<()> {
        crate::continuity::discovery::endpoint_cache::set_account_cache_owner(
            &self.identity_data_dir(),
            user_id,
        )
    }

    fn clear_account_session(&self, user_id: &str) {
        self.account
            .cloud_content
            .teardown(|content| *content = Default::default());
        self.replace_plugin_identity();
        let root = super::device_profile::identity_root(&self.config.data_dir, self.device_mode(), user_id);
        crate::services::notify_trans::mipush_cloud::clear_account_session(&self.plugin_host.notify_trans.cloud, &root);
        // 退出时分配方案已撤销。所有使用过的身份都可能留有端点，只有电脑和 MacBook 承担通知。
        if !user_id.is_empty() {
            use crate::host::device_profile::DeviceMode;
            use crate::continuity::discovery::endpoint_cache;
            for mode in [DeviceMode::XiaomiPc, DeviceMode::MacBook, DeviceMode::OtherPc] {
                let dir = super::device_profile::identity_root(&self.config.data_dir, mode, user_id);
                if dir == root || !dir.is_dir() { continue; }
                if mode.is_independent() || endpoint_cache::account_cache_owner(&dir).as_deref() == Some(user_id) {
                    if mode != DeviceMode::OtherPc {
                        crate::services::notify_trans::mipush_cloud::clear_account_session(
                            &self.plugin_host.notify_trans.cloud, &dir);
                    }
                    endpoint_cache::clear_account_endpoints(&dir);
                }
            }
        }
        self.plugin_host.notify_trans.clear_account_peers();
        if let Some(generation) = self.transport.current_generation() {
            generation
                .peers
                .teardown(|peers| peers.ble_learned_d2d.clear());
        }
        #[cfg(target_os = "windows")]
        {
            let _ = self.plugin_host.virtual_drive_manager.clear();
        }
        self.plugin_host.remote_file.clear_account_state();
        if !user_id.is_empty() {
            crate::services::micloud::clear_cached_cloud_tokens(&self.config.data_dir, user_id);
            crate::services::micloud::clear_cached_cloud_snapshot(&self.config.data_dir, user_id);
        }
        crate::continuity::discovery::endpoint_cache::clear_account_endpoints(&root);
    }

    /// 退出登录: 清除内存与数据库中的小米账号凭证。
    /// 设备身份 (keys) 保留, 下次登录复用同一设备, 避免重复注册。
    pub(crate) fn logout(self: &Arc<Self>) -> i32 {
        let app = self;
        let mut status = 0;
        // 退出只撤销与清除资源，即使事务门禁中毒仍等待并执行清理；不读取损坏的凭据。
        app.account.credential_update.teardown(|_| {
            // 使旧登录会话及其身份引导结果失效，避免退登后重新安装凭证。
            app.account.bootstrap_epoch.invalidate();
            app.account
                .session_generation
                .fetch_add(1, Ordering::AcqRel);
            app.account
                .committed_cloud_write
                .teardown(|committed| *committed = None);
            crate::services::notify_trans::mipush_cloud::deactivate_account_session(
                &app.plugin_host.notify_trans.cloud,
            );
            self.stop_unified_service();
            app.account.same_account_hash.teardown(|hash| *hash = None);
            let credential_poisoned = app.account.credential.is_poisoned();
            let mut old_credential = None;
            app.account.credential.teardown(|current| {
                if credential_poisoned {
                    let _ = current.take();
                } else {
                    old_credential = current.take();
                }
            });
            if let Err(error) = app.sdk_host.replace_account(None) {
                tracing::warn!(%error, "宿主身份状态已隔离，继续清除账号资源");
            }
            let _ = app.sdk_host.set_assignment(None);
            let _ = app.configure_business_owners();
            if let Err(error) = app.engine.notify_host_changed() {
                tracing::warn!(%error, "SDK 退登身份快照刷新失败");
            }
            let owner = old_credential
                .map(|old| old.user_id)
                .or_else(|| self.account_cache_owner());
            self.clear_account_session(owner.as_deref().unwrap_or(""));
            app.transport.client.mark_logged_out();
            self.account_changed();
            status = match app.account.vault.clear(&app.account.db) {
                Ok(()) => {
                    *app.last_error.lock() = None;
                    0
                }
                Err(error) => {
                    self.set_last_error(format!("clear xiaomi credential failed: {error}"));
                    -1
                }
            };
        });
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_token(user_id: &str, suffix: &str) -> ServiceToken {
        ServiceToken {
            sid: XIAOMI_ACCOUNT_SID.into(),
            user_id: user_id.into(),
            service_token: format!("tok-{suffix}"),
            c_user_id: format!("c-{suffix}"),
            ssecurity: format!("sec-{suffix}"),
            pass_token: Some(format!("pass-{suffix}")),
            user_name: Some(user_id.into()),
        }
    }

    #[test]
    fn cloud_content_restrictions_are_shared_only_within_one_account_generation() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open_for_test(dir.path()).unwrap();
        let uid = "fixture-cloud-user";
        runtime
            .install_credential(fixture_token(uid, "a"), false)
            .unwrap();
        let first = runtime.account_session_generation();
        let access = |generation| {
            runtime
                .cloud_client_for_generation(uid, generation)
                .unwrap();
            runtime.account.cloud_content.lock().unwrap().1.clone()
        };
        let old = access(first);
        assert!(Arc::ptr_eq(&old, &access(first)));
        runtime.logout();
        runtime
            .install_credential(fixture_token(uid, "b"), false)
            .unwrap();
        let current = access(runtime.account_session_generation());
        assert!(!Arc::ptr_eq(&old, &current));
        assert!(runtime.cloud_client_for_generation(uid, first).is_none());
        runtime.shutdown_daemon_runtime();
    }

    #[test]
    fn unconfirmed_snapshot_does_not_consume_a_newer_local_write_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::open_for_test(dir.path()).unwrap();
        let uid = "example-write-order-user";
        runtime
            .install_credential(fixture_token(uid, "order"), false)
            .unwrap();
        let generation = runtime.account_session_generation();

        let mut original = crate::services::micloud::CloudSnapshot {
            user_id: uid.into(),
            ..Default::default()
        };
        original.transfers.push(Default::default());
        assert!(runtime.commit_cloud_snapshot(uid, generation, 1, 1, &original));

        let mut unconfirmed = original.clone();
        unconfirmed.sync_errors.content_unconfirmed = true;
        assert!(!runtime.commit_cloud_snapshot(uid, generation, 1, 3, &unconfirmed));

        let mut cleared = unconfirmed;
        cleared.sync_errors.content_unconfirmed = false;
        cleared.transfers.clear();
        assert!(runtime.commit_cloud_snapshot(uid, generation, 1, 2, &cleared));
        let disk = crate::services::micloud::load_cached_cloud_snapshot(dir.path(), uid).unwrap();
        assert!(disk.transfers.is_empty());
        runtime.shutdown_daemon_runtime();
    }

    #[test]
    fn install_login_bumps_generation_on_first_login_and_rejects_concurrent_stale_login() {
        let dir = std::env::temp_dir().join(format!(
            "runtime-account-gen-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = Runtime::open_for_test(&dir).unwrap();

        let initial_gen = runtime.account_session_generation();
        // 首次登录（None -> Some）必须推进代次，确保并发在途的另一笔登录提交被原子拒绝。
        runtime
            .install_login(initial_gen, fixture_token("fixture-user-a", "a"))
            .expect("首次登录应成功");
        let after_first = runtime.account_session_generation();
        assert_eq!(after_first, initial_gen + 1);
        assert_eq!(
            runtime.current_credential().unwrap().user_id,
            "fixture-user-a"
        );

        let err = runtime
            .install_login(initial_gen, fixture_token("fixture-user-b", "b"))
            .expect_err("使用旧代次的并发登录必须被拒绝");
        assert!(err.to_string().contains("登录请求已失效"));
        assert_eq!(
            runtime.current_credential().unwrap().user_id,
            "fixture-user-a"
        );

        // 切换账号（Some(a) -> Some(b)）同样推进代次。
        runtime
            .install_login(after_first, fixture_token("fixture-user-b", "b"))
            .expect("携带最新代次切换账号应成功");
        assert_eq!(runtime.account_session_generation(), after_first + 1);
        assert_eq!(
            runtime.current_credential().unwrap().user_id,
            "fixture-user-b"
        );

        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_for_test_uses_memory_vault_and_skips_identity_bootstrap() {
        let dir = std::env::temp_dir().join(format!(
            "runtime-test-isolation-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = Runtime::open_for_test(&dir).unwrap();
        assert!(runtime.account.skip_identity_bootstrap);

        let gen = runtime.account_session_generation();
        runtime
            .install_login(gen, fixture_token("fixture-isolated-user", "iso"))
            .expect("内存凭据库保存应成功且不触碰系统密钥环");
        assert_eq!(runtime.is_logged_in(), 1);
        // install_credential_locked 仅执行一次 invalidate（0 -> 1）；
        // 跳过外部身份引导时 schedule_identity_bootstrap 不调用 begin()，因此停留在代次 1。
        assert!(runtime.account.bootstrap_epoch.is_current(1));
        assert_eq!(runtime.logout(), 0);
        assert_eq!(runtime.is_logged_in(), 0);

        runtime.shutdown_daemon_runtime();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
