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
pub(crate) fn shared_runtime() -> &'static Runtime {
    SHARED_TOKIO_RUNTIME.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("xiaomi-async")
            .enable_all()
            .build()
            .expect("failed to initialize shared Tokio runtime")
    })
}

/// 在共享 Tokio 运行时上派生异步任务（不阻塞当前线程）。
pub(crate) fn spawn<F>(future: F) -> JoinHandle<F::Output>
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
pub(crate) fn block_on<F>(future: F) -> F::Output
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

/// 在非 Tokio 同步线程中就地执行非 `'static` Future；若当前处于多线程 Tokio 上下文则走 `block_in_place`。
///
/// 供持有局部借用（例如 `&Path`、`&str`、`&Adapter`）的同步桥接函数复用共享运行时。
pub(crate) fn block_on_borrowed<F: Future>(future: F) -> F::Output {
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
}
