//! 守护进程侧 IPC 服务端。
//!
//! 服务端通过唯一的 [`AppClient`] 委托执行全部业务请求，不复制任何领域逻辑；
//! 同时负责客户端握手、领域变更推送、互传确认令牌表管理以及生命周期广播。

mod dispatch;

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::application_api::{
    AppClient, AppError, ConfirmationReply, LoginSession, QrLoginSession,
};
use crate::application_events::Domain;
use crate::host::lock_policy::LatchMutex;
use crate::runtime::{Runtime, runtime_build_id};

use super::framing::{read_frame, write_frame};
use super::protocol::{ClientRole, ServerEvent, WireMessage};
use super::transport::{IpcListener, IpcStream};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 外部互传多选并发进程的滑动防抖聚合窗口（合并 Windows 经典右键并发拉起的单文件请求）。
const DEFAULT_MISHARE_BATCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// 外部互传短窗口聚合的最长等待上限，避免连续输入无限推迟界面反馈。
const DEFAULT_MISHARE_BATCH_MAX_WAIT: Duration = Duration::from_millis(800);
/// 外部互传续传判定窗口：前一批刚投递后在此窗口内到达的后续批次标记为 `append = true`，
/// 避免多选溢出最长等待上限或冷启动分批时后批覆盖前批。
const DEFAULT_MISHARE_BATCH_CONTINUATION_WINDOW: Duration = Duration::from_millis(1500);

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
    state: LatchMutex<PendingConfirmationsState>,
}

impl PendingConfirmations {
    fn register_prompt(&self, prompt_id: String, reply: ConfirmationReply) {
        let rejected = self.state.with(|guard| {
            if guard.closed {
                Some(reply)
            } else {
                guard.replies.insert(prompt_id, reply);
                None
            }
        });
        if let Some(handle) = rejected {
            let _ = handle.decide(false);
        }
    }

    fn decide_prompt(&self, prompt_id: &str, accepted: bool) -> bool {
        let reply = self.state.with(|guard| guard.replies.remove(prompt_id));
        reply.is_some_and(|handle| handle.decide(accepted))
    }

    fn cancel_prompt(&self, prompt_id: &str) {
        let reply = self.state.with(|guard| guard.replies.remove(prompt_id));
        if let Some(handle) = reply {
            let _ = handle.decide(false);
        }
    }

    /// 标记令牌表已关闭并立即拒绝全部尚未应答的待决令牌，避免发送端干等超时。
    fn cancel_all(&self) {
        let replies: Vec<ConfirmationReply> = self.state.with(|guard| {
            guard.closed = true;
            guard.replies.drain().map(|(_, reply)| reply).collect()
        });
        for handle in replies {
            let _ = handle.decide(false);
        }
    }
}

/// 短窗口内正在聚合的外部互传文件路径批次（去重保序）。
struct MiShareSendBatch {
    paths: Vec<PathBuf>,
    seen: HashSet<PathBuf>,
    first_at: Instant,
    deadline: Instant,
    task_running: bool,
    /// 是否属于上一批刚投递后的续传批次。
    append: bool,
}

/// 活跃客户端连接表与待投递外部互传路径的单一事实源，合并于同一互斥锁下消除双锁序与投递竞态。
#[derive(Default)]
struct ClientRoutingTable {
    connections: HashMap<u64, ConnectedClient>,
    pending_mishare_send: Option<Vec<PathBuf>>,
    mishare_batch: Option<MiShareSendBatch>,
    /// 最近一次成功投递给在线 UI 的外部互传批次时间，用于续传窗口判定。
    last_mishare_batch_delivered_at: Option<Instant>,
}

struct ServerState {
    runtime: Arc<Runtime>,
    client: AppClient,
    on_activate_ui: Arc<dyn Fn() + Send + Sync>,
    on_shutdown: Arc<dyn Fn() + Send + Sync>,
    confirmations: PendingConfirmations,
    routing: LatchMutex<ClientRoutingTable>,
    next_conn_id: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
    mishare_batch_debounce: Duration,
    mishare_batch_max_wait: Duration,
    mishare_batch_continuation_window: Duration,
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

    /// 将外部互传文件列表合入短窗口聚合批次，并立即触发主界面唤醒。
    ///
    /// 窗口内到达的多条请求（如 Windows 经典右键多选并发拉起的进程）会按首次出现顺序去重合并，
    /// 到期后一次推送给在线主界面，或去重合并暂存至首个 `--ui` 连入后消费。
    pub(super) fn enqueue_open_mishare_send(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let non_empty: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if non_empty.is_empty() {
            return;
        }

        let should_spawn = self.routing.with(|routing| {
            let now = Instant::now();
            let is_continuation = routing.last_mishare_batch_delivered_at.is_some_and(|at| {
                now.saturating_duration_since(at) <= self.mishare_batch_continuation_window
            });
            let batch = routing.mishare_batch.get_or_insert_with(|| MiShareSendBatch {
                paths: Vec::new(),
                seen: HashSet::new(),
                first_at: now,
                deadline: now + self.mishare_batch_debounce,
                task_running: false,
                append: is_continuation,
            });
            for path in non_empty {
                if batch.seen.insert(path.clone()) {
                    batch.paths.push(path);
                }
            }
            let max_deadline = batch.first_at + self.mishare_batch_max_wait;
            batch.deadline = (now + self.mishare_batch_debounce).min(max_deadline);
            if batch.task_running {
                false
            } else {
                batch.task_running = true;
                true
            }
        });

        // 立即唤醒或冷启动主界面，避免白等防抖窗口。
        (self.on_activate_ui)();

        if should_spawn {
            let state = Arc::clone(self);
            let mut shutdown_rx = self.shutdown_tx.subscribe();
            crate::host::async_rt::shared_runtime().spawn(async move {
                loop {
                    let sleep_until = state.routing.with(|routing| {
                        let batch = routing.mishare_batch.as_ref()?;
                        let now = Instant::now();
                        (now < batch.deadline).then_some(batch.deadline)
                    });
                    if let Some(deadline) = sleep_until {
                        tokio::select! {
                            biased;
                            res = shutdown_rx.changed() => {
                                if res.is_err() || *shutdown_rx.borrow() {
                                    state.routing.with(|routing| routing.mishare_batch = None);
                                    return;
                                }
                            }
                            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                        }
                        continue;
                    }

                    let flushed = state.routing.with(|routing| {
                        let Some(batch) = routing.mishare_batch.take() else {
                            return Some(false);
                        };
                        let now = Instant::now();
                        if now < batch.deadline {
                            // 唤醒间隙有新文件顺延了防抖截止时间，放回继续等待。
                            routing.mishare_batch = Some(batch);
                            return None;
                        }
                        let paths = batch.paths;
                        let append = batch.append;
                        let mut delivered = false;
                        for conn in routing.connections.values() {
                            if conn.role == ClientRole::Ui
                                && conn
                                    .tx
                                    .send(WireMessage::Event(ServerEvent::OpenMiShareSend {
                                        paths: paths.clone(),
                                        append,
                                    }))
                                    .is_ok()
                            {
                                delivered = true;
                            }
                        }
                        if delivered {
                            routing.pending_mishare_send = None;
                            routing.last_mishare_batch_delivered_at = Some(now);
                        } else {
                            let pending = routing.pending_mishare_send.get_or_insert_with(Vec::new);
                            for path in paths {
                                if !pending.contains(&path) {
                                    pending.push(path);
                                }
                            }
                        }
                        Some(true)
                    });

                    match flushed {
                        Some(true) => {
                            (state.on_activate_ui)();
                            return;
                        }
                        Some(false) => return,
                        None => continue,
                    }
                }
            });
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
        Self::start_inner(
            runtime,
            on_activate_ui,
            on_shutdown,
            DEFAULT_MISHARE_BATCH_DEBOUNCE,
            DEFAULT_MISHARE_BATCH_MAX_WAIT,
            DEFAULT_MISHARE_BATCH_CONTINUATION_WINDOW,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_mishare_batch_window(
        runtime: Arc<Runtime>,
        on_activate_ui: Arc<dyn Fn() + Send + Sync>,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
        debounce: Duration,
        max_wait: Duration,
        continuation_window: Duration,
    ) -> io::Result<Arc<Self>> {
        Self::start_inner(
            runtime,
            on_activate_ui,
            on_shutdown,
            debounce,
            max_wait,
            continuation_window,
        )
    }

    fn start_inner(
        runtime: Arc<Runtime>,
        on_activate_ui: Arc<dyn Fn() + Send + Sync>,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
        mishare_batch_debounce: Duration,
        mishare_batch_max_wait: Duration,
        mishare_batch_continuation_window: Duration,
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
            routing: LatchMutex::new(ClientRoutingTable::default()),
            next_conn_id: AtomicU64::new(1),
            shutdown_tx,
            mishare_batch_debounce,
            mishare_batch_max_wait,
            mishare_batch_continuation_window,
        });

        let accept_state = Arc::clone(&state);
        rt.spawn(async move {
            run_accept_loop(accept_state, listener, shutdown_rx).await;
        });

        Ok(Arc::new(Self { state }))
    }

    /// 是否至少存在一个活跃的桌面主界面客户端连接。
    pub(crate) fn has_ui_client(&self) -> bool {
        self.state.routing.with(|routing| {
            routing
                .connections
                .values()
                .any(|conn| conn.role == ClientRole::Ui && !conn.tx.is_closed())
        })
    }

    /// 向全部已连接的主界面客户端广播置前激活信号；至少送达一个界面客户端时返回 `true`。
    pub(crate) fn broadcast_activate_window(&self) -> bool {
        self.state.routing.with(|routing| {
            let mut delivered = false;
            for conn in routing.connections.values() {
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
        })
    }

    /// 向全部已连接的主界面客户端广播投屏解锁主窗口保序守卫状态（`true` 开始 / `false` 结束）。
    pub(crate) fn broadcast_mirror_unlock_guard(&self, active: bool) {
        self.state.routing.with(|routing| {
            for conn in routing.connections.values() {
                if conn.role == ClientRole::Ui {
                    let _ = conn
                        .tx
                        .send(WireMessage::Event(ServerEvent::MirrorUnlockGuard {
                            active,
                        }));
                }
            }
        });
    }

    /// 向已连接主界面投递外部互传文件列表（经短窗口聚合后推送，无界面连接时暂存至首个 `--ui` 连入后消费）并触发唤醒。
    pub(crate) fn dispatch_open_mishare_send(&self, paths: Vec<PathBuf>) {
        self.state.enqueue_open_mishare_send(paths);
    }

    /// 向全部已连接客户端广播守护进程退出通知。
    pub(crate) fn broadcast_shutdown(&self) {
        self.state.routing.with(|routing| {
            for conn in routing.connections.values() {
                let _ = conn.tx.send(WireMessage::Event(ServerEvent::Shutdown));
            }
        });
    }

    /// 仅向已连接的主界面客户端（`ClientRole::Ui`）广播退出通知，不影响独立确认弹窗等其他客户端。
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn broadcast_ui_shutdown(&self) -> bool {
        self.state.routing.with(|routing| {
            let mut delivered = false;
            for conn in routing.connections.values() {
                if conn.role == ClientRole::Ui
                    && conn
                        .tx
                        .send(WireMessage::Event(ServerEvent::Shutdown))
                        .is_ok()
                {
                    delivered = true;
                }
            }
            delivered
        })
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

    let hello =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame::<_, WireMessage>(&mut reader))
            .await
        {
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
    state.routing.with(|routing| {
        routing.connections.insert(
            conn_id,
            ConnectedClient {
                role: hello,
                tx: tx.clone(),
            },
        );
        if hello == ClientRole::Ui {
            if let Some(paths) = routing.pending_mishare_send.take() {
                routing.last_mishare_batch_delivered_at = Some(Instant::now());
                // 冷启动竞态防护：UI 连入瞬间若已有尾批在聚合中，标记为续传追加而非覆盖，
                // 并在同一把锁内先入队首批，确保发送顺序严格先于后续刷出任务。
                if let Some(active) = routing.mishare_batch.as_mut() {
                    active.append = true;
                }
                let _ = tx.send(WireMessage::Event(ServerEvent::OpenMiShareSend {
                    paths,
                    append: false,
                }));
            }
        }
    });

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

    let login_sessions: Arc<LatchMutex<HashMap<u64, LoginSession>>> =
        Arc::new(LatchMutex::new(HashMap::new()));
    let qr_sessions: Arc<LatchMutex<ConnectionQrSessions>> =
        Arc::new(LatchMutex::new(ConnectionQrSessions::default()));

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
                            let result = dispatch::dispatch_request(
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
    qr_sessions.with(|sessions| sessions.close_all());

    let _ = conn_closed_tx.send(true);
    state.routing.with(|routing| {
        routing.connections.remove(&conn_id);
    });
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
