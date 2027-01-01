//! Windows 入站 KCP 单套接字用户态 UDP 分用器。
//!
//! Windows Winsock (`tcpip.sys`) 不会让同端口已 `connect(peer)` 的 `SO_REUSEADDR` UDP 套接字
//! 优先抢占未连接监听套接字的单播报文。若沿用 Linux/macOS 的“监听套接字 + 逐会话同端口已连接套接字”
//! 模型，对端 `sn >= 1` 后续报文仍会落入监听套接字并被首包校验丢弃，导致会话饿死超时。
//!
//! 本模块由单一监听 `Arc<UdpSocket>` 和轻量后台分用线程按对端 `SocketAddr` 路由入站数据报：
//! - 收到合法首包（`sn == 0`、`PUSH`）时立即登记 `routes[peer]` 并入队 `accept_queue`，
//!   后续微秒级紧随到达的 `sn = 1, 2...` 直接按序投递至该会话收件箱，无竞态丢包；
//! - 监听器提前 `Drop` 后，只要仍有已接受的活跃会话，分用线程继续为其收发；
//! - 当监听器与全部活跃会话均释放后，通过本机唤醒报文同步退出线程并立即释放端口。

use crate::util::lock_policy::LatchMutex;
use anyhow::Context;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 尚未被 `accept_next` 取走的新对端队列上限，防止伪造首包无界占用内存。
const MAX_PENDING_ACCEPTS: usize = 256;
/// 单会话入站数据报缓存上限，与 `XIAOMI_KCP_RECEIVE_WINDOW` 对齐；满载时尾部丢弃由 KCP 重传。
const MAX_INBOX_DATAGRAMS: usize = 4_096;
/// 分用线程等待 UDP 可读的兜底超时，确保即使唤醒包受阻也能在有界时间内退出。
const DEMUX_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug, Default)]
struct InboxState {
    queue: VecDeque<Vec<u8>>,
    fatal_error: Option<(io::ErrorKind, String)>,
    wake: Option<Arc<super::KcpWaitWake>>,
}

/// 单个已路由对端的有界入站数据报邮箱。
#[derive(Debug, Default)]
struct PeerInbox {
    state: Mutex<InboxState>,
    ready: Condvar,
}

impl PeerInbox {
    fn new() -> Self {
        Self::default()
    }

    fn set_wake(&self, wake: Option<Arc<super::KcpWaitWake>>) {
        let notify = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let has_pending = !state.queue.is_empty() || state.fatal_error.is_some();
            state.wake = wake.clone();
            if has_pending { wake } else { None }
        };
        if let Some(wake) = notify {
            wake.notify();
        }
    }

    fn has_pending(&self) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        !state.queue.is_empty() || state.fatal_error.is_some()
    }

    fn push(&self, datagram: Vec<u8>) {
        let wake = {
            let Ok(mut state) = self.state.lock() else {
                tracing::error!("KCP 会话收件箱锁已毒化，丢弃入站数据报");
                return;
            };
            if state.queue.len() < MAX_INBOX_DATAGRAMS {
                state.queue.push_back(datagram);
                self.ready.notify_one();
                state.wake.clone()
            } else {
                None
            }
        };
        if let Some(wake) = wake {
            wake.notify();
        }
    }

    fn fail(&self, kind: io::ErrorKind, message: String) {
        let wake = {
            let Ok(mut state) = self.state.lock() else {
                tracing::error!("KCP 会话收件箱锁已毒化，无法写入致命错误");
                return;
            };
            if state.fatal_error.is_none() {
                state.fatal_error = Some((kind, message));
            }
            self.ready.notify_all();
            state.wake.clone()
        };
        if let Some(wake) = wake {
            wake.notify();
        }
    }

    fn drain_up_to(&self, out: &mut Vec<Vec<u8>>, limit: usize) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("KCP 会话收件箱锁已毒化"))?;
        let take = limit.min(state.queue.len());
        out.reserve(take);
        for _ in 0..take {
            if let Some(pkt) = state.queue.pop_front() {
                out.push(pkt);
            }
        }
        if out.is_empty() {
            if let Some((kind, message)) = &state.fatal_error {
                return Err(io::Error::new(*kind, message.clone()));
            }
        }
        Ok(())
    }

    fn wait_readable(&self, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        let Ok(guard) = self.state.lock() else {
            return;
        };
        if !guard.queue.is_empty() || guard.fatal_error.is_some() {
            return;
        }
        let _ = self.ready.wait_timeout(guard, timeout);
    }
}

struct PendingAccept {
    peer: SocketAddr,
    initial_datagram: Vec<u8>,
    inbox: Arc<PeerInbox>,
}

struct DemuxState {
    listener_alive: bool,
    routes: HashMap<SocketAddr, Arc<PeerInbox>>,
    accept_queue: VecDeque<PendingAccept>,
    fatal_error: Option<(io::ErrorKind, String)>,
}

struct DemuxShared {
    socket: Arc<UdpSocket>,
    listener_addr: SocketAddr,
    state: Mutex<DemuxState>,
    accept_ready: Condvar,
    worker: LatchMutex<Option<thread::JoinHandle<()>>>,
}

impl DemuxShared {
    /// 向监听套接字发送 1 字节非 KCP 唤醒包并同步等待后台分用线程退出。
    ///
    /// 后台线程不持有 `ListenerDemuxHandle` 或 `SessionInboxGuard`，因此不会发生自 join 死锁。
    fn wake_and_join(&self) {
        let target = wakeup_target(self.listener_addr);
        let bind_addr = match target {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        if let Ok(waker) = UdpSocket::bind(bind_addr) {
            let _ = waker.send_to(&[0u8], target);
        }
        if let Some(handle) = self.worker.with(Option::take) {
            let _ = handle.join();
        }
    }
}

/// 交付给 `XiaomiKcpSession` 的共享 UDP 会话 I/O 上下文。
pub(super) struct AcceptedSessionIo {
    pub(super) socket: Arc<UdpSocket>,
    pub(super) local_addr: SocketAddr,
    pub(super) peer: SocketAddr,
    pub(super) initial_datagram: Vec<u8>,
    pub(super) inbox_guard: SessionInboxGuard,
}

/// 单个已接受会话的路由守卫；`Drop` 时自动注销路由并在全部资源释放后关闭分用线程。
pub(super) struct SessionInboxGuard {
    shared: Arc<DemuxShared>,
    peer: SocketAddr,
    inbox: Arc<PeerInbox>,
}

impl SessionInboxGuard {
    pub(super) fn drain_up_to(&self, out: &mut Vec<Vec<u8>>, limit: usize) -> io::Result<()> {
        self.inbox.drain_up_to(out, limit)
    }

    pub(super) fn wait_readable(&self, timeout: Duration) {
        self.inbox.wait_readable(timeout);
    }

    pub(super) fn set_wake(&self, wake: Option<Arc<super::KcpWaitWake>>) {
        self.inbox.set_wake(wake);
    }

    pub(super) fn has_pending(&self) -> bool {
        self.inbox.has_pending()
    }
}

impl Drop for SessionInboxGuard {
    fn drop(&mut self) {
        let should_join = match self.shared.state.lock() {
            Ok(mut state) => {
                if state
                    .routes
                    .get(&self.peer)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.inbox))
                {
                    state.routes.remove(&self.peer);
                }
                !state.listener_alive && state.routes.is_empty()
            }
            Err(_) => {
                tracing::error!("KCP 分用器状态锁已毒化，跳过路由注销");
                false
            }
        };
        if should_join {
            self.shared.wake_and_join();
        }
    }
}

/// 监听器持有的分用器句柄；`Drop` 时停止接收新会话并清理未取走的待接受队列。
pub(super) struct ListenerDemuxHandle {
    shared: Arc<DemuxShared>,
}

impl ListenerDemuxHandle {
    pub(super) fn start(socket: Arc<UdpSocket>) -> anyhow::Result<Self> {
        let listener_addr = socket
            .local_addr()
            .context("read inbound Xiaomi KCP listener address")?;
        let shared = Arc::new(DemuxShared {
            socket,
            listener_addr,
            state: Mutex::new(DemuxState {
                listener_alive: true,
                routes: HashMap::new(),
                accept_queue: VecDeque::new(),
                fatal_error: None,
            }),
            accept_ready: Condvar::new(),
            worker: LatchMutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("xiaomi-kcp-udp-mux".into())
            .spawn(move || run_demux_loop(worker_shared))
            .context("spawn Xiaomi KCP UDP demux worker thread")?;
        shared.worker.with(|slot| *slot = Some(handle));
        Ok(Self { shared })
    }

    pub(super) fn accept_next(&self, timeout: Duration) -> anyhow::Result<AcceptedSessionIo> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("KCP 分用器状态锁已毒化"))?;
        loop {
            if let Some(pending) = state.accept_queue.pop_front() {
                // 弹出后立即构造路由守卫，确保后续任一路径失败或提前返回都不会泄漏 routes 表项。
                let inbox_guard = SessionInboxGuard {
                    shared: Arc::clone(&self.shared),
                    peer: pending.peer,
                    inbox: pending.inbox,
                };
                drop(state);
                let local_addr = resolve_routed_local_addr(self.shared.listener_addr, pending.peer);
                return Ok(AcceptedSessionIo {
                    socket: Arc::clone(&self.shared.socket),
                    local_addr,
                    peer: pending.peer,
                    initial_datagram: pending.initial_datagram,
                    inbox_guard,
                });
            }
            if let Some((kind, message)) = &state.fatal_error {
                return Err(io::Error::new(*kind, message.clone()))
                    .context("receive initial Xiaomi KCP UDP datagram");
            }
            let now = Instant::now();
            if now >= deadline {
                // 使用带类型的 TimedOut 错误，便于外层接收循环把空闲轮询视为正常空转。
                return Err(anyhow::Error::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for a phone-initiated Xiaomi KCP session after {timeout:?}"
                    ),
                )));
            }
            let (next_state, _) = self
                .shared
                .accept_ready
                .wait_timeout(state, deadline - now)
                .map_err(|_| anyhow::anyhow!("KCP 分用器条件变量等待期间锁已毒化"))?;
            state = next_state;
        }
    }
}

impl Drop for ListenerDemuxHandle {
    fn drop(&mut self) {
        let should_join = match self.shared.state.lock() {
            Ok(mut guard) => {
                let state = &mut *guard;
                state.listener_alive = false;
                for unaccepted in state.accept_queue.drain(..) {
                    state.routes.remove(&unaccepted.peer);
                }
                state.routes.is_empty()
            }
            Err(_) => {
                tracing::error!("KCP 分用器状态锁已毒化，尝试唤醒并回收后台线程");
                true
            }
        };
        self.shared.accept_ready.notify_all();
        if should_join {
            self.shared.wake_and_join();
        }
    }
}

fn run_demux_loop(shared: Arc<DemuxShared>) {
    let mut buf = vec![0u8; super::UDP_DATAGRAM_BUFFER_LEN];
    let started = Instant::now();
    let mut first = true;
    let mut accepted = false;
    tracing::debug!("KCP 分用：开始监听 UDP");
    loop {
        loop {
            match shared.socket.recv_from(&mut buf) {
                Ok((len, peer)) => {
                    let payload = &buf[..len];
                    let initial = first;
                    if initial {
                        first = false;
                        tracing::debug!(
                            bytes = len as u64,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "KCP 分用：监听端口收到首个 UDP 数据报"
                        );
                    }
                    let existing_inbox = {
                        let Ok(mut state) = shared.state.lock() else {
                            tracing::error!("KCP 分用器状态锁已毒化，分用线程退出");
                            return;
                        };
                        if let Some(inbox) = state.routes.get(&peer) {
                            Some(Arc::clone(inbox))
                        } else {
                            if state.listener_alive
                                && state.accept_queue.len() < MAX_PENDING_ACCEPTS
                                && super::validate_first_kcp_datagram(payload).is_ok()
                            {
                                let inbox = Arc::new(PeerInbox::new());
                                state.routes.insert(peer, Arc::clone(&inbox));
                                state.accept_queue.push_back(PendingAccept {
                                    peer,
                                    initial_datagram: payload.to_vec(),
                                    inbox,
                                });
                                drop(state);
                                shared.accept_ready.notify_one();
                                if !accepted {
                                    accepted = true;
                                    tracing::debug!(
                                        bytes = len as u64,
                                        elapsed_ms = started.elapsed().as_millis() as u64,
                                        "KCP 分用：首个有效 PUSH 已入接入队列"
                                    );
                                }
                            } else if initial {
                                drop(state);
                                tracing::debug!(
                                    bytes = len as u64,
                                    "KCP 分用：首个 UDP 数据报未通过接入条件"
                                );
                            }
                            None
                        }
                    };
                    // 严格遵循锁序：释放 DemuxState 锁后再写入 PeerInbox，避免锁顺序反转。
                    if let Some(inbox) = existing_inbox {
                        inbox.push(payload.to_vec());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if is_ignorable_udp_recv_error(&error) => continue,
                Err(error) => {
                    tracing::warn!(status = error.raw_os_error(), "KCP 分用：UDP 接收失败");
                    let kind = error.kind();
                    let message = error.to_string();
                    let active_inboxes: Vec<Arc<PeerInbox>> = {
                        let Ok(mut state) = shared.state.lock() else {
                            tracing::error!("KCP 分用器状态锁已毒化，分用线程退出");
                            return;
                        };
                        if state.fatal_error.is_none() {
                            state.fatal_error = Some((kind, message.clone()));
                        }
                        state.routes.values().cloned().collect()
                    };
                    for inbox in active_inboxes {
                        inbox.fail(kind, message.clone());
                    }
                    shared.accept_ready.notify_all();
                    return;
                }
            }
        }

        let should_exit = match shared.state.lock() {
            Ok(state) => !state.listener_alive && state.routes.is_empty(),
            Err(_) => {
                tracing::error!("KCP 分用器状态锁已毒化，分用线程退出");
                true
            }
        };
        if should_exit {
            return;
        }
        super::wait_udp_readable(&shared.socket, DEMUX_POLL_INTERVAL);
    }
}

fn is_ignorable_udp_recv_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10040 | 10052 | 10054)) {
        // Windows Winsock 共享未连接 UDP 套接字在任一对端关闭端口后会通过 recv_from 返回
        // WSAECONNRESET(10054) / WSAENETRESET(10052)，超长报文返回 WSAEMSGSIZE(10040)；
        // 必须忽略以防止单个对端断开波及其他活跃会话。
        return true;
    }
    false
}

fn wakeup_target(listener_addr: SocketAddr) -> SocketAddr {
    if listener_addr.ip().is_unspecified() {
        match listener_addr {
            SocketAddr::V4(v4) => SocketAddr::from((Ipv4Addr::LOCALHOST, v4.port())),
            SocketAddr::V6(v6) => SocketAddr::from((Ipv6Addr::LOCALHOST, v6.port())),
        }
    } else {
        listener_addr
    }
}

/// 当监听器绑定在通配地址（`0.0.0.0` / `::`）时，通过内核 UDP `connect` 路由表查询
/// 解析到达该 `peer` 的具体本机出口 IP，供上层 Express TCP / 局域网回退校验使用。
fn resolve_routed_local_addr(listener_addr: SocketAddr, peer: SocketAddr) -> SocketAddr {
    if !listener_addr.ip().is_unspecified() {
        return listener_addr;
    }
    let probe_bind = match peer {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    UdpSocket::bind(probe_bind)
        .and_then(|probe| {
            probe.connect(peer)?;
            probe.local_addr()
        })
        .ok()
        .filter(|routed| !routed.ip().is_unspecified())
        .map(|routed| SocketAddr::new(routed.ip(), listener_addr.port()))
        .unwrap_or(listener_addr)
}
