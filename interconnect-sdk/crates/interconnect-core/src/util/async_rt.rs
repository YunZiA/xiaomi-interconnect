//! 进程级共享 Tokio 异步运行时底座。
//!
//! 统一承载网络请求、BLE 临时控制操作、超时调度等异步任务，
//! 替代各模块内反复新建/销毁临时 `current_thread` Runtime 与 `thread::sleep` 定时线程。

use std::future::Future;
use std::sync::OnceLock;
use tokio::runtime::{Handle, Runtime, RuntimeFlavor};
use tokio::task::JoinHandle;

static SHARED_TOKIO_RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// 获取进程级共享多线程 Tokio 运行时（延迟初始化，进程生命周期内常驻复用）。
///
/// 收敛核心异步 worker、突发阻塞线程池上限、空闲回收时间与线程栈大小，
/// 避免界面打开瞬间并发快照读取分裂出大量长期驻留线程并放大分配器碎片。
pub fn shared_runtime() -> &'static Runtime {
    SHARED_TOKIO_RUNTIME.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 2))
            .unwrap_or(2);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .max_blocking_threads(32)
            .thread_keep_alive(std::time::Duration::from_secs(3))
            .thread_stack_size(1024 * 1024)
            .thread_name("xiaomi-async")
            .enable_all()
            .build()
            .expect("failed to initialize shared Tokio runtime")
    })
}

/// 在共享 Tokio 运行时上派生异步任务（不阻塞当前线程）。
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    shared_runtime().spawn(future)
}

/// 在任意同步线程或异步上下文中安全执行一个 `Send + 'static` Future 并等待结果。
///
/// - 普通 OS 线程：直接在共享运行时上 `block_on`，零新建 Runtime 开销；
/// - 若调用方本身位于 Tokio worker 线程中：
///   - 多线程 flavor：通过 `block_in_place` 在共享运行时上等待，不触发嵌套 `block_on` panic；
///   - 单线程 flavor：交由共享运行时独立线程执行并通过一次性通道同步返回结果。
pub fn block_on<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match Handle::try_current() {
        Err(_) => shared_runtime().block_on(future),
        Ok(current) => match current.runtime_flavor() {
            RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| shared_runtime().block_on(future))
            }
            _ => {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                shared_runtime().spawn(async move {
                    let output = future.await;
                    let _ = tx.send(output);
                });
                rx.recv()
                    .expect("shared Tokio worker dropped before delivering block_on result")
            }
        },
    }
}

/// 在同步或异步上下文中安全执行阻塞操作（如 `Condvar` 等待、线程 `join`）。
///
/// 若当前线程为多线程 Tokio worker，通过 `block_in_place` 先将本 worker 的 `lifo_slot`
/// 与本地队列刷出至可窃取队列，避免阻塞等待期间饿死刚在同一 worker 上唤醒的异步任务；
/// 普通 OS 线程或单线程运行时下直接就地执行，不触发 `block_in_place` panic。
pub fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    match Handle::try_current() {
        Ok(current) if current.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// 在非 Tokio 同步线程中就地执行非 `'static` Future；若当前处于多线程 Tokio 上下文则走 `block_in_place`。
///
/// 供持有局部借用（例如 `&Path`、`&str`、`&Adapter`）的同步桥接函数复用共享运行时。
pub fn block_on_borrowed<F: Future>(future: F) -> F::Output {
    match Handle::try_current() {
        Err(_) => shared_runtime().block_on(future),
        Ok(current) if current.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| shared_runtime().block_on(future))
        }
        Ok(_) => {
            // 仅在极端单线程 Tokio 上下文中才退化为局部 current_thread，避免嵌套 panic。
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build fallback current_thread runtime")
                .block_on(future)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_on_works_from_plain_os_thread() {
        let value = block_on(async { 21 + 21 });
        assert_eq!(value, 42);
    }

    #[test]
    fn block_on_is_safe_when_called_inside_current_thread_tokio_runtime() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let value = rt.block_on(async { block_on(async { "nested-current-ok" }) });
        assert_eq!(value, "nested-current-ok");
    }

    #[test]
    fn block_on_is_safe_when_called_inside_multi_thread_tokio_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let value = rt.block_on(async { block_on(async { "nested-multi-ok" }) });
        assert_eq!(value, "nested-multi-ok");
    }

    #[test]
    fn run_blocking_flushes_lifo_slot_on_multi_thread_runtime() {
        assert_eq!(run_blocking(|| 7 * 6), 42);

        let current_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(current_rt.block_on(async { run_blocking(|| 99) }), 99);

        let multi_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        multi_rt.block_on(async {
            let (wake_tx, mut wake_rx) = tokio::sync::watch::channel(false);
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let task = tokio::spawn(async move {
                let _ = entered_tx.send(());
                let _ = wake_rx.wait_for(|&flag| flag).await;
                let _ = done_tx.send("flushed");
            });
            entered_rx.await.unwrap();
            tokio::task::yield_now().await;

            // 在 worker 上唤醒等待任务（进入该 worker 的 lifo_slot），随后不 yield 直接阻塞等待，
            // `run_blocking` 必须通过 `block_in_place` 刷出 `lifo_slot`，避免自死锁。
            let result = tokio::spawn(async move {
                wake_tx.send_replace(true);
                run_blocking(|| done_rx.recv_timeout(std::time::Duration::from_secs(2)))
            })
            .await
            .unwrap();
            assert_eq!(result.unwrap(), "flushed");
            task.await.unwrap();
        });
    }

    #[test]
    fn bounded_blocking_pool_completes_concurrent_bursts() {
        let sum = block_on(async {
            let mut handles = Vec::with_capacity(16);
            for i in 0..16usize {
                handles.push(shared_runtime().spawn_blocking(move || i + 1));
            }
            let mut total = 0usize;
            for handle in handles {
                total += handle.await.unwrap();
            }
            total
        });
        assert_eq!(sum, (1..=16).sum::<usize>());
    }
}
