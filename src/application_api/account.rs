use super::{
    client::{AccountApi, ClientBackend},
    events::Domain,
    AccountState, AppClient, AppError, AppResult,
};
use crate::ipc::protocol::{RpcRequest, RpcResponse};
use crate::host::logging::{Operation, Trace};
use crate::services::micloud::{self, XiaomiLoginCredential};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

static NEXT_IPC_LOGIN_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_IPC_QR_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// 扫码登录二维码图像的编码格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum QrImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl From<micloud::QrImageFormat> for QrImageFormat {
    fn from(format: micloud::QrImageFormat) -> Self {
        match format {
            micloud::QrImageFormat::Png => Self::Png,
            micloud::QrImageFormat::Jpeg => Self::Jpeg,
            micloud::QrImageFormat::Webp => Self::Webp,
            micloud::QrImageFormat::Gif => Self::Gif,
        }
    }
}

/// 面向界面的扫码登录挑战信息，仅暴露二维码图像与有效期。
#[derive(Clone, Debug)]
pub(crate) struct QrCodeChallenge {
    pub image_bytes: Arc<[u8]>,
    pub image_format: QrImageFormat,
    #[allow(dead_code)]
    pub expires_in: std::time::Duration,
}

/// 扫码登录等待阶段面向界面的终态结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum QrWaitOutcome {
    Authenticated,
    Expired,
    Cancelled,
}

/// 扫码登录测试驱动返回的凭据负载，避免测试代码直接引用协议层凭据类型。
#[cfg(test)]
pub(crate) struct QrTestCredential {
    pub user_id: String,
    pub service_token: String,
    pub c_user_id: String,
    pub ssecurity: String,
    pub pass_token: String,
}

#[cfg(test)]
impl QrTestCredential {
    fn into_micloud_credential(self) -> XiaomiLoginCredential {
        XiaomiLoginCredential {
            user_id: self.user_id,
            service_token: self.service_token,
            c_user_id: self.c_user_id,
            ssecurity: self.ssecurity,
            pass_token: self.pass_token,
        }
    }
}

/// 扫码登录测试驱动在等待阶段返回的终态决策。
#[cfg(test)]
pub(crate) enum QrTestWaitDecision {
    Authenticated(QrTestCredential),
    Expired,
    Cancelled,
}

/// 供单元测试替换真实扫码网络交互的测试驱动接口。
#[cfg(test)]
pub(crate) trait QrLoginTestDriver: Send + Sync {
    fn start(
        &self,
        device_id: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>,
    >;
    fn wait(
        &self,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>,
    >;
}

/// 扫码会话提交阶段的状态机，与取消操作共用同一把互斥锁以消除提交竞态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QrCommitState {
    Active,
    Cancelled,
    Committed,
}

struct QrLoginSessionInner {
    client: AppClient,
    generation: u64,
    device_id: String,
    ipc_session_id: Option<u64>,
    cancel_tx: tokio::sync::watch::Sender<bool>,
    commit_state: Mutex<QrCommitState>,
    cancelled: AtomicBool,
    finished: AtomicBool,
    abort_handle: Mutex<Option<tokio::task::AbortHandle>>,
    qr_session: Mutex<Option<micloud::QrSession>>,
}

impl QrLoginSessionInner {
    fn ensure_active(&self) -> AppResult<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(AppError::Cancelled);
        }
        if let Some(ipc) = self.client.ipc_client() {
            if ipc.is_disconnected() || self.generation != ipc.account_generation() {
                return Err(AppError::Cancelled);
            }
            return Ok(());
        }
        let runtime = self.client.active_runtime()?;
        if self.generation != runtime.account_session_generation() {
            return Err(AppError::Cancelled);
        }
        Ok(())
    }

    #[cfg(test)]
    fn test_driver(&self) -> Option<Arc<dyn QrLoginTestDriver>> {
        self.client
            .qr_test_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn cancel(&self) {
        {
            let mut state = self
                .commit_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *state == QrCommitState::Active {
                *state = QrCommitState::Cancelled;
            }
        }
        let first_cancel = !self.cancelled.swap(true, Ordering::SeqCst);
        let _ = self.cancel_tx.send(true);
        let handle = self
            .abort_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.abort();
        }
        if first_cancel && !self.finished.load(Ordering::Acquire) {
            if let (Some(ipc), Some(session_id)) = (self.client.ipc_client(), self.ipc_session_id) {
                ipc.send_unawaited(RpcRequest::AccountQrLoginCancel { session_id });
            }
        }
    }

    /// 在阻塞提交事务中原子复查取消状态与账号代次，防止与 `cancel()` 交错落盘凭据。
    async fn commit_authenticated_credential(
        self: &Arc<Self>,
        cred: XiaomiLoginCredential,
    ) -> AppResult<()> {
        let inner = Arc::clone(self);
        self.client
            .run(move |rt| {
                let mut state = inner
                    .commit_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *state != QrCommitState::Active
                    || inner.generation != rt.account_session_generation()
                {
                    return Err(AppError::Cancelled);
                }
                inner
                    .client
                    .account()
                    .store_credential(&cred, inner.generation)?;
                *state = QrCommitState::Committed;
                Ok(())
            })
            .await
    }

    /// 登记后台任务中止句柄并等待结果；登记后立即复查取消标记以消除竞态窗口。
    async fn await_cancellable<T: Send + 'static>(
        &self,
        join: tokio::task::JoinHandle<AppResult<T>>,
    ) -> AppResult<T> {
        let abort_handle = join.abort_handle();
        {
            let mut guard = self
                .abort_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(prev) = guard.replace(abort_handle.clone()) {
                prev.abort();
            }
        }
        if self.cancelled.load(Ordering::SeqCst) {
            abort_handle.abort();
            let _ = self
                .abort_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            return Err(AppError::Cancelled);
        }

        let joined = join.await;
        let _ = self
            .abort_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();

        match joined {
            Ok(result) => {
                if self.cancelled.load(Ordering::SeqCst) {
                    Err(AppError::Cancelled)
                } else {
                    result
                }
            }
            Err(error) if error.is_cancelled() => Err(AppError::Cancelled),
            Err(_) => {
                tracing::error!("扫码登录后台任务异常退出");
                Err(AppError::Internal("worker_failed".into()))
            }
        }
    }

    /// 在共享异步运行时上启动真实扫码轮询任务。
    fn spawn_real_poll(
        &self,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> AppResult<tokio::task::JoinHandle<AppResult<micloud::QrPollOutcome>>> {
        let qr_session = self
            .qr_session
            .lock()
            .map_err(|_| AppError::Internal("qr_login_session".into()))?
            .take()
            .ok_or_else(|| AppError::Internal("qr_session_missing".into()))?;
        let device_id = self.device_id.clone();
        let trace = Trace::background(Operation::Login);
        Ok(crate::host::async_rt::spawn(trace.scope(async move {
            micloud::poll_qr_until_done(&qr_session, &device_id, cancel_rx)
                .await
                .map_err(AppError::from)
        })))
    }
}

/// 等待本地扫码会话取消信号（仅使用 `tokio::sync`，不依赖 Tokio 反应器上下文）。
async fn wait_for_local_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    let _ = cancel_rx.wait_for(|&cancelled| cancelled).await;
}

/// 单次扫码登录流程的独占句柄；释放时自动取消进行中的后台任务，不实现 `Clone`。
pub(crate) struct QrLoginSession {
    inner: Arc<QrLoginSessionInner>,
}

impl QrLoginSession {
    /// 向账号服务申请二维码挑战，在共享异步运行时执行并响应取消。
    pub(crate) fn start(
        &self,
    ) -> impl std::future::Future<Output = AppResult<QrCodeChallenge>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        async move {
            inner.ensure_active()?;

            #[cfg(test)]
            if let Some(driver) = inner.test_driver() {
                let challenge = driver.start(&inner.device_id).await?;
                inner.ensure_active()?;
                return Ok(challenge);
            }

            if let (Some(ipc), Some(session_id)) =
                (inner.client.ipc_client().cloned(), inner.ipc_session_id)
            {
                let mut cancel_rx = inner.cancel_tx.subscribe();
                let resp = tokio::select! {
                    biased;
                    _ = wait_for_local_cancel(&mut cancel_rx) => return Err(AppError::Cancelled),
                    resp = ipc.request_async(RpcRequest::AccountQrLoginStart {
                        session_id,
                        generation: inner.generation,
                    }) => resp,
                };
                return match resp {
                    Ok(RpcResponse::QrCodeChallenge {
                        image_bytes,
                        image_format,
                        expires_in,
                    }) => {
                        inner.ensure_active()?;
                        Ok(QrCodeChallenge {
                            image_bytes: Arc::from(image_bytes),
                            image_format,
                            expires_in,
                        })
                    }
                    Err(err) => {
                        inner.finished.store(true, Ordering::Release);
                        Err(err)
                    }
                    _ => {
                        inner.finished.store(true, Ordering::Release);
                        Err(AppClient::unexpected_ipc_response())
                    }
                };
            }

            let device_id = inner.device_id.clone();
            let inner_for_task = Arc::clone(&inner);
            let trace = Trace::background(Operation::Login);
            let join = crate::host::async_rt::spawn(trace.scope(async move {
                let session = micloud::create_qr_session(&device_id)
                    .await
                    .map_err(AppError::from)?;
                let challenge = QrCodeChallenge {
                    image_bytes: Arc::from(session.qr_image_bytes.as_slice()),
                    image_format: session.qr_image_format.into(),
                    expires_in: session.expires_in,
                };
                if let Ok(mut guard) = inner_for_task.qr_session.lock() {
                    *guard = Some(session);
                } else {
                    return Err(AppError::Internal("qr_login_session".into()));
                }
                Ok(challenge)
            }));

            let challenge = inner.await_cancellable(join).await?;
            inner.ensure_active()?;
            Ok(challenge)
        }
    }

    /// 等待手机端完成扫码确认；认证成功后写入运行时凭据，不修改已保存密码表单。
    pub(crate) fn wait_for_authentication(
        &self,
    ) -> impl std::future::Future<Output = AppResult<QrWaitOutcome>> + Send + 'static {
        let inner = Arc::clone(&self.inner);
        async move {
            inner.ensure_active()?;
            let mut cancel_rx = inner.cancel_tx.subscribe();

            #[cfg(test)]
            if let Some(driver) = inner.test_driver() {
                let decision = driver.wait(cancel_rx).await;
                inner.finished.store(true, Ordering::Release);
                let decision = decision?;
                if inner.cancelled.load(Ordering::SeqCst) {
                    return Err(AppError::Cancelled);
                }
                return match decision {
                    QrTestWaitDecision::Expired => Ok(QrWaitOutcome::Expired),
                    QrTestWaitDecision::Cancelled => Ok(QrWaitOutcome::Cancelled),
                    QrTestWaitDecision::Authenticated(cred) => {
                        inner.ensure_active()?;
                        let cred = cred.into_micloud_credential();
                        inner.commit_authenticated_credential(cred).await?;
                        Ok(QrWaitOutcome::Authenticated)
                    }
                };
            }

            if let (Some(ipc), Some(session_id)) =
                (inner.client.ipc_client().cloned(), inner.ipc_session_id)
            {
                let resp = tokio::select! {
                    biased;
                    _ = wait_for_local_cancel(&mut cancel_rx) => return Err(AppError::Cancelled),
                    resp = ipc.request_async(RpcRequest::AccountQrLoginWait {
                        session_id,
                        generation: inner.generation,
                    }) => resp,
                };
                inner.finished.store(true, Ordering::Release);
                if inner.cancelled.load(Ordering::SeqCst) {
                    return Err(AppError::Cancelled);
                }
                return match resp {
                    Ok(RpcResponse::QrWaitOutcome { outcome, .. }) => Ok(outcome),
                    Err(err) => Err(err),
                    _ => Err(AppClient::unexpected_ipc_response()),
                };
            }

            let join = inner.spawn_real_poll(cancel_rx)?;

            let outcome = inner.await_cancellable(join).await;
            inner.finished.store(true, Ordering::Release);
            let outcome = outcome?;
            match outcome {
                micloud::QrPollOutcome::Expired => Ok(QrWaitOutcome::Expired),
                micloud::QrPollOutcome::Cancelled => Ok(QrWaitOutcome::Cancelled),
                micloud::QrPollOutcome::Authenticated(cred) => {
                    inner.ensure_active()?;
                    inner.commit_authenticated_credential(cred).await?;
                    Ok(QrWaitOutcome::Authenticated)
                }
            }
        }
    }

    /// 幂等地取消当前扫码登录会话并中止在途异步任务。
    pub(crate) fn cancel(&self) {
        self.inner.cancel();
    }
}

impl Drop for QrLoginSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
enum LoginSessionBackend {
    InProcess(Arc<Mutex<micloud::PassportLoginSession>>),
    Ipc { session_id: u64 },
}

/// 一个弹窗持有一次登录流程。验证码挑战和会话 Cookie 只在后台任务中使用。
#[derive(Clone)]
pub(crate) struct LoginSession {
    client: AppClient,
    generation: u64,
    backend: LoginSessionBackend,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LoginAction {
    SignIn,
    Verify(String),
    Resend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum VerifyChannel {
    Sms,
    Email,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LoginOutcome {
    Authenticated,
    CodeSent {
        channel: VerifyChannel,
        cooldown_secs: u32,
        rate_limited: bool,
    },
}

impl LoginSession {
    pub(crate) async fn submit(
        &self,
        action: LoginAction,
        account: String,
        secret: String,
        remember: bool,
    ) -> AppResult<LoginOutcome> {
        if let LoginSessionBackend::Ipc { session_id } = self.backend {
            let ipc = self.client.ipc_client().ok_or(AppError::Cancelled)?;
            return match ipc
                .request_async(RpcRequest::AccountLoginSubmit {
                    session_id,
                    generation: self.generation,
                    action,
                    account,
                    secret,
                    remember,
                })
                .await?
            {
                RpcResponse::LoginOutcome { outcome, .. } => Ok(outcome),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        let session = self.clone();
        let state = match &self.backend {
            LoginSessionBackend::InProcess(state) => Arc::clone(state),
            LoginSessionBackend::Ipc { .. } => unreachable!(),
        };
        self.client
            .run(move |rt| {
                let mut guard = state
                    .lock()
                    .map_err(|_| AppError::Internal("login_session".into()))?;
                if session.generation != rt.account_session_generation() {
                    return Err(AppError::Cancelled);
                }
                let outcome = match action {
                    LoginAction::SignIn => guard.login_blocking(&account, &secret)?,
                    LoginAction::Verify(code) => guard.verify_code_blocking(&code)?,
                    LoginAction::Resend => match guard.send_code_blocking() {
                        Err(_) if !account.trim().is_empty() && !secret.is_empty() => {
                            guard.login_blocking(&account, &secret)?
                        }
                        result => result?,
                    },
                };
                match outcome {
                    micloud::LoginStepOutcome::Authenticated(cred) => {
                        let api = session.client.account();
                        api.store_credential(&cred, session.generation)?;
                        if let Err(error) =
                            api.save_login_credentials(account.trim(), &secret, remember)
                        {
                            tracing::warn!(%error, "无法在系统密钥环保存登录凭据");
                        }
                        Ok(LoginOutcome::Authenticated)
                    }
                    micloud::LoginStepOutcome::CodeSent {
                        cooldown_secs,
                        rate_limited,
                    } => {
                        let channel = match guard.channel {
                            Some(micloud::VerifyChannel::Email) => VerifyChannel::Email,
                            Some(micloud::VerifyChannel::Sms) | None => VerifyChannel::Sms,
                        };
                        Ok(LoginOutcome::CodeSent {
                            channel,
                            cooldown_secs,
                            rate_limited,
                        })
                    }
                }
            })
            .await
    }
}

impl AccountApi<'_> {
    pub(crate) fn login_session(&self) -> LoginSession {
        let backend = match &self.0.backend {
            ClientBackend::InProcess(_) => {
                LoginSessionBackend::InProcess(Arc::new(Mutex::new(micloud::PassportLoginSession::new())))
            }
            ClientBackend::Ipc(_) => LoginSessionBackend::Ipc {
                session_id: NEXT_IPC_LOGIN_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            },
        };
        LoginSession {
            client: self.0.clone(),
            generation: self.generation(),
            backend,
        }
    }

    pub(crate) fn qr_login_session(&self) -> QrLoginSession {
        let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(false);
        let ipc_session_id = self
            .0
            .ipc_client()
            .map(|_| NEXT_IPC_QR_SESSION_ID.fetch_add(1, Ordering::Relaxed));
        QrLoginSession {
            inner: Arc::new(QrLoginSessionInner {
                client: self.0.clone(),
                generation: self.generation(),
                device_id: self
                    .0
                    .runtime()
                    .map(|rt| rt.config.device_id.clone())
                    .unwrap_or_default(),
                ipc_session_id,
                cancel_tx,
                commit_state: Mutex::new(QrCommitState::Active),
                cancelled: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                abort_handle: Mutex::new(None),
                qr_session: Mutex::new(None),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_qr_test_driver(&self, driver: Arc<dyn QrLoginTestDriver>) {
        let mut guard = self
            .0
            .qr_test_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(driver);
    }

    #[cfg(test)]
    pub(crate) fn saved_credentials_load_count(&self) -> usize {
        self.0.saved_credentials_loads.load(Ordering::Acquire)
    }

    pub(crate) fn generation(&self) -> u64 {
        match &self.0.backend {
            ClientBackend::InProcess(rt) => rt.account_session_generation(),
            ClientBackend::Ipc(ipc) => ipc.account_generation(),
        }
    }

    pub(crate) fn snapshot(&self) -> AccountState {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::AccountSnapshot) {
                Ok(RpcResponse::AccountState(state)) => state,
                _ => AccountState {
                    logged_in: false,
                    account_user_id: String::new(),
                    account_nickname: String::new(),
                    account_avatar_path: None,
                },
            };
        }
        let runtime = self
            .0
            .runtime()
            .expect("AccountApi::snapshot 进程内路径缺少 Runtime");
        let logged_in = runtime.is_logged_in() == 1;
        let uid = runtime
            .current_credential()
            .filter(|_| logged_in)
            .map(|cred| cred.user_id)
            .unwrap_or_default();
        let (nickname, avatar) = self.0.profile.get(&uid);
        AccountState {
            logged_in,
            account_user_id: uid,
            account_nickname: nickname,
            account_avatar_path: avatar,
        }
    }

    /// 资料刷新独立于快照，后台请求结束后只唤醒账号订阅。
    pub(crate) fn refresh_profile(&self) {
        if let Some(ipc) = self.0.ipc_client() {
            let _ = ipc.request_blocking(RpcRequest::AccountRefreshProfile);
            return;
        }
        let runtime = self
            .0
            .runtime()
            .expect("AccountApi::refresh_profile 进程内路径缺少 Runtime");
        if let Some(credential) = runtime.current_credential() {
            let changes = runtime.changes.clone();
            self.0.profile.request(
                runtime.config.data_dir.clone(),
                credential.user_id,
                move || changes.notify(Domain::Account),
            );
        } else {
            self.0.profile.clear();
        }
    }

    pub(crate) async fn logout(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::AccountLogout).await? {
                RpcResponse::AccountLoggedOut { .. } => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0.run(|rt| Ok(rt.logout_account()?)).await
    }

    /// 登录握手与凭据提交在同一个后台任务内执行，不能把凭据写入换代后的账号。
    fn store_credential(&self, cred: &XiaomiLoginCredential, generation: u64) -> AppResult<()> {
        let runtime = self.0.active_runtime()?;
        runtime.install_login(
            generation,
            interconnect_core::sdk::identity_provider::ServiceToken {
                sid: crate::runtime::sync_state::XIAOMI_ACCOUNT_SID.into(),
                user_id: cred.user_id.clone(),
                service_token: cred.service_token.clone(),
                c_user_id: cred.c_user_id.clone(),
                ssecurity: cred.ssecurity.clone(),
                pass_token: (!cred.pass_token.is_empty()).then(|| cred.pass_token.clone()),
                user_name: Some(cred.user_id.clone()),
            },
        )?;
        if runtime.cross_device_flow_enabled() {
            if let Err(error) = runtime.start_unified_service() {
                runtime.set_last_error(format!("启动互联服务失败：{error}"));
            }
        }
        Ok(())
    }

    pub(crate) async fn migrate_saved_login(&self) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_async(RpcRequest::AccountMigrateSavedLogin).await? {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(|rt| Ok(micloud::migrate_saved_login(&rt.config.data_dir)?))
            .await
    }

    pub(crate) fn load_saved_login_metadata(&self) -> (String, bool) {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc.request_blocking(RpcRequest::AccountLoadSavedLoginMetadata) {
                Ok(RpcResponse::SavedLoginMetadata { account, remember }) => (account, remember),
                _ => (String::new(), false),
            };
        }
        micloud::load_saved_login_metadata(
            &self
                .0
                .runtime()
                .expect("AccountApi::load_saved_login_metadata 进程内路径缺少 Runtime")
                .config
                .data_dir,
        )
    }

    pub(crate) async fn load_saved_login_credentials(&self) -> AppResult<(String, String, bool)> {
        #[cfg(test)]
        {
            self.0
                .saved_credentials_loads
                .fetch_add(1, Ordering::AcqRel);
            let has_qr_test_driver = self
                .0
                .qr_test_driver
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some();
            if has_qr_test_driver {
                return Ok((String::new(), String::new(), false));
            }
        }
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::AccountLoadSavedLoginCredentials)
                .await?
            {
                RpcResponse::SavedLoginCredentials {
                    account,
                    secret,
                    remember,
                } => Ok((account, secret, remember)),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(|rt| Ok(micloud::load_saved_login_credentials(&rt.config.data_dir)))
            .await
    }

    pub(crate) async fn forget_saved_password(&self, account: String) -> AppResult<()> {
        if let Some(ipc) = self.0.ipc_client() {
            return match ipc
                .request_async(RpcRequest::AccountForgetSavedPassword { account })
                .await?
            {
                RpcResponse::Unit => Ok(()),
                _ => Err(AppClient::unexpected_ipc_response()),
            };
        }
        self.0
            .run(move |rt| {
                Ok(micloud::save_login_credentials(
                    &rt.config.data_dir,
                    account.trim(),
                    "",
                    false,
                )?)
            })
            .await
    }

    fn save_login_credentials(&self, account: &str, secret: &str, remember: bool) -> AppResult<()> {
        Ok(micloud::save_login_credentials(
            &self.0.active_runtime()?.config.data_dir,
            account,
            secret,
            remember,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_api::test_support::TestBackend;
    use std::time::Duration;

    struct GateQrDriver {
        release: Arc<tokio::sync::Notify>,
        entered_wait: Arc<tokio::sync::Notify>,
        decision: Mutex<Option<AppResult<QrTestWaitDecision>>>,
    }

    impl GateQrDriver {
        fn new(decision: AppResult<QrTestWaitDecision>) -> Self {
            Self {
                release: Arc::new(tokio::sync::Notify::new()),
                entered_wait: Arc::new(tokio::sync::Notify::new()),
                decision: Mutex::new(Some(decision)),
            }
        }
    }

    impl QrLoginTestDriver for GateQrDriver {
        fn start(
            &self,
            _device_id: &str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>,
        > {
            Box::pin(async {
                Ok(QrCodeChallenge {
                    image_bytes: Arc::from([0x89, b'P', b'N', b'G'].as_slice()),
                    image_format: QrImageFormat::Png,
                    expires_in: Duration::from_secs(120),
                })
            })
        }

        fn wait(
            &self,
            mut cancel_rx: tokio::sync::watch::Receiver<bool>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>,
        > {
            let release = Arc::clone(&self.release);
            let entered_wait = Arc::clone(&self.entered_wait);
            let decision = self
                .decision
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Ok(QrTestWaitDecision::Expired));
            Box::pin(async move {
                entered_wait.notify_one();
                tokio::select! {
                    _ = release.notified() => decision,
                    _ = cancel_rx.changed() => Ok(QrTestWaitDecision::Cancelled),
                }
            })
        }
    }

    fn fixture_credential() -> QrTestCredential {
        QrTestCredential {
            user_id: "fixture-user".into(),
            service_token: "fixture-service-token".into(),
            c_user_id: "fixture-c-user".into(),
            ssecurity: "fixture-ssecurity".into(),
            pass_token: "fixture-pass-token".into(),
        }
    }

    #[tokio::test]
    async fn qr_login_rejects_stale_credential_after_generation_mismatch() {
        let backend = TestBackend::new();
        let driver = Arc::new(GateQrDriver::new(Ok(QrTestWaitDecision::Authenticated(
            fixture_credential(),
        ))));
        let release = Arc::clone(&driver.release);
        let entered_wait = Arc::clone(&driver.entered_wait);

        let account = backend.client.account();
        account.set_qr_test_driver(driver);

        let session = account.qr_login_session();
        let challenge = session.start().await.unwrap();
        assert_eq!(challenge.image_format, QrImageFormat::Png);

        let wait_handle = tokio::spawn(session.wait_for_authentication());
        entered_wait.notified().await;

        account.logout().await.unwrap();
        release.notify_one();

        let result = tokio::time::timeout(Duration::from_secs(2), wait_handle)
            .await
            .expect("等待扫码登录结果超时")
            .expect("测试任务未正常返回");
        assert_eq!(result, Err(AppError::Cancelled));
        assert_eq!(backend.client.test_runtime().is_logged_in(), 0);
        assert!(backend.client.test_runtime().current_credential().is_none());
    }

    #[tokio::test]
    async fn qr_login_installs_service_token_with_pass_token_without_touching_saved_login() {
        let backend = TestBackend::new();
        let saved_login_path = backend
            .client
            .test_runtime()
            .config
            .data_dir
            .join("xiaomi/saved_login.json");
        std::fs::create_dir_all(saved_login_path.parent().unwrap()).unwrap();
        let original_saved_login = r#"{"account":"fixture-account","remember":true}"#;
        std::fs::write(&saved_login_path, original_saved_login).unwrap();

        let driver = Arc::new(GateQrDriver::new(Ok(QrTestWaitDecision::Authenticated(
            fixture_credential(),
        ))));
        driver.release.notify_one();

        let account = backend.client.account();
        account.set_qr_test_driver(driver);

        let session = account.qr_login_session();
        session.start().await.unwrap();
        let outcome = session.wait_for_authentication().await.unwrap();
        assert_eq!(outcome, QrWaitOutcome::Authenticated);

        assert_eq!(backend.client.test_runtime().is_logged_in(), 1);
        let installed = backend
            .client
            .test_runtime()
            .current_credential()
            .expect("应已安装扫码登录凭据");
        assert_eq!(installed.user_id, "fixture-user");
        assert_eq!(installed.service_token, "fixture-service-token");
        assert_eq!(installed.c_user_id, "fixture-c-user");
        assert_eq!(installed.ssecurity, "fixture-ssecurity");
        assert_eq!(installed.pass_token.as_deref(), Some("fixture-pass-token"));

        assert_eq!(
            account.load_saved_login_metadata(),
            ("fixture-account".into(), true)
        );
        assert_eq!(
            std::fs::read_to_string(&saved_login_path).unwrap(),
            original_saved_login
        );
        assert_eq!(account.saved_credentials_load_count(), 0);
    }

    #[tokio::test]
    async fn qr_login_cancel_and_drop_abort_in_flight_wait_immediately() {
        let backend = TestBackend::new();
        let account = backend.client.account();

        // 显式调用 cancel() 应立即取消在途等待任务。
        let driver_cancel = Arc::new(GateQrDriver::new(Ok(QrTestWaitDecision::Expired)));
        let entered_cancel = Arc::clone(&driver_cancel.entered_wait);
        account.set_qr_test_driver(driver_cancel);
        let session = account.qr_login_session();
        session.start().await.unwrap();
        let wait_future = session.wait_for_authentication();
        let wait_task = tokio::spawn(wait_future);
        entered_cancel.notified().await;
        session.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
            .await
            .expect("cancel() 后等待任务未及时结束")
            .expect("测试任务未正常返回");
        assert_eq!(result, Err(AppError::Cancelled));

        // 释放 QrLoginSession 句柄时 Drop 应同样立即取消在途等待任务。
        let driver_drop = Arc::new(GateQrDriver::new(Ok(QrTestWaitDecision::Expired)));
        let entered_drop = Arc::clone(&driver_drop.entered_wait);
        account.set_qr_test_driver(driver_drop);
        let session = account.qr_login_session();
        session.start().await.unwrap();
        let wait_task = tokio::spawn(session.wait_for_authentication());
        entered_drop.notified().await;
        drop(session);
        let result = tokio::time::timeout(Duration::from_secs(2), wait_task)
            .await
            .expect("Drop 后等待任务未及时结束")
            .expect("测试任务未正常返回");
        assert_eq!(result, Err(AppError::Cancelled));
    }

    #[tokio::test]
    async fn qr_login_cancel_during_commit_is_atomic_and_rejects_late_install() {
        let backend = TestBackend::new();
        let account = backend.client.account();

        // 1. 取消发生在进入提交闭包前：commit_state 已转为 Cancelled，提交必须返回 Cancelled 且不落盘凭据。
        let session = account.qr_login_session();
        session.cancel();
        let cred = fixture_credential().into_micloud_credential();
        let err = session
            .inner
            .commit_authenticated_credential(cred)
            .await
            .expect_err("取消后的提交必须被原子拒绝");
        assert_eq!(err, AppError::Cancelled);
        assert_eq!(backend.client.test_runtime().is_logged_in(), 0);
        assert!(backend.client.test_runtime().current_credential().is_none());

        // 2. 提交成功后状态转为 Committed，后续 cancel() 不覆盖已提交状态。
        let session2 = account.qr_login_session();
        let cred2 = fixture_credential().into_micloud_credential();
        session2
            .inner
            .commit_authenticated_credential(cred2)
            .await
            .expect("活跃会话提交应成功");
        session2.cancel();
        let state = *session2.inner.commit_state.lock().unwrap();
        assert_eq!(state, QrCommitState::Committed);
        assert_eq!(backend.client.test_runtime().is_logged_in(), 1);
    }
}
