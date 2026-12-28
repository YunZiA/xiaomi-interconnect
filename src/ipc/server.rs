//! 守护进程侧 IPC 服务端。
//!
//! 服务端通过唯一的 [`AppClient`] 委托执行全部业务请求，不复制任何领域逻辑；
//! 同时负责客户端握手、领域变更推送、互传确认令牌表管理以及生命周期广播。

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::application_api::{
    AppClient, AppError, AppResult, ConfirmationReply, LoginSession, MiShareSendMode, QrLoginSession,
};
use crate::application_events::Domain;
use crate::runtime::{Runtime, runtime_build_id};

use super::framing::{read_frame, write_frame};
use super::protocol::{
    BoolSettingKey, ClientRole, CloudSimpleOp, RpcRequest, RpcResponse, ServerEvent, WireMessage,
};
use super::transport::{IpcListener, IpcStream};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

struct ConnectedClient {
    role: ClientRole,
    tx: mpsc::UnboundedSender<WireMessage>,
}

/// 单条 IPC 连接持有的扫码登录会话表，消除取消/断开与启动之间的竞态窗口。
#[derive(Default)]
struct ConnectionQrSessions {
    closed: bool,
    active: HashMap<u64, Arc<QrLoginSession>>,
    cancelled_before_start: HashSet<u64>,
}

impl ConnectionQrSessions {
    /// 登记新启动的扫码会话；若连接已关闭或该会话已被提前取消则立即取消并返回 `false`。
    fn register_start(&mut self, session_id: u64, session: Arc<QrLoginSession>) -> bool {
        if self.closed || self.cancelled_before_start.remove(&session_id) {
            session.cancel();
            return false;
        }
        if let Some(prev) = self.active.insert(session_id, session) {
            prev.cancel();
        }
        true
    }

    fn get(&self, session_id: u64) -> Option<Arc<QrLoginSession>> {
        if self.closed {
            return None;
        }
        self.active.get(&session_id).cloned()
    }

    fn finish(&mut self, session_id: u64) {
        self.active.remove(&session_id);
        self.cancelled_before_start.remove(&session_id);
    }

    /// 取消指定扫码会话；若尚未登记启动则记录占位，防止迟到的启动请求继续执行。
    fn cancel(&mut self, session_id: u64) {
        if let Some(session) = self.active.remove(&session_id) {
            session.cancel();
        } else if !self.closed {
            self.cancelled_before_start.insert(session_id);
        }
    }

    /// 连接断开时标记关闭并立即取消该连接下全部在途扫码会话。
    fn close_all(&mut self) {
        self.closed = true;
        self.cancelled_before_start.clear();
        let sessions: Vec<Arc<QrLoginSession>> = self.active.drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.cancel();
        }
    }
}

/// 待决互传接收确认令牌表的内部状态，与关闭标志共用同一把锁以消除退出竞态。
#[derive(Default)]
struct PendingConfirmationsState {
    closed: bool,
    replies: HashMap<String, ConfirmationReply>,
}

/// 待决互传接收确认令牌表，由服务端统一收口生命周期。
#[derive(Default)]
struct PendingConfirmations {
    state: Mutex<PendingConfirmationsState>,
}

impl PendingConfirmations {
    fn register_prompt(&self, prompt_id: String, reply: ConfirmationReply) {
        let rejected = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.closed {
                Some(reply)
            } else {
                guard.replies.insert(prompt_id, reply);
                None
            }
        };
        if let Some(handle) = rejected {
            let _ = handle.decide(false);
        }
    }

    fn decide_prompt(&self, prompt_id: &str, accepted: bool) -> bool {
        let reply = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replies.remove(prompt_id)
        };
        reply.is_some_and(|handle| handle.decide(accepted))
    }

    fn cancel_prompt(&self, prompt_id: &str) {
        let reply = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replies.remove(prompt_id)
        };
        if let Some(handle) = reply {
            let _ = handle.decide(false);
        }
    }

    /// 标记令牌表已关闭并立即拒绝全部尚未应答的待决令牌，避免发送端干等超时。
    fn cancel_all(&self) {
        let replies: Vec<ConfirmationReply> = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.closed = true;
            guard.replies.drain().map(|(_, reply)| reply).collect()
        };
        for handle in replies {
            let _ = handle.decide(false);
        }
    }
}

struct ServerState {
    runtime: Arc<Runtime>,
    client: AppClient,
    on_activate_ui: Arc<dyn Fn() + Send + Sync>,
    on_shutdown: Arc<dyn Fn() + Send + Sync>,
    confirmations: PendingConfirmations,
    connections: Mutex<HashMap<u64, ConnectedClient>>,
    /// 无活跃主界面连接时暂存的访达互传路径；必须始终在持有 `connections` 锁后再加锁。
    pending_mishare_send: Mutex<Option<Vec<PathBuf>>>,
    next_conn_id: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
}

impl ServerState {
    fn state_sync_fields(
        &self,
    ) -> (
        u64,
        Option<String>,
        i32,
        PathBuf,
        crate::i18n::LanguagePreference,
    ) {
        let account_generation = self.client.account().generation();
        let current_uid = self
            .runtime
            .current_credential()
            .filter(|_| self.runtime.is_logged_in() == 1)
            .map(|cred| cred.user_id);
        let history_ttl_seconds = self.runtime.get_history_ttl_seconds();
        let mishare_save_dir = self.client.transfer().save_dir();
        let language = self.runtime.language();
        (
            account_generation,
            current_uid,
            history_ttl_seconds,
            mishare_save_dir,
            language,
        )
    }

    fn build_hello_ack(&self) -> WireMessage {
        let (account_generation, current_uid, history_ttl_seconds, mishare_save_dir, language) =
            self.state_sync_fields();
        WireMessage::HelloAck {
            build_id: runtime_build_id().to_string(),
            data_dir: self.runtime.config.data_dir.clone(),
            account_generation,
            current_uid,
            history_ttl_seconds,
            mishare_save_dir,
            language,
            server_pid: std::process::id(),
        }
    }

    fn build_state_sync(&self) -> ServerEvent {
        let (account_generation, current_uid, history_ttl_seconds, mishare_save_dir, language) =
            self.state_sync_fields();
        ServerEvent::StateSync {
            account_generation,
            current_uid,
            history_ttl_seconds,
            mishare_save_dir,
            language,
        }
    }
    fn enqueue_or_broadcast_open_mishare_send(&self, paths: Vec<PathBuf>) {
        // 固定加锁顺序：先 `connections` 后 `pending_mishare_send`，避免与新 UI 连接竞争导致丢失投递。
        let guard = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pending = self
            .pending_mishare_send
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut delivered = false;
        for conn in guard.values() {
            if conn.role == ClientRole::Ui
                && conn
                    .tx
                    .send(WireMessage::Event(ServerEvent::OpenMiShareSend {
                        paths: paths.clone(),
                    }))
                    .is_ok()
            {
                delivered = true;
            }
        }
        if delivered {
            *pending = None;
        } else {
            *pending = Some(paths);
        }
    }
}

/// 守护进程本地 IPC 服务句柄。
pub(crate) struct IpcServer {
    state: Arc<ServerState>,
}

impl IpcServer {
    /// 绑定本地 IPC 端点并在共享 Tokio 运行时上启动监听循环。
    pub(crate) fn start(
        runtime: Arc<Runtime>,
        on_activate_ui: Arc<dyn Fn() + Send + Sync>,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Arc<Self>> {
        let rt = crate::host::async_rt::shared_runtime();
        let listener = {
            // `tokio::net` 监听器绑定需要活跃反应器上下文，显式进入共享运行时以兼容同步启动线程。
            let _enter = rt.enter();
            IpcListener::bind(&runtime.config.data_dir)?
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let client = AppClient::new(Arc::clone(&runtime));
        let state = Arc::new(ServerState {
            runtime,
            client,
            on_activate_ui,
            on_shutdown,
            confirmations: PendingConfirmations::default(),
            connections: Mutex::new(HashMap::new()),
            pending_mishare_send: Mutex::new(None),
            next_conn_id: AtomicU64::new(1),
            shutdown_tx,
        });

        let accept_state = Arc::clone(&state);
        rt.spawn(async move {
            run_accept_loop(accept_state, listener, shutdown_rx).await;
        });

        Ok(Arc::new(Self { state }))
    }

    /// 是否至少存在一个活跃的桌面主界面客户端连接。
    pub(crate) fn has_ui_client(&self) -> bool {
        let guard = self
            .state
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .values()
            .any(|conn| conn.role == ClientRole::Ui && !conn.tx.is_closed())
    }

    /// 向全部已连接的主界面客户端广播置前激活信号；至少送达一个界面客户端时返回 `true`。
    pub(crate) fn broadcast_activate_window(&self) -> bool {
        let guard = self
            .state
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut delivered = false;
        for conn in guard.values() {
            if conn.role == ClientRole::Ui
                && conn
                    .tx
                    .send(WireMessage::Event(ServerEvent::ActivateWindow))
                    .is_ok()
            {
                delivered = true;
            }
        }
        delivered
    }

    /// 向已连接主界面投递访达互传文件列表（若无界面连接则暂存至首个 `--ui` 连入后投递）并触发唤醒。
    pub(crate) fn dispatch_open_mishare_send(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.state.enqueue_or_broadcast_open_mishare_send(paths);
        (self.state.on_activate_ui)();
    }

    /// 向全部已连接客户端广播守护进程退出通知。
    pub(crate) fn broadcast_shutdown(&self) {
        let guard = self
            .state
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for conn in guard.values() {
            let _ = conn.tx.send(WireMessage::Event(ServerEvent::Shutdown));
        }
    }

    /// 登记一个待用户确认的互传接收提示，供弹窗进程通过 RPC 回传决策。
    pub(crate) fn register_prompt(&self, prompt_id: String, reply: ConfirmationReply) {
        self.state.confirmations.register_prompt(prompt_id, reply);
    }

    /// 取消并拒绝尚未应答的互传接收提示。
    pub(crate) fn cancel_prompt(&self, prompt_id: &str) {
        self.state.confirmations.cancel_prompt(prompt_id);
    }

    /// 关闭确认令牌表并立即拒绝全部待决互传接收提示（fail-closed）。
    pub(crate) fn cancel_all_prompts(&self) {
        self.state.confirmations.cancel_all();
    }

    /// 返回服务端内部持有的唯一 [`AppClient`]，供集成测试安装服务端测试驱动。
    #[cfg(test)]
    pub(crate) fn client(&self) -> &AppClient {
        &self.state.client
    }

    /// 停止监听循环、立即拒绝全部待决互传令牌并通知全部连接任务收尾退出。
    pub(crate) fn stop(&self) {
        self.state.confirmations.cancel_all();
        let _ = self.state.shutdown_tx.send(true);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_accept_loop(
    state: Arc<ServerState>,
    mut listener: IpcListener,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let conn_state = Arc::clone(&state);
                        let conn_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            handle_connection(conn_state, stream, conn_shutdown).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC 服务端接受连接失败");
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
    // 退出循环后释放 `listener`，在 Unix 平台自动清理已绑定的 socket 文件。
}

async fn handle_connection(
    state: Arc<ServerState>,
    stream: IpcStream,
    mut server_shutdown_rx: watch::Receiver<bool>,
) {
    let (mut reader, mut writer) = stream.into_split();

    let hello = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame::<_, WireMessage>(&mut reader)).await {
        Ok(Ok(Some(WireMessage::Hello { build_id, role }))) => {
            tracing::debug!(client_build_id = %build_id, ?role, "IPC 客户端完成 Hello 握手");
            role
        }
        Ok(Ok(Some(_))) => {
            tracing::warn!("IPC 客户端首帧非 Hello，关闭连接");
            return;
        }
        Ok(Ok(None)) => return,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "IPC 读取握手帧失败");
            return;
        }
        Err(_) => {
            tracing::warn!("IPC 客户端握手超时");
            return;
        }
    };

    let ack = state.build_hello_ack();
    if let Err(err) = write_frame(&mut writer, &ack).await {
        tracing::debug!(error = %err, "IPC 发送 HelloAck 失败");
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<WireMessage>();
    let conn_id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let cloud_writer_epoch = state.client.allocate_cloud_writer_epoch();
    let pending_mishare_send = {
        let mut guard = state
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            conn_id,
            ConnectedClient {
                role: hello,
                tx: tx.clone(),
            },
        );
        if hello == ClientRole::Ui {
            state
                .pending_mishare_send
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        } else {
            None
        }
    };
    if let Some(paths) = pending_mishare_send {
        let _ = tx.send(WireMessage::Event(ServerEvent::OpenMiShareSend { paths }));
    }

    let (conn_closed_tx, conn_closed_rx) = watch::channel(false);
    let (writer_failed_tx, mut writer_failed_rx) = watch::channel(false);

    // 独立写任务，串行刷出所有应答与事件帧；单条响应帧超限时回退错误响应而不中断连接。
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match write_frame(&mut writer, &msg).await {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    tracing::warn!(error = %err, "IPC 响应帧序列化或体积超限");
                    if let WireMessage::Response { id, .. } = msg {
                        let fallback = WireMessage::Response {
                            id,
                            result: Err(AppError::Internal("response_too_large".into())),
                        };
                        if let Err(fallback_err) = write_frame(&mut writer, &fallback).await {
                            tracing::debug!(error = %fallback_err, "IPC 写入超限兜底应答失败，断开连接");
                            writer_failed_tx.send_replace(true);
                            break;
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "IPC 写端 I/O 失败，断开连接");
                    writer_failed_tx.send_replace(true);
                    break;
                }
            }
        }
    });

    let _interactive_lease = matches!(hello, ClientRole::Ui | ClientRole::ConfirmWindow)
        .then(|| state.runtime.enter_interactive_client());

    // 主界面与确认弹窗角色订阅全部领域变更；断开时随 `conn_closed_tx` 自动退出。
    let pusher_task = matches!(hello, ClientRole::Ui | ClientRole::ConfirmWindow).then(|| {
        let push_state = Arc::clone(&state);
        let push_tx = tx.clone();
        let push_closed = conn_closed_rx.clone();
        tokio::spawn(async move {
            run_domain_pusher(push_state, push_tx, push_closed).await;
        })
    });

    let login_sessions: Arc<Mutex<HashMap<u64, LoginSession>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let qr_sessions: Arc<Mutex<ConnectionQrSessions>> =
        Arc::new(Mutex::new(ConnectionQrSessions::default()));

    loop {
        tokio::select! {
            biased;
            changed = server_shutdown_rx.changed() => {
                if changed.is_err() || *server_shutdown_rx.borrow() {
                    break;
                }
            }
            changed = writer_failed_rx.changed() => {
                if changed.is_err() || *writer_failed_rx.borrow() {
                    break;
                }
            }
            frame = read_frame::<_, WireMessage>(&mut reader) => {
                match frame {
                    Ok(Some(WireMessage::Request { id, op, trace })) => {
                        use crate::host::logging::Stage;
                        let trace = op.received_trace(trace, conn_id as u128);
                        let req_state = Arc::clone(&state);
                        let req_tx = tx.clone();
                        let req_sessions = Arc::clone(&login_sessions);
                        let req_qr_sessions = Arc::clone(&qr_sessions);
                        tokio::spawn(trace.scope(async move {
                            let timer = super::observation::RequestTimer::start(trace, Stage::Server);
                            let result = dispatch_request(
                                req_state,
                                req_sessions,
                                req_qr_sessions,
                                cloud_writer_epoch,
                                op,
                            )
                            .await;
                            let result = timer.finish(result);
                            let _ = req_tx.send(WireMessage::Response { id, result });
                        }));
                    }
                    Ok(Some(_)) => {
                        tracing::debug!("IPC 服务端忽略客户端发送的非 Request 帧");
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::debug!(error = %err, "IPC 连接读取失败，断开客户端");
                        break;
                    }
                }
            }
        }
    }

    // 连接断开、窗口关闭或守护进程退出时，立即中止该连接下的全部在途扫码会话。
    qr_sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .close_all();

    let _ = conn_closed_tx.send(true);
    {
        let mut guard = state
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&conn_id);
    }
    drop(tx);
    if let Some(task) = pusher_task {
        task.abort();
    }
    let _ = writer_task.await;
    // `_interactive_lease` 在函数退出时自动释放，最后一个交互窗口断开后由 `IdleMemoryCoordinator`
    // 统一执行缓存收缩、空闲页归还及 4 秒尾部补回收。
}

async fn run_domain_pusher(
    state: Arc<ServerState>,
    tx: mpsc::UnboundedSender<WireMessage>,
    mut closed_rx: watch::Receiver<bool>,
) {
    let mut sub_account = state.client.subscribe(Domain::Account);
    let mut sub_device = state.client.subscribe(Domain::Device);
    let mut sub_clipboard = state.client.subscribe(Domain::Clipboard);
    let mut sub_transfer = state.client.subscribe(Domain::Transfer);
    let mut sub_mirror = state.client.subscribe(Domain::Mirror);
    let mut sub_notification = state.client.subscribe(Domain::Notification);
    let mut sub_relay = state.client.subscribe(Domain::Relay);
    let mut sub_ring = state.client.subscribe(Domain::Ring);
    let mut sub_hotspot = state.client.subscribe(Domain::Hotspot);
    let mut sub_settings = state.client.subscribe(Domain::Settings);
    let mut sub_updater = state.client.subscribe(Domain::Updater);

    loop {
        let changed = tokio::select! {
            biased;
            res = closed_rx.changed() => {
                if res.is_err() || *closed_rx.borrow() {
                    break;
                }
                continue;
            }
            res = sub_account.changed() => res.ok().map(|_| {
                let _ = sub_account.take_tasks();
                (Domain::Account, None)
            }),
            res = sub_device.changed() => res.ok().map(|_| {
                let _ = sub_device.take_tasks();
                (Domain::Device, None)
            }),
            res = sub_clipboard.changed() => res.ok().map(|_| {
                let _ = sub_clipboard.take_tasks();
                (Domain::Clipboard, None)
            }),
            res = sub_transfer.changed() => res.ok().map(|_| {
                let tasks = sub_transfer.take_tasks();
                (Domain::Transfer, tasks)
            }),
            res = sub_mirror.changed() => res.ok().map(|_| {
                let _ = sub_mirror.take_tasks();
                (Domain::Mirror, None)
            }),
            res = sub_notification.changed() => res.ok().map(|_| {
                let _ = sub_notification.take_tasks();
                (Domain::Notification, None)
            }),
            res = sub_relay.changed() => res.ok().map(|_| {
                let _ = sub_relay.take_tasks();
                (Domain::Relay, None)
            }),
            res = sub_ring.changed() => res.ok().map(|_| {
                let _ = sub_ring.take_tasks();
                (Domain::Ring, None)
            }),
            res = sub_hotspot.changed() => res.ok().map(|_| {
                let _ = sub_hotspot.take_tasks();
                (Domain::Hotspot, None)
            }),
            res = sub_settings.changed() => res.ok().map(|_| {
                let _ = sub_settings.take_tasks();
                (Domain::Settings, None)
            }),
            res = sub_updater.changed() => res.ok().map(|_| {
                let _ = sub_updater.take_tasks();
                (Domain::Updater, None)
            }),
        };

        let Some((domain, tasks)) = changed else {
            break;
        };

        if tx
            .send(WireMessage::Event(ServerEvent::DomainChanged {
                domain,
                tasks,
            }))
            .is_err()
        {
            break;
        }

        if matches!(domain, Domain::Account | Domain::Settings)
            && tx
                .send(WireMessage::Event(state.build_state_sync()))
                .is_err()
        {
            break;
        }
    }
}

async fn run_blocking_rpc<T, F>(work: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> AppResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(crate::host::logging::Trace::inherit(work))
        .await
        .map_err(|err| {
            if err.is_cancelled() {
                AppError::Cancelled
            } else {
                AppError::Internal("ipc_blocking_worker".into())
            }
        })?
}

async fn dispatch_request(
    state: Arc<ServerState>,
    login_sessions: Arc<Mutex<HashMap<u64, LoginSession>>>,
    qr_sessions: Arc<Mutex<ConnectionQrSessions>>,
    cloud_writer_epoch: u64,
    op: RpcRequest,
) -> AppResult<RpcResponse> {
    let client = state.client.clone();
    match op {
        RpcRequest::ReadDomain {
            domain,
            tasks,
            history,
        } => {
            let update = run_blocking_rpc(move || client.read_domain(domain, tasks, history)).await?;
            Ok(RpcResponse::Update(update))
        }

        // 账号领域
        RpcRequest::AccountSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.account().snapshot())).await?;
            Ok(RpcResponse::AccountState(snapshot))
        }
        RpcRequest::AccountRefreshProfile => {
            run_blocking_rpc(move || {
                client.account().refresh_profile();
                Ok(())
            })
            .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::AccountLogout => {
            client.account().logout().await?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::AccountLoggedOut {
                account_generation,
                current_uid,
            })
        }
        RpcRequest::AccountLoginSubmit {
            session_id,
            generation,
            action,
            account,
            secret,
            remember,
        } => {
            if generation != client.account().generation() {
                return Err(AppError::Cancelled);
            }
            let session = {
                let mut guard = login_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .entry(session_id)
                    .or_insert_with(|| client.account().login_session())
                    .clone()
            };
            let outcome = session.submit(action, account, secret, remember).await?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::LoginOutcome {
                outcome,
                account_generation,
                current_uid,
            })
        }
        RpcRequest::AccountQrLoginStart {
            session_id,
            generation,
        } => {
            if generation != client.account().generation() {
                return Err(AppError::Cancelled);
            }
            let session = Arc::new(client.account().qr_login_session());
            let registered = qr_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .register_start(session_id, Arc::clone(&session));
            if !registered {
                return Err(AppError::Cancelled);
            }
            match session.start().await {
                Ok(challenge) => Ok(RpcResponse::QrCodeChallenge {
                    image_bytes: challenge.image_bytes.to_vec(),
                    image_format: challenge.image_format,
                    expires_in: challenge.expires_in,
                }),
                Err(err) => {
                    qr_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .finish(session_id);
                    Err(err)
                }
            }
        }
        RpcRequest::AccountQrLoginWait {
            session_id,
            generation,
        } => {
            if generation != client.account().generation() {
                qr_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .cancel(session_id);
                return Err(AppError::Cancelled);
            }
            let Some(session) = qr_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session_id)
            else {
                return Err(AppError::Cancelled);
            };
            let result = session.wait_for_authentication().await;
            qr_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finish(session_id);
            let outcome = result?;
            let (account_generation, current_uid, _, _, _) = state.state_sync_fields();
            Ok(RpcResponse::QrWaitOutcome {
                outcome,
                account_generation,
                current_uid,
            })
        }
        RpcRequest::AccountQrLoginCancel { session_id } => {
            qr_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .cancel(session_id);
            Ok(RpcResponse::Unit)
        }
        RpcRequest::AccountMigrateSavedLogin => {
            client.account().migrate_saved_login().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::AccountLoadSavedLoginMetadata => {
            let (account, remember) =
                run_blocking_rpc(move || Ok(client.account().load_saved_login_metadata())).await?;
            Ok(RpcResponse::SavedLoginMetadata { account, remember })
        }
        RpcRequest::AccountLoadSavedLoginCredentials => {
            let (account, secret, remember) =
                client.account().load_saved_login_credentials().await?;
            Ok(RpcResponse::SavedLoginCredentials {
                account,
                secret,
                remember,
            })
        }
        RpcRequest::AccountForgetSavedPassword { account } => {
            client.account().forget_saved_password(account).await?;
            Ok(RpcResponse::Unit)
        }

        // 设备领域
        RpcRequest::DeviceRefresh => {
            client.device().refresh().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::DeviceCloudPeers { target, change } => {
            let options = client.device().cloud_peer_options(target, change).await?;
            Ok(RpcResponse::CloudPeerOptions(options))
        }
        RpcRequest::DeviceSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.device().snapshot())).await?;
            Ok(RpcResponse::DeviceState(snapshot))
        }

        // 剪贴板领域
        RpcRequest::ClipboardHistoryPage(read) => {
            let page = run_blocking_rpc(move || client.clipboard().history_page(read)).await?;
            Ok(RpcResponse::ClipboardState(page))
        }
        RpcRequest::ClipboardWriteText { text } => {
            client.clipboard().write_text(text).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::ClipboardCopyItem { item } => {
            client.clipboard().copy_item(item).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::ClipboardToggleFavorite { id } => {
            client.clipboard().toggle_favorite(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::ClipboardDeleteRecord { id } => {
            client.clipboard().delete_record(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::ClipboardClearHistory => {
            client.clipboard().clear_history().await?;
            Ok(RpcResponse::Unit)
        }

        // 互传领域
        RpcRequest::TransferSendFiles { target, paths } => {
            let accepted = client.transfer().send_files(target, paths, MiShareSendMode::Auto).await?;
            Ok(RpcResponse::AcceptedTransfers { ids: accepted.ids })
        }
        RpcRequest::TransferSendDirect { target, paths, device_mode, account_generation } => {
            let mode = MiShareSendMode::P2pOnly { device_mode, account_generation };
            let accepted = client.transfer().send_files(Some(target), paths, mode).await?;
            Ok(RpcResponse::AcceptedTransfers { ids: accepted.ids })
        }
        RpcRequest::TransferList => {
            let items = run_blocking_rpc(move || Ok(client.transfer().list())).await?;
            Ok(RpcResponse::Transfers(items))
        }
        RpcRequest::TransferTask { id } => {
            let item = run_blocking_rpc(move || Ok(client.transfer().task(&id))).await?;
            Ok(RpcResponse::TransferTask(item))
        }
        RpcRequest::TransferClear => {
            client.transfer().clear().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::TransferCancel { id } => {
            client.transfer().cancel(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::TransferRemove { id } => {
            client.transfer().remove(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::TransferReplyReceivePrompt {
            prompt_id,
            accepted,
        } => {
            let decided = state.confirmations.decide_prompt(&prompt_id, accepted);
            Ok(RpcResponse::Bool(decided))
        }

        // 投屏领域
        RpcRequest::MirrorSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.mirror().snapshot())).await?;
            Ok(RpcResponse::MirrorSnapshot(snapshot))
        }
        RpcRequest::MirrorOpenScreen { device, ip } => {
            client.mirror().open_screen(device, ip).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorStopDevice { device, ip } => {
            client.mirror().stop_device(device, ip).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorCloseSession { id } => {
            client.mirror().close_session(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorNavigate { id, command } => {
            client.mirror().navigate(id, command).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorRequestIdr { id } => {
            client.mirror().request_idr(id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorSetAudioRouting { id, on_pc } => {
            client.mirror().set_audio_routing(id, on_pc).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorQueryRecentApps { device } => {
            client.mirror().query_recent_apps(device).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::MirrorOpenApp { device, package } => {
            client.mirror().open_app(device, package).await?;
            Ok(RpcResponse::Unit)
        }

        // 远程文件领域
        RpcRequest::RemoteFileStatus => {
            let states = client.remote_file().status().await?;
            Ok(RpcResponse::RemoteFileDevices(states))
        }
        RpcRequest::RemoteFileStatusSnapshot => {
            let states = client.remote_file().status_snapshot().await?;
            Ok(RpcResponse::RemoteFileDevices(states))
        }
        RpcRequest::RemoteFileConnect { device } => {
            let (device_id, states) = client.remote_file().connect(&device).await?;
            Ok(RpcResponse::RemoteFileConnected { device_id, states })
        }
        RpcRequest::RemoteFileList { device, path } => {
            let (path, entries) = client.remote_file().list(&device, &path).await?;
            Ok(RpcResponse::RemoteFileListed { path, entries })
        }
        RpcRequest::RemoteFileCategory { id, category } => {
            let entries =
                run_blocking_rpc(move || client.remote_file().category(&id, category)).await?;
            Ok(RpcResponse::RemoteFileEntries(entries))
        }
        RpcRequest::RemoteFileSearch { id, query } => {
            let entries = client.remote_file().search(id, query).await?;
            Ok(RpcResponse::RemoteFileEntries(entries))
        }
        RpcRequest::RemoteFileMkdir { id, path } => {
            client.remote_file().mkdir(id, path).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::RemoteFileRename {
            id,
            source,
            destination,
        } => {
            client
                .remote_file()
                .rename(id, source, destination)
                .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::RemoteFileDelete { id, path, is_dir } => {
            client.remote_file().delete(id, path, is_dir).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::RemoteFileDownload { id, path, dir } => {
            let saved = client.remote_file().download(id, path, dir).await?;
            Ok(RpcResponse::Path(saved))
        }
        RpcRequest::RemoteFileUpload { id, path, dir } => {
            let remote = client.remote_file().upload(&id, &path, &dir).await?;
            Ok(RpcResponse::Text(remote))
        }
        RpcRequest::RemoteFileMountOpen { id } => {
            let mount_path = client.remote_file().mount_open(id).await?;
            Ok(RpcResponse::Text(mount_path))
        }
        RpcRequest::RemoteFileWriteback { url, path } => {
            client.remote_file().writeback(url, path).await?;
            Ok(RpcResponse::Unit)
        }

        // 通知与中继领域
        RpcRequest::NotificationHistoryPage(read) => {
            let page = run_blocking_rpc(move || client.notification().history_page(read)).await?;
            Ok(RpcResponse::NotificationState(page))
        }
        RpcRequest::NotificationRelay => {
            let relay = run_blocking_rpc(move || Ok(client.notification().relay())).await?;
            Ok(RpcResponse::RelayState(relay))
        }
        RpcRequest::NotificationDelete { ids } => {
            client.notification().delete(ids).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::NotificationClear => {
            client.notification().clear().await?;
            Ok(RpcResponse::Unit)
        }

        // 查找响铃领域
        RpcRequest::RingSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.ring().snapshot())).await?;
            Ok(RpcResponse::RingState(snapshot))
        }
        RpcRequest::RingStart { device_id, name } => {
            client.ring().start(device_id, name).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::RingStop { device_id } => {
            client.ring().stop(device_id).await?;
            Ok(RpcResponse::Unit)
        }

        // 便携热点领域
        RpcRequest::HotspotSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.hotspot().snapshot())).await?;
            Ok(RpcResponse::HotspotState(snapshot))
        }
        RpcRequest::HotspotSetEnabled { device_id, enabled } => {
            client.hotspot().set_enabled(device_id, enabled).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::HotspotConnectWifi { device_id } => {
            client.hotspot().connect_wifi(device_id).await?;
            Ok(RpcResponse::Unit)
        }

        // 云服务领域
        RpcRequest::CloudLoadSnapshot { uid } => {
            let snapshot = run_blocking_rpc(move || Ok(client.cloud().load_snapshot(&uid))).await?;
            Ok(RpcResponse::CloudSnapshotOpt(snapshot))
        }
        RpcRequest::CloudSaveSnapshot {
            uid,
            generation,
            write_seq,
            snapshot,
        } => {
            run_blocking_rpc(move || {
                client
                    .cloud()
                    .session_with_generation(&uid, generation)
                    .save_snapshot_with_order(Arc::new(snapshot), cloud_writer_epoch, write_seq);
                Ok(())
            })
            .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::CloudAuthorize { uid, generation, action } => {
            let models = client.cloud().session_with_generation(&uid, generation).authorize(action).await?;
            Ok(RpcResponse::CloudAuthorized(models))
        }
        RpcRequest::CloudSync {
            uid,
            generation,
            previous,
        } => {
            let snapshot = client
                .cloud()
                .session_with_generation(&uid, generation)
                .sync(previous)
                .await?;
            Ok(RpcResponse::CloudSnapshot(snapshot))
        }
        RpcRequest::CloudSendFindCommand {
            uid,
            generation,
            device,
            command,
        } => {
            client
                .cloud()
                .session_with_generation(&uid, generation)
                .send_find_command(device, command)
                .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::CloudRefreshFindDevice {
            uid,
            generation,
            device,
        } => {
            let updated = client
                .cloud()
                .session_with_generation(&uid, generation)
                .refresh_find_device(device)
                .await?;
            Ok(RpcResponse::CloudFindDevice(updated))
        }
        RpcRequest::CloudSaveNote {
            scope,
            uid,
            generation,
            existing,
            subject,
            content,
            folder_id,
        } => {
            let note = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .save_note(existing, subject, content, folder_id)
                .await?;
            Ok(RpcResponse::CloudNote(note))
        }
        RpcRequest::CloudUpdateTodo {
            scope,
            uid,
            generation,
            item,
            title,
            done,
        } => {
            let todo = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .update_todo(item, title, done)
                .await?;
            Ok(RpcResponse::CloudTodo(todo))
        }
        RpcRequest::CloudDownloadMedia {
            scope,
            uid,
            generation,
            media,
            dir,
        } => {
            let (path, task) = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .download_media(media, dir)
                .await?;
            Ok(RpcResponse::CloudDownloadedMedia { path, task })
        }
        RpcRequest::CloudUploadMedia {
            scope,
            uid,
            generation,
            paths,
            album_id,
        } => {
            let (tasks, albums, media) = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope)
                .upload_media(paths, album_id)
                .await?;
            Ok(RpcResponse::CloudUploadedMedia {
                tasks,
                albums,
                media,
            })
        }
        RpcRequest::CloudSimpleCommand {
            scope,
            uid,
            generation,
            op,
        } => {
            let session = client
                .cloud()
                .session_with_generation(&uid, generation)
                .with_content_scope(scope);
            match op {
                CloudSimpleOp::CreateAlbum { name } => {
                    Ok(RpcResponse::CloudAlbum(session.create_album(name).await?))
                }
                CloudSimpleOp::DeleteAlbum { id, tag } => {
                    session.delete_album(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::DeleteMedia { id, tag } => {
                    session.delete_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::RecoverMedia { id, tag } => {
                    session.recover_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::PurgeMedia { id, tag } => {
                    session.purge_media(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::GetNoteDetail { id } => {
                    Ok(RpcResponse::CloudNote(session.get_note_detail(id).await?))
                }
                CloudSimpleOp::GetNoteImage { id } => {
                    Ok(RpcResponse::Text(session.get_note_image(id).await?))
                }
                CloudSimpleOp::GetMediaThumbnail { id } => {
                    Ok(RpcResponse::Text(session.get_media_thumbnail(id).await?))
                }
                CloudSimpleOp::UploadNoteImage { data } => {
                    Ok(RpcResponse::Text(session.upload_note_image(data).await?))
                }
                CloudSimpleOp::DeleteNoteOrFolder { id, tag } => {
                    session.delete_note_or_folder(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::CreateNoteFolder { name } => Ok(RpcResponse::CloudNoteFolder(
                    session.create_note_folder(name).await?,
                )),
                CloudSimpleOp::RestoreNote { id } => {
                    session.restore_note(id).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::PurgeNoteOrFolder { id, tag } => {
                    session.purge_note_or_folder(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
                CloudSimpleOp::CreateTodo { title } => {
                    Ok(RpcResponse::CloudTodo(session.create_todo(title).await?))
                }
                CloudSimpleOp::DeleteTodo { id, tag } => {
                    session.delete_todo(id, tag).await?;
                    Ok(RpcResponse::Unit)
                }
            }
        }

        // 设置领域
        RpcRequest::SettingsSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.settings().snapshot())).await?;
            Ok(RpcResponse::SettingsState(snapshot))
        }
        RpcRequest::SettingsEnrolNewMacbook { account_generation } => {
            client.settings().enrol_new_macbook(account_generation).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsDeviceJoinCode => {
            Ok(RpcResponse::DeviceJoinCode(client.settings().device_join_code().await?))
        }
        RpcRequest::SettingsCheckJoinCode { scope } => {
            Ok(RpcResponse::Bool(client.settings().is_join_code_current(scope).await?))
        }
        RpcRequest::SettingsSetDeviceMode { mode } => {
            client.settings().set_device_mode(mode).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetTransferPreferences { mode, preferences } => {
            client.settings().set_transfer_preferences(mode, preferences).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetWifiDirectMode { mode, direct_mode } => {
            client
                .settings()
                .set_wifi_direct_mode(mode, direct_mode)
                .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetNetworkAdvanced { mode, advanced } => {
            client
                .settings()
                .set_network_advanced_settings(mode, advanced)
                .await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetBool { key, value } => {
            let settings = client.settings();
            match key {
                BoolSettingKey::Notifications => settings.set_notifications(value).await?,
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
                BoolSettingKey::ClipboardSync => settings.set_clipboard_sync_enabled(value).await?,
            }
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetHistoryTtl { seconds } => {
            client.settings().set_history_ttl(seconds).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetDeviceName { name } => {
            client.settings().set_device_name(name).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetMishareSaveDir { path } => {
            client.settings().set_mishare_save_dir(path).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SettingsSetLanguage { language } => {
            client.settings().set_language(language).await?;
            Ok(RpcResponse::Unit)
        }

        // 自动更新领域
        RpcRequest::UpdaterSnapshot => {
            let snapshot = run_blocking_rpc(move || Ok(client.updater().snapshot())).await?;
            Ok(RpcResponse::UpdaterState(snapshot))
        }
        RpcRequest::UpdaterSetChannel { channel } => {
            client.updater().set_channel(channel).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterSetAutoCheck { enabled } => {
            client.updater().set_auto_check(enabled).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterSetAutoDownload { enabled } => {
            client.updater().set_auto_download(enabled).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterIgnoreBuild { build_id } => {
            client.updater().ignore_build(build_id).await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterCheckNow => {
            client.updater().check_now().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterStartDownload => {
            client.updater().start_download().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterCancelDownload => {
            client.updater().cancel_download().await?;
            Ok(RpcResponse::Unit)
        }
        RpcRequest::UpdaterApplyReady { reopen_ui } => {
            let outcome = client.updater().apply_ready(reopen_ui).await?;
            if outcome.restarting {
                (state.on_shutdown)();
            }
            Ok(RpcResponse::UpdaterApplied {
                restarting: outcome.restarting,
                opened_path: outcome.opened_path,
            })
        }

        // 系统控制
        RpcRequest::ActivateUi => {
            (state.on_activate_ui)();
            Ok(RpcResponse::Unit)
        }
        RpcRequest::OpenMiShareSend { paths } => {
            if !paths.is_empty() {
                state.enqueue_or_broadcast_open_mishare_send(paths);
                (state.on_activate_ui)();
            }
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SystemShutdown => {
            (state.on_shutdown)();
            Ok(RpcResponse::Unit)
        }
        RpcRequest::SystemRefreshFirewallCache => {
            crate::platform::firewall::invalidate_firewall_cache();
            state.runtime.changes.notify(Domain::Device);
            Ok(RpcResponse::Unit)
        }
        RpcRequest::DiagnosticsRunWifiSelfTest { include_stage2 } => {
            let report = client
                .diagnostics()
                .run_wifi_self_test(include_stage2)
                .await?;
            Ok(RpcResponse::WifiSelfTestReport(report))
        }
        RpcRequest::DiagnosticsCancelWifiSelfTest => {
            let report = client.diagnostics().cancel_wifi_self_test().await?;
            Ok(RpcResponse::WifiSelfTestReport(report))
        }
    }
}
