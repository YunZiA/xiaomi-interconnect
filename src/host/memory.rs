//! 进程级内存分配器参数收敛、空闲物理页主动归还与后台防抖回收协调器。
//!
//! 统一服务于常驻后台守护进程（`--daemon`）与按需拉起的界面/弹窗子进程，
//! 避免各模块散落定时器与平台专属的底层分配器 FFI 调用。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// 后台重任务完成后的尾随防抖时长（晚于共享 Tokio 突发阻塞线程 3 秒空闲回收窗口）。
const DEFAULT_HEAVY_WORK_DEBOUNCE: Duration = Duration::from_secs(6);
/// 后台自动空闲回收的最短冷却间隔，避免高频重复触发全堆扫描。
const DEFAULT_BACKGROUND_COOLDOWN: Duration = Duration::from_secs(45);
/// 最后一个交互窗口关闭后等待阻塞线程池释放的尾部补回收延迟。
const DEFAULT_WINDOW_CLOSE_TAIL_DELAY: Duration = Duration::from_secs(4);

/// 单次向操作系统请求归还空闲物理页的量化结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MemoryReliefReport {
    pub(crate) reason: &'static str,
    pub(crate) reclaimed_bytes: usize,
}

/// 按目标平台收敛进程级堆分配器参数，降低多线程并发后的长期内存碎片。
pub(crate) fn configure_process_allocator() {
    #[cfg(target_os = "linux")]
    // SAFETY: `M_ARENA_MAX` 与非负上限 `2` 为 glibc `mallopt` 标准参数，可安全在进程初始化阶段调用。
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// 提示底层堆分配器将可释放的空闲脏页归还给操作系统内核，并记录量化回收字节数。
///
/// 仅应在启动引导完成、交互窗口断开或后台防抖空闲边界调用，避免在高频热路径中引入额外锁竞争。
pub(crate) fn release_free_memory_to_os(reason: &'static str) -> MemoryReliefReport {
    #[cfg(target_os = "macos")]
    let reclaimed_bytes = {
        extern "C" {
            fn malloc_zone_pressure_relief(
                zone: *mut libc::c_void,
                goal: libc::size_t,
            ) -> libc::size_t;
        }
        // SAFETY: 传入空指针与 `goal = 0` 为 Darwin `libsystem_malloc` 标准契约，指示全部分配区回收空闲脏页。
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
    };

    #[cfg(not(target_os = "macos"))]
    let reclaimed_bytes = 0usize;

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: `malloc_trim(0)` 为 glibc 线程安全接口，尝试向操作系统归还主堆末尾空闲页。
        unsafe {
            let _ = malloc_trim(0);
        }
    }

    #[cfg(target_os = "windows")]
    {
        extern "C" {
            fn _heapmin() -> std::os::raw::c_int;
        }
        // SAFETY: `_heapmin()` 为 MSVC CRT 公共无参接口，归还 CRT 堆中未使用的空闲页。
        unsafe {
            let _ = _heapmin();
        }
    }

    tracing::debug!(reason, reclaimed_bytes, "已请求分配器归还空闲物理页");
    MemoryReliefReport {
        reason,
        reclaimed_bytes,
    }
}

type ReliefAction = Arc<dyn Fn(&'static str) + Send + Sync>;
type TrimHook = Weak<dyn Fn() + Send + Sync>;

struct CoordinatorState {
    pending_timer: Option<tokio::task::AbortHandle>,
    tail_timer: Option<tokio::task::AbortHandle>,
    last_auto_relief_at: Option<Instant>,
    trim_hooks: Vec<TrimHook>,
}

/// 单一后台防抖空闲内存回收协调器。
///
/// 统一维护活跃重任务计数（`active_heavy_ops`）与活跃交互窗口计数（`interactive_clients`），
/// 保证在交互或传输热路径上不抢锁，仅在重任务全部退出且无交互客户端时按防抖与冷却策略归还空闲页。
pub(crate) struct IdleMemoryCoordinator {
    active_heavy_ops: AtomicUsize,
    interactive_clients: AtomicUsize,
    interactive_tx: tokio::sync::watch::Sender<usize>,
    debounce_delay: Duration,
    min_cooldown: Duration,
    window_close_tail_delay: Duration,
    state: Mutex<CoordinatorState>,
    action: Option<ReliefAction>,
}

/// 重型内存/编解码/流传输任务的 RAII 守卫；最后一个守卫析构时触发后台尾随防抖回收。
pub(crate) struct HeavyWorkGuard {
    coordinator: Arc<IdleMemoryCoordinator>,
    reason: &'static str,
}

impl Drop for HeavyWorkGuard {
    fn drop(&mut self) {
        self.coordinator.finish_heavy_work(self.reason);
    }
}

/// 活跃交互客户端（主界面或确认弹窗）的 RAII 守卫；最后一个窗口断开时触发立即回收 + 尾部补回收。
pub(crate) struct InteractiveClientGuard {
    coordinator: Arc<IdleMemoryCoordinator>,
}

impl Drop for InteractiveClientGuard {
    fn drop(&mut self) {
        self.coordinator.finish_interactive_client();
    }
}

static GLOBAL_COORDINATOR: OnceLock<Arc<IdleMemoryCoordinator>> = OnceLock::new();

impl IdleMemoryCoordinator {
    /// 获取进程级唯一后台防抖内存回收协调器。
    pub(crate) fn global() -> &'static Arc<Self> {
        GLOBAL_COORDINATOR.get_or_init(|| {
            Self::new_inner(
                DEFAULT_HEAVY_WORK_DEBOUNCE,
                DEFAULT_BACKGROUND_COOLDOWN,
                DEFAULT_WINDOW_CLOSE_TAIL_DELAY,
                None,
            )
        })
    }

    /// 创建隔离协调器（供并发测试运行时隔离交互客户端状态）。
    #[cfg(test)]
    pub(crate) fn new_isolated() -> Arc<Self> {
        Self::new_inner(
            DEFAULT_HEAVY_WORK_DEBOUNCE,
            DEFAULT_BACKGROUND_COOLDOWN,
            DEFAULT_WINDOW_CLOSE_TAIL_DELAY,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_config(
        debounce_delay: Duration,
        min_cooldown: Duration,
        window_close_tail_delay: Duration,
        action: ReliefAction,
    ) -> Arc<Self> {
        Self::new_inner(
            debounce_delay,
            min_cooldown,
            window_close_tail_delay,
            Some(action),
        )
    }

    fn new_inner(
        debounce_delay: Duration,
        min_cooldown: Duration,
        window_close_tail_delay: Duration,
        action: Option<ReliefAction>,
    ) -> Arc<Self> {
        let (interactive_tx, _) = tokio::sync::watch::channel(0usize);
        Arc::new(Self {
            active_heavy_ops: AtomicUsize::new(0),
            interactive_clients: AtomicUsize::new(0),
            interactive_tx,
            debounce_delay,
            min_cooldown,
            window_close_tail_delay,
            state: Mutex::new(CoordinatorState {
                pending_timer: None,
                tail_timer: None,
                last_auto_relief_at: None,
                trim_hooks: Vec::new(),
            }),
            action,
        })
    }

    /// 注册运行时空闲缓存裁剪弱回调；对象销毁后自动摘除。
    pub(crate) fn register_trim_hook(&self, hook: TrimHook) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.trim_hooks.retain(|existing| existing.strong_count() > 0);
        state.trim_hooks.push(hook);
    }

    /// 订阅当前活跃交互客户端数量变化（供非 macOS BLE 诊断门控复用单一事实源）。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn subscribe_interactive_clients(&self) -> tokio::sync::watch::Receiver<usize> {
        self.interactive_tx.subscribe()
    }

    /// 标记进入一项重型操作（大图编解码、文件流传输、云图/图标缩放、投屏流等）。
    pub(crate) fn enter_heavy_work(self: &Arc<Self>, reason: &'static str) -> HeavyWorkGuard {
        self.active_heavy_ops.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut state) = self.state.lock() {
            if let Some(handle) = state.pending_timer.take() {
                handle.abort();
            }
        }
        HeavyWorkGuard {
            coordinator: Arc::clone(self),
            reason,
        }
    }

    /// 登记一个活跃交互客户端连接（主窗口或确认弹窗）。
    pub(crate) fn enter_interactive_client(self: &Arc<Self>) -> InteractiveClientGuard {
        // 在同一临界区内完成原子计数递增与 watch 通道广播，防止并发 1->0 / 0->1 乱序覆盖。
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next = self.interactive_clients.fetch_add(1, Ordering::AcqRel) + 1;
            let _ = self.interactive_tx.send_replace(next);
            if let Some(handle) = state.pending_timer.take() {
                handle.abort();
            }
            if let Some(handle) = state.tail_timer.take() {
                handle.abort();
            }
        }
        InteractiveClientGuard {
            coordinator: Arc::clone(self),
        }
    }

    /// 由后台周期过期清理（如 10 分钟缩略图窗口到期）请求一次受防抖与冷却门控的空闲回收。
    pub(crate) fn request_background_relief(self: &Arc<Self>, reason: &'static str) {
        if self.is_idle() {
            self.schedule_debounced_relief(reason);
        }
    }

    fn is_idle(&self) -> bool {
        self.active_heavy_ops.load(Ordering::Acquire) == 0
            && self.interactive_clients.load(Ordering::Acquire) == 0
    }

    fn finish_heavy_work(self: &Arc<Self>, reason: &'static str) {
        let prev = self.active_heavy_ops.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "HeavyWorkGuard 计数下溢");
        if prev == 1 && self.interactive_clients.load(Ordering::Acquire) == 0 {
            self.schedule_debounced_relief(reason);
        }
    }

    fn finish_interactive_client(self: &Arc<Self>) {
        let next = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.interactive_clients.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(prev > 0, "InteractiveClientGuard 计数下溢");
            let next = prev.saturating_sub(1);
            let _ = self.interactive_tx.send_replace(next);
            if next == 0 {
                if let Some(old) = state.tail_timer.take() {
                    old.abort();
                }
            }
            next
        };
        if next != 0 {
            return;
        }
        if self.active_heavy_ops.load(Ordering::Acquire) != 0 {
            return;
        }

        // 最后一个交互窗口断开：立即执行一次缓存裁剪与空闲页归还，再调度尾部补回收。
        self.execute_relief("interactive_window_closed", false);
        let weak = Arc::downgrade(self);
        let tail_delay = self.window_close_tail_delay;
        let handle = crate::host::async_rt::spawn(async move {
            tokio::time::sleep(tail_delay).await;
            let Some(coordinator) = weak.upgrade() else {
                return;
            };
            if coordinator.is_idle() {
                coordinator.execute_relief("interactive_window_closed_tail", false);
            }
        });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.interactive_clients.load(Ordering::Acquire) != 0 {
            handle.abort();
            return;
        }
        if let Some(old) = state.tail_timer.replace(handle.abort_handle()) {
            old.abort();
        }
    }

    fn schedule_debounced_relief(self: &Arc<Self>, reason: &'static str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = state.pending_timer.take() {
            old.abort();
        }
        let now = Instant::now();
        let wait = match state.last_auto_relief_at {
            Some(last) => {
                let cooldown_remain = self
                    .min_cooldown
                    .saturating_sub(now.saturating_duration_since(last));
                self.debounce_delay.max(cooldown_remain)
            }
            None => self.debounce_delay,
        };
        let weak = Arc::downgrade(self);
        let handle = crate::host::async_rt::spawn(async move {
            tokio::time::sleep(wait).await;
            let Some(coordinator) = weak.upgrade() else {
                return;
            };
            if coordinator.is_idle() {
                coordinator.execute_relief(reason, true);
            }
        });
        state.pending_timer = Some(handle.abort_handle());
    }

    fn execute_relief(&self, reason: &'static str, enforce_cooldown: bool) {
        if !self.is_idle() {
            return;
        }
        let hooks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if enforce_cooldown {
                let now = Instant::now();
                if state
                    .last_auto_relief_at
                    .is_some_and(|last| now.saturating_duration_since(last) < self.min_cooldown)
                {
                    return;
                }
                state.last_auto_relief_at = Some(now);
            }
            let mut live = Vec::with_capacity(state.trim_hooks.len());
            state.trim_hooks.retain(|hook| match hook.upgrade() {
                Some(cb) => {
                    live.push(cb);
                    true
                }
                None => false,
            });
            live
        };

        for hook in hooks {
            hook();
        }
        if let Some(action) = &self.action {
            action(reason);
        } else {
            let _ = release_free_memory_to_os(reason);
        }
    }
}

/// 在进程级协调器上登记一项重型操作（返回 RAII 守卫）。
pub(crate) fn begin_heavy_work(reason: &'static str) -> HeavyWorkGuard {
    IdleMemoryCoordinator::global().enter_heavy_work(reason)
}

/// 供后台定时清理（如缩略图窗口过期）请求归还空闲物理页的统一入口。
pub(crate) fn request_background_idle_relief(reason: &'static str) {
    IdleMemoryCoordinator::global().request_background_relief(reason);
}

#[cfg(test)]
mod tests {
    use super::{
        configure_process_allocator, release_free_memory_to_os, IdleMemoryCoordinator,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn configure_and_release_free_memory_are_idempotent() {
        configure_process_allocator();
        configure_process_allocator();

        let scratch = vec![0u8; 256 * 1024];
        std::hint::black_box(&scratch);
        drop(scratch);

        let report = release_free_memory_to_os("unit_test_idempotent");
        assert_eq!(report.reason, "unit_test_idempotent");
        let _ = release_free_memory_to_os("unit_test_idempotent_second");
    }

    #[test]
    fn heavy_work_guards_coalesce_burst_into_single_relief() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let coordinator = IdleMemoryCoordinator::with_config(
            Duration::from_millis(60),
            Duration::from_millis(200),
            Duration::from_millis(50),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::AcqRel);
            }),
        );

        // 短时间连续完成 4 次重任务，必须合并为单次回收。
        for _ in 0..4 {
            let guard = coordinator.enter_heavy_work("burst");
            std::thread::sleep(Duration::from_millis(10));
            drop(guard);
        }

        std::thread::sleep(Duration::from_millis(140));
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "短时间连续多次重任务完成应合并触发 1 次回收"
        );
    }

    #[test]
    fn heavy_work_and_interactive_client_defer_background_relief() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let coordinator = IdleMemoryCoordinator::with_config(
            Duration::from_millis(40),
            Duration::from_millis(200),
            Duration::from_millis(30),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::AcqRel);
            }),
        );

        // 1. 尚有另一个 HeavyWorkGuard 在途时绝不抢跑触发。
        let long_guard = coordinator.enter_heavy_work("long_op");
        {
            let short_guard = coordinator.enter_heavy_work("short_op");
            drop(short_guard);
        }
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(calls.load(Ordering::Acquire), 0);

        // 2. 存在活跃交互客户端时，即使重任务全部结束也不抢跑后台回收。
        let ui_guard = coordinator.enter_interactive_client();
        drop(long_guard);
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(calls.load(Ordering::Acquire), 0);

        // 3. 最后一个交互客户端断开后立即触发回收 + 尾部补回收。
        drop(ui_guard);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn cooldown_suppresses_repeated_background_relief() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let coordinator = IdleMemoryCoordinator::with_config(
            Duration::from_millis(25),
            Duration::from_millis(250),
            Duration::from_millis(50),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::AcqRel);
            }),
        );

        // 首次触发成功执行。
        drop(coordinator.enter_heavy_work("first"));
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // 冷却期（250ms）内再次完成重任务：冷却未满前不得触发第二次。
        drop(coordinator.enter_heavy_work("second"));
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "冷却期内不得重复触发第二次后台回收"
        );

        // 冷却期满后顺延的尾随任务执行。
        std::thread::sleep(Duration::from_millis(220));
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn concurrent_interactive_client_transitions_keep_watch_consistent() {
        let coordinator = IdleMemoryCoordinator::with_config(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
            Arc::new(|_| {}),
        );
        let rx = coordinator.subscribe_interactive_clients();

        // 并发高频交错进入/退出交互客户端（含 1->0 与 0->1 临界交错），最后保留 1 个活跃守卫。
        let keeper = coordinator.enter_interactive_client();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let c = Arc::clone(&coordinator);
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        let g = c.enter_interactive_client();
                        std::thread::yield_now();
                        drop(g);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(
            *rx.borrow(),
            1,
            "保留 1 个活跃交互客户端时 watch 通道值必须严格为 1"
        );

        drop(keeper);
        assert_eq!(
            *rx.borrow(),
            0,
            "全部交互客户端退出后 watch 通道值必须严格归 0"
        );
    }
}
