//! 外部慢交互子系统的有界信号量隔离层（Tier 2）。
//!
//! 共享 Tokio 突发阻塞池容量为 32（Tier 1），本模块为外部慢交互（系统密钥链、
//! 无线网卡自检、SMB/远程文件、云端认证与 HTTP 请求）按子系统施加有界并发配额：
//! `Keychain(1) + WifiSelfTest(1) + RemoteFs(2) + CloudHttp(4) = 8`，
//! 数学上永远为本地状态与短阻塞任务（Tier 1）保留至少 24 个可用阻塞槽位，防止慢外部 I/O 引发饥饿。

use std::sync::OnceLock;
use tokio::sync::{Semaphore, SemaphorePermit};

/// 外部慢交互子系统分类及其固定并发配额。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlowSubsystem {
    /// 系统密钥链/凭据库读写（配额 1）。
    Keychain,
    /// 无线网卡并发自检（配额 1；取消路径不得获取此许可）。
    WifiSelfTest,
    /// 远程文件挂载与 SMB/文件服务交互（配额 2）。
    RemoteFs,
    /// 小米账号与云服务外部 HTTP 交互（配额 4）。
    CloudHttp,
}

static KEYCHAIN_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
static WIFI_SELF_TEST_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
static REMOTE_FS_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
static CLOUD_HTTP_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

impl SlowSubsystem {
    fn semaphore(self) -> &'static Semaphore {
        match self {
            Self::Keychain => KEYCHAIN_SEMAPHORE.get_or_init(|| Semaphore::new(1)),
            Self::WifiSelfTest => WIFI_SELF_TEST_SEMAPHORE.get_or_init(|| Semaphore::new(1)),
            Self::RemoteFs => REMOTE_FS_SEMAPHORE.get_or_init(|| Semaphore::new(2)),
            Self::CloudHttp => CLOUD_HTTP_SEMAPHORE.get_or_init(|| Semaphore::new(4)),
        }
    }
}

/// 在异步侧获取指定外部慢交互子系统的有界并发许可；许可释放前不占满阻塞池。
pub(crate) async fn acquire_slow_permit(subsystem: SlowSubsystem) -> SemaphorePermit<'static> {
    subsystem
        .semaphore()
        .acquire()
        .await
        .expect("慢交互信号量为进程级静态实例，不应关闭")
}

/// 先在异步侧获取子系统有界许可，再将阻塞闭包派发至共享阻塞池执行并持有许可直至任务结束。
pub(crate) async fn run_slow_external<T, F>(
    subsystem: SlowSubsystem,
    work: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let _permit = acquire_slow_permit(subsystem).await;
    crate::host::async_rt::shared_runtime()
        .spawn_blocking(crate::host::logging::Trace::inherit(work))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn saturated_slow_subsystems_never_starve_tier0_or_tier1_tasks() {
        let subsystems = [
            SlowSubsystem::Keychain,
            SlowSubsystem::Keychain,
            SlowSubsystem::Keychain,
            SlowSubsystem::Keychain,
            SlowSubsystem::WifiSelfTest,
            SlowSubsystem::WifiSelfTest,
            SlowSubsystem::WifiSelfTest,
            SlowSubsystem::WifiSelfTest,
            SlowSubsystem::RemoteFs,
            SlowSubsystem::RemoteFs,
            SlowSubsystem::RemoteFs,
            SlowSubsystem::RemoteFs,
            SlowSubsystem::CloudHttp,
            SlowSubsystem::CloudHttp,
            SlowSubsystem::CloudHttp,
            SlowSubsystem::CloudHttp,
        ];

        // 总信号量配额为 1 + 1 + 2 + 4 = 8，前 8 个进入阻塞闭包的慢任务与主测试线程在屏障汇合，
        // 其余 8 个慢任务停留在异步 `.acquire().await` 排队，不占用阻塞池线程。
        let entered = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(9));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));

        let slow_handles: Vec<_> = subsystems
            .into_iter()
            .map(|subsystem| {
                let entered = Arc::clone(&entered);
                let barrier = Arc::clone(&barrier);
                let gate = Arc::clone(&gate);
                crate::host::async_rt::spawn(async move {
                    run_slow_external(subsystem, move || {
                        if entered.fetch_add(1, Ordering::AcqRel) < 8 {
                            barrier.wait();
                        }
                        let (lock, cvar) = &*gate;
                        let mut released = lock.lock().unwrap();
                        while !*released {
                            released = cvar.wait(released).unwrap();
                        }
                    })
                    .await
                    .unwrap();
                })
            })
            .collect();

        // 等待 8 个慢交互槽位全部占满阻塞。
        barrier.wait();
        assert_eq!(entered.load(Ordering::Acquire), 8);

        // 全部 8 个慢槽占满期间，并发执行 Tier 0 纯内存快照与 16 个 Tier 1 阻塞任务，均应在 50ms 内完成。
        let memory_snapshot = Arc::new(Mutex::new(42u64));
        let started = Instant::now();
        let (tier0_val, tier1_sum) = crate::host::async_rt::block_on(async move {
            let tier0_handle = crate::host::async_rt::spawn(async move {
                *memory_snapshot.lock().unwrap()
            });
            let mut tier1_handles = Vec::with_capacity(16);
            for i in 0..16usize {
                tier1_handles.push(
                    crate::host::async_rt::shared_runtime().spawn_blocking(move || i + 1),
                );
            }
            let tier0_val = tier0_handle.await.unwrap();
            let mut tier1_sum = 0usize;
            for handle in tier1_handles {
                tier1_sum += handle.await.unwrap();
            }
            (tier0_val, tier1_sum)
        });
        let elapsed = started.elapsed();

        assert_eq!(tier0_val, 42);
        assert_eq!(tier1_sum, (1..=16).sum::<usize>());
        assert!(
            elapsed < Duration::from_millis(50),
            "Tier 0/Tier 1 并发任务在慢交互满载下耗时 {elapsed:?}，超过 50ms 上限"
        );

        // 释放并回收全部 16 个慢任务。
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        crate::host::async_rt::block_on(async move {
            for handle in slow_handles {
                handle.await.unwrap();
            }
        });
        assert_eq!(entered.load(Ordering::Acquire), 16);
    }
}
