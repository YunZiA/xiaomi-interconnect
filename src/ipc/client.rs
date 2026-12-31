//! 客户端侧全双工 IPC 连接驱动。
//!
//! 所有网络 I/O 运行在共享 Tokio 运行时的独立读写任务中：
//! - 异步请求路径（`request_async`）使用 `tokio::sync::oneshot`；
//! - 同步请求路径（`request_blocking`）使用 `std::sync::mpsc::sync_channel(1)`（带 30s 超时），
//!   绝不调用 `block_on`，确保在 GPUI 主线程、后台线程池及 Tokio 工作线程上均无死锁与 panic 风险。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::application_api::{AppError, AppResult, Update};
use crate::application_events::{Changes, Domain};
use crate::host::lock_policy::{CacheMutex, LatchMutex};
use crate::host::logging::{Stage, Trace};
use super::observation::RequestTimer;
use crate::runtime::runtime_build_id;

use super::framing::{read_frame, write_frame};
use super::protocol::{
    ClientRole, ExternalMiShareSend, RpcRequest, RpcResponse, ServerEvent, SettingsRpc, TypedRpc,
    WireMessage,
};
use super::transport::IpcStream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BLOCKING_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

enum PendingResponder {
    Async(oneshot::Sender<AppResult<RpcResponse>>),
    Blocking(std::sync::mpsc::SyncSender<AppResult<RpcResponse>>),
}

impl PendingResponder {
    fn resolve(self, result: AppResult<RpcResponse>) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(result);
            }
            Self::Blocking(tx) => {
                let _ = tx.send(result);
            }
        }
    }
}

struct CachedMeta {
    account_generation: u64,
    current_uid: Option<String>,
    history_ttl_seconds: i32,
    mishare_save_dir: PathBuf,
    language: crate::i18n::LanguagePreference,
}

fn reset_cached_meta(meta: &mut CachedMeta) {
    *meta = CachedMeta {
        account_generation: 0,
        current_uid: None,
        history_ttl_seconds: 0,
        mishare_save_dir: PathBuf::new(),
        language: crate::i18n::LanguagePreference::System,
    };
}

/// 驱动任务与客户端句柄共享的状态；不持有 `writer_tx`，确保最后一个 `Arc<IpcClient>` 释放时能自动断开。
struct IpcClientInner {
    changes: Arc<Changes>,
    pending: LatchMutex<HashMap<u64, PendingResponder>>,
    next_id: AtomicU64,
    meta: CacheMutex<CachedMeta, fn(&mut CachedMeta)>,
    data_dir: PathBuf,
    server_build_id: String,
    server_pid: u32,
    disconnected: AtomicBool,
    disconnected_tx: watch::Sender<bool>,
    shutdown_tx: watch::Sender<bool>,
    activate_notify: Notify,
    mirror_unlock_guard_queue: LatchMutex<VecDeque<bool>>,
    mirror_unlock_guard_notify: Notify,
    open_mishare_queue: LatchMutex<VecDeque<ExternalMiShareSend>>,
    open_mishare_notify: Notify,
}

impl IpcClientInner {
    fn remove_pending(&self, id: u64) {
        self.pending.with(|guard| {
            guard.remove(&id);
        });
    }

    fn resolve_response(&self, id: u64, result: AppResult<RpcResponse>) {
        let responder = self.pending.with(|guard| guard.remove(&id));
        if let Some(responder) = responder {
            responder.resolve(result);
        }
    }

    /// 以服务端权威代次更新缓存，配合单调保护避免迟到的旧 `StateSync` 回滚较新的账号状态。
    fn apply_authoritative_account_meta(
        meta: &mut CachedMeta,
        account_generation: u64,
        current_uid: Option<String>,
    ) {
        if account_generation >= meta.account_generation {
            meta.account_generation = account_generation;
            meta.current_uid = current_uid;
        }
    }

    fn handle_event(&self, event: ServerEvent) {
        match event {
            ServerEvent::DomainChanged { domain, tasks } => {
                if domain == Domain::Transfer {
                    if let Some(ids) = tasks {
                        for id in ids {
                            self.changes.transfer(&id);
                        }
                        return;
                    }
                }
                self.changes.notify(domain);
            }
            ServerEvent::StateSync {
                account_generation,
                current_uid,
                history_ttl_seconds,
                mishare_save_dir,
                language,
            } => {
                let mut meta = self.meta.lock();
                Self::apply_authoritative_account_meta(&mut meta, account_generation, current_uid);
                meta.history_ttl_seconds = history_ttl_seconds;
                meta.mishare_save_dir = mishare_save_dir;
                meta.language = language;
                #[cfg(not(test))]
                crate::i18n::set_language_preference(language);
            }
            ServerEvent::ActivateWindow => {
                self.activate_notify.notify_one();
            }
            ServerEvent::MirrorUnlockGuard { active } => {
                self.mirror_unlock_guard_queue
                    .with(|queue| queue.push_back(active));
                self.mirror_unlock_guard_notify.notify_one();
            }
            ServerEvent::OpenMiShareSend { paths, append } => {
                self.open_mishare_queue
                    .with(|queue| queue.push_back(ExternalMiShareSend { paths, append }));
                self.open_mishare_notify.notify_one();
            }
            ServerEvent::Shutdown => {
                self.shutdown_tx.send_replace(true);
            }
        }
    }

    fn refresh_meta_after_response(&self, hint: &RequestCacheHint, response: &RpcResponse) {
        match (hint, response) {
            (_, RpcResponse::AccountState(state)) => {
                let mut meta = self.meta.lock();
                meta.current_uid = (state.logged_in && !state.account_user_id.is_empty())
                    .then(|| state.account_user_id.clone());
            }
            (_, RpcResponse::SettingsState(state)) => {
                let mut meta = self.meta.lock();
                meta.history_ttl_seconds = state.history_ttl_seconds;
                if !state.mishare_save_dir.is_empty() {
                    meta.mishare_save_dir = PathBuf::from(&state.mishare_save_dir);
                }
                meta.language = state.language;
                #[cfg(not(test))]
                crate::i18n::set_language_preference(state.language);
            }
            (_, RpcResponse::Update(Update::Account(state))) => {
                let mut meta = self.meta.lock();
                meta.current_uid = (state.logged_in && !state.account_user_id.is_empty())
                    .then(|| state.account_user_id.clone());
            }
            (_, RpcResponse::Update(Update::Settings(state))) => {
                let mut meta = self.meta.lock();
                meta.history_ttl_seconds = state.history_ttl_seconds;
                if !state.mishare_save_dir.is_empty() {
                    meta.mishare_save_dir = PathBuf::from(&state.mishare_save_dir);
                }
                meta.language = state.language;
                #[cfg(not(test))]
                crate::i18n::set_language_preference(state.language);
            }
            (
                _,
                RpcResponse::LoginOutcome {
                    account_generation,
                    current_uid,
                    ..
                }
                | RpcResponse::QrWaitOutcome {
                    account_generation,
                    current_uid,
                    ..
                }
                | RpcResponse::AccountLoggedOut {
                    account_generation,
                    current_uid,
                },
            ) => {
                let mut meta = self.meta.lock();
                Self::apply_authoritative_account_meta(
                    &mut meta,
                    *account_generation,
                    current_uid.clone(),
                );
            }
            (RequestCacheHint::SettingsSetHistoryTtl(seconds), RpcResponse::Unit) => {
                let mut meta = self.meta.lock();
                meta.history_ttl_seconds = *seconds;
            }
            (RequestCacheHint::SettingsSetMishareSaveDir(path), RpcResponse::Unit) => {
                let mut meta = self.meta.lock();
                meta.mishare_save_dir = path.clone();
            }
            (RequestCacheHint::SettingsSetLanguage(language), RpcResponse::Unit) => {
                let mut meta = self.meta.lock();
                meta.language = *language;
                #[cfg(not(test))]
                crate::i18n::set_language_preference(*language);
            }
            _ => {}
        }
    }

    fn pop_open_mishare_send(&self) -> Option<ExternalMiShareSend> {
        self.open_mishare_queue.with(|queue| queue.pop_front())
    }

    fn mark_disconnected(&self) {
        let pending: Vec<PendingResponder> = self.pending.with(|guard| {
            self.disconnected.store(true, Ordering::Release);
            guard.drain().map(|(_, responder)| responder).collect()
        });
        for responder in pending {
            responder.resolve(Err(AppError::Cancelled));
        }
        self.disconnected_tx.send_replace(true);
    }
}

/// 跨进程守护进程客户端。
pub(crate) struct IpcClient {
    session_id: u128,
    /// 本地镜像的领域变更总线，收到服务端推送时直接触发对应订阅。
    pub(crate) changes: Arc<Changes>,
    inner: Arc<IpcClientInner>,
    writer_tx: mpsc::UnboundedSender<WireMessage>,
}

impl IpcClient {
    /// 异步连接到守护进程并完成 `Hello` / `HelloAck` 握手。
    ///
    /// 内部自动在共享 Tokio 运行时上建立连接与后台读写任务，可在任意异步执行器上调用。
    pub(crate) async fn connect(data_dir: &Path, role: ClientRole) -> io::Result<Arc<Self>> {
        let dir = data_dir.to_path_buf();
        crate::host::async_rt::shared_runtime()
            .spawn(async move { connect_on_shared_rt(dir, role).await })
            .await
            .map_err(|err| io::Error::other(format!("IPC 连接任务异常终止: {err}")))?
    }

    /// 同步连接到守护进程并完成握手（内部通过 `std::sync::mpsc` 等待，不调用 `block_on`）。
    pub(crate) fn connect_blocking(data_dir: &Path, role: ClientRole) -> io::Result<Arc<Self>> {
        let dir = data_dir.to_path_buf();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        crate::host::async_rt::shared_runtime().spawn(async move {
            let result = connect_on_shared_rt(dir, role).await;
            let _ = tx.send(result);
        });
        rx.recv_timeout(CONNECT_TIMEOUT).map_err(|err| match err {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                io::Error::new(io::ErrorKind::TimedOut, "连接本地 IPC 守护进程超时")
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                io::Error::new(io::ErrorKind::ConnectionAborted, "IPC 连接任务意外退出")
            }
        })?
    }

    /// 发起编译期强类型异步 RPC 请求；响应前照常刷新本地元数据缓存。
    pub(crate) async fn call_async<R: TypedRpc>(&self, req: R) -> AppResult<R::Output> {
        let resp = self.request_async(req.into()).await?;
        R::decode_response(resp)
    }

    /// 发起编译期强类型同步阻塞 RPC 请求（30 秒超时，不调用 `block_on`）。
    pub(crate) fn call_blocking<R: TypedRpc>(&self, req: R) -> AppResult<R::Output> {
        let resp = self.request_blocking(req.into())?;
        R::decode_response(resp)
    }

    /// 发起异步强类型 RPC 请求。
    pub(crate) async fn request_async(&self, op: RpcRequest) -> AppResult<RpcResponse> {
        let trace = op.trace(self.session_id);
        let timer = RequestTimer::start(trace, Stage::Client);
        timer.finish(trace.scope(self.await_response(op, trace)).await)
    }

    async fn await_response(&self, op: RpcRequest, trace: Trace) -> AppResult<RpcResponse> {
        let request_hint = RequestCacheHint::from_request(&op);
        let (tx, rx) = oneshot::channel();
        let id = self.register_and_send(op, trace, PendingResponder::Async(tx))?;
        match rx.await {
            Ok(result) => {
                if let Ok(ref resp) = result {
                    self.inner.refresh_meta_after_response(&request_hint, resp);
                }
                result
            }
            Err(_) => {
                self.inner.remove_pending(id);
                Err(AppError::Cancelled)
            }
        }
    }

    /// 发起无需等待应答的异步通知类 RPC 请求（非阻塞，可在 GPUI 主线程与 `Drop` 中安全调用）。
    ///
    /// 请求不写入 `pending` 表，服务端回传对应编号应答时由 `resolve_response` 自动忽略。
    pub(crate) fn send_unawaited(&self, op: impl Into<RpcRequest>) {
        if self.inner.disconnected.load(Ordering::Acquire) {
            return;
        }
        let op = op.into();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let trace = op.trace(self.session_id);
        trace.run(|| {
            if self.writer_tx.send(WireMessage::Request { id, op, trace: Some(trace) }).is_ok() {
                tracing::info!("单向请求已入队");
            } else {
                tracing::warn!("单向请求入队失败");
            }
        });
    }

    /// 发起同步阻塞强类型 RPC 请求（30 秒超时，不调用 `block_on`）。
    pub(crate) fn request_blocking(&self, op: RpcRequest) -> AppResult<RpcResponse> {
        let trace = op.trace(self.session_id);
        let timer = RequestTimer::start(trace, Stage::Client);
        timer.finish(trace.run(|| self.blocking_response(op, trace)))
    }

    fn blocking_response(&self, op: RpcRequest, trace: Trace) -> AppResult<RpcResponse> {
        let request_hint = RequestCacheHint::from_request(&op);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let id = self.register_and_send(op, trace, PendingResponder::Blocking(tx))?;
        match rx.recv_timeout(BLOCKING_REQUEST_TIMEOUT) {
            Ok(result) => {
                if let Ok(ref resp) = result {
                    self.inner.refresh_meta_after_response(&request_hint, resp);
                }
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.inner.remove_pending(id);
                Err(AppError::Timeout)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.inner.remove_pending(id);
                Err(AppError::Cancelled)
            }
        }
    }

    pub(crate) fn account_generation(&self) -> u64 {
        self.inner.meta.lock().account_generation
    }

    pub(crate) fn current_uid(&self) -> Option<String> {
        self.inner.meta.lock().current_uid.clone()
    }

    pub(crate) fn history_ttl_seconds(&self) -> i32 {
        self.inner.meta.lock().history_ttl_seconds
    }

    pub(crate) fn mishare_save_dir(&self) -> PathBuf {
        self.inner.meta.lock().mishare_save_dir.clone()
    }

    pub(crate) fn language(&self) -> crate::i18n::LanguagePreference {
        self.inner.meta.lock().language
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub(crate) fn server_build_id(&self) -> &str {
        &self.inner.server_build_id
    }

    pub(crate) fn server_pid(&self) -> u32 {
        self.inner.server_pid
    }

    /// 等待服务端推送下一次主窗口置前激活事件。
    pub(crate) async fn wait_activate_window(&self) {
        self.inner.activate_notify.notified().await;
    }

    /// 等待服务端推送下一次投屏解锁主窗口保序守卫状态变化（无丢失唤醒）。
    pub(crate) async fn wait_mirror_unlock_guard(&self) -> bool {
        loop {
            let notified = self.inner.mirror_unlock_guard_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(active) = self
                .inner
                .mirror_unlock_guard_queue
                .with(|queue| queue.pop_front())
            {
                return active;
            }
            notified.await;
        }
    }

    /// 等待服务端推送下一次外部互传待发送文件批次（无丢失唤醒）。
    pub(crate) async fn wait_open_mishare_send(&self) -> ExternalMiShareSend {
        loop {
            let notified = self.inner.open_mishare_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(send) = self.inner.pop_open_mishare_send() {
                return send;
            }
            notified.await;
        }
    }

    /// 等待服务端广播退出通知；若已收到则立即返回。
    pub(crate) async fn wait_shutdown(&self) {
        let mut rx = self.inner.shutdown_tx.subscribe();
        let _ = rx.wait_for(|&shutdown| shutdown).await;
    }

    /// 等待连接断开；若已断开则立即返回。
    pub(crate) async fn wait_disconnected(&self) {
        let mut rx = self.inner.disconnected_tx.subscribe();
        let _ = rx.wait_for(|&disconnected| disconnected).await;
    }

    /// 返回当前 IPC 连接是否已断开。
    pub(crate) fn is_disconnected(&self) -> bool {
        self.inner.disconnected.load(Ordering::Acquire)
    }

    fn register_and_send(
        &self,
        op: RpcRequest,
        trace: Trace,
        responder: PendingResponder,
    ) -> AppResult<u64> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let registered = self.inner.pending.with(|guard| {
            if self.inner.disconnected.load(Ordering::Acquire) {
                return false;
            }
            guard.insert(id, responder);
            true
        });
        if !registered {
            return Err(AppError::Cancelled);
        }

        if self
            .writer_tx
            .send(WireMessage::Request { id, op, trace: Some(trace) })
            .is_err()
        {
            self.inner.remove_pending(id);
            return Err(AppError::Cancelled);
        }
        Ok(id)
    }
}

enum RequestCacheHint {
    SettingsSetHistoryTtl(i32),
    SettingsSetMishareSaveDir(PathBuf),
    SettingsSetLanguage(crate::i18n::LanguagePreference),
    None,
}

impl RequestCacheHint {
    fn from_request(op: &RpcRequest) -> Self {
        match op {
            RpcRequest::Settings(SettingsRpc::SetHistoryTtl { seconds }) => {
                Self::SettingsSetHistoryTtl(*seconds)
            }
            RpcRequest::Settings(SettingsRpc::SetMishareSaveDir { path }) => {
                Self::SettingsSetMishareSaveDir(path.clone())
            }
            RpcRequest::Settings(SettingsRpc::SetLanguage { language }) => {
                Self::SettingsSetLanguage(*language)
            }
            _ => Self::None,
        }
    }
}

async fn connect_on_shared_rt(data_dir: PathBuf, role: ClientRole) -> io::Result<Arc<IpcClient>> {
    let stream = IpcStream::connect(&data_dir).await?;
    let (mut reader, mut writer) = stream.into_split();

    let hello = WireMessage::Hello {
        build_id: runtime_build_id().to_string(),
        role,
    };
    write_frame(&mut writer, &hello).await?;

    let ack = tokio::time::timeout(CONNECT_TIMEOUT, read_frame::<_, WireMessage>(&mut reader))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "等待 IPC HelloAck 超时"))??;

    let (
        server_build_id,
        ack_data_dir,
        account_generation,
        current_uid,
        history_ttl_seconds,
        mishare_save_dir,
        language,
        server_pid,
    ) = match ack {
        Some(WireMessage::HelloAck {
            build_id,
            data_dir,
            account_generation,
            current_uid,
            history_ttl_seconds,
            mishare_save_dir,
            language,
            server_pid,
        }) => (
            build_id,
            data_dir,
            account_generation,
            current_uid,
            history_ttl_seconds,
            mishare_save_dir,
            language,
            server_pid,
        ),
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC 服务端握手返回了非 HelloAck 帧",
            ));
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "IPC 服务端在握手完成前关闭了连接",
            ));
        }
    };

    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<WireMessage>();
    let (disconnected_tx, _disconnected_rx) = watch::channel(false);
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let changes = Arc::new(Changes::default());

    #[cfg(not(test))]
    crate::i18n::set_language_preference(language);

    let inner = Arc::new(IpcClientInner {
        changes: Arc::clone(&changes),
        pending: LatchMutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        meta: CacheMutex::with_repair(
            CachedMeta {
                account_generation,
                current_uid,
                history_ttl_seconds,
                mishare_save_dir,
                language,
            },
            "IPC 客户端状态缓存",
            reset_cached_meta as fn(&mut CachedMeta),
        ),
        data_dir: ack_data_dir,
        server_build_id,
        server_pid,
        disconnected: AtomicBool::new(false),
        disconnected_tx,
        shutdown_tx,
        activate_notify: Notify::new(),
        mirror_unlock_guard_queue: LatchMutex::new(VecDeque::new()),
        mirror_unlock_guard_notify: Notify::new(),
        open_mishare_queue: LatchMutex::new(VecDeque::new()),
        open_mishare_notify: Notify::new(),
    });

    // 单一全双工驱动任务：并发驱动读端与写端，任意一侧结束立即断开并唤醒全部在途请求。
    let driver_inner = Arc::clone(&inner);
    tokio::spawn(async move {
        let mut write_fut = Box::pin(async move {
            while let Some(msg) = writer_rx.recv().await {
                if write_frame(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
        });

        let read_inner = Arc::clone(&driver_inner);
        let mut read_fut = Box::pin(async move {
            while let Ok(Some(msg)) = read_frame::<_, WireMessage>(&mut reader).await {
                match msg {
                    WireMessage::Response { id, result } => {
                        read_inner.resolve_response(id, result);
                    }
                    WireMessage::Event(event) => {
                        read_inner.handle_event(event);
                    }
                    WireMessage::Hello { .. }
                    | WireMessage::HelloAck { .. }
                    | WireMessage::Request { .. } => {
                        tracing::debug!("IPC 客户端忽略未预期的线路消息");
                    }
                }
            }
        });

        tokio::select! {
            _ = &mut read_fut => {}
            _ = &mut write_fut => {}
        }

        driver_inner.mark_disconnected();
    });

    Ok(Arc::new(IpcClient {
        session_id: uuid::Uuid::new_v4().as_u128(),
        changes,
        inner,
        writer_tx,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authoritative_account_meta_ignores_stale_generation_rollback() {
        let mut meta = CachedMeta {
            account_generation: 3,
            current_uid: Some("fixture-new".into()),
            history_ttl_seconds: 3600,
            mishare_save_dir: PathBuf::new(),
            language: crate::i18n::LanguagePreference::System,
        };

        // 迟到的旧代次 StateSync 不得回滚较新的 account_generation 与 current_uid。
        IpcClientInner::apply_authoritative_account_meta(
            &mut meta,
            2,
            Some("fixture-old".into()),
        );
        assert_eq!(meta.account_generation, 3);
        assert_eq!(meta.current_uid.as_deref(), Some("fixture-new"));

        // 同代次或更新代次允许刷新。
        IpcClientInner::apply_authoritative_account_meta(&mut meta, 4, None);
        assert_eq!(meta.account_generation, 4);
        assert_eq!(meta.current_uid, None);
    }
}
