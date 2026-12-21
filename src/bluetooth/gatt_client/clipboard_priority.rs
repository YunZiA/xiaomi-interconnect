//! 协调剪贴板广告触发的紧急拉取与可中断的后台拉取，不改变 GATT 会话锁的职责。

use std::sync::{LazyLock, Mutex, MutexGuard};
use tokio::sync::watch;

static CLIPBOARD_PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);

struct PriorityState {
    generation: u64,
    urgent_count: usize,
}

struct ClipboardPriority {
    state: Mutex<PriorityState>,
    notification: watch::Sender<u64>,
}

impl ClipboardPriority {
    fn new() -> Self {
        let (notification, _) = watch::channel(0);
        Self {
            state: Mutex::new(PriorityState {
                generation: 0,
                urgent_count: 0,
            }),
            notification,
        }
    }

    fn state(&self) -> MutexGuard<'_, PriorityState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn notify(&self) {
        // 唤醒器可能执行任意代码，因此不能持有 state 锁调用它。
        self.notification
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn enter(&'static self) -> UrgentClipboardGuard {
        {
            let mut state = self.state();
            state.urgent_count += 1;
            state.generation = state.generation.wrapping_add(1);
        }
        // 先创建 guard：即使唤醒过程发生 panic，展开栈时也会恢复计数。
        let guard = UrgentClipboardGuard { priority: self };
        self.notify();
        guard
    }

    fn ticket(&'static self) -> BackgroundTicket {
        // 订阅与读取代数、活动计数必须在同一把锁内，才能确定注册先后。
        let state = self.state();
        BackgroundTicket {
            priority: self,
            receiver: self.notification.subscribe(),
            generation: state.generation,
            initially_urgent: state.urgent_count != 0,
        }
    }
}

/// 标记一个正在等待或执行的紧急剪贴板拉取；取消任务时 Drop 自动撤销标记。
pub(crate) struct UrgentClipboardGuard {
    priority: &'static ClipboardPriority,
}

impl UrgentClipboardGuard {
    /// 进入时立即广播；应在等待设备槽位或 GATT 会话锁之前创建。
    pub(crate) fn enter() -> Self {
        CLIPBOARD_PRIORITY.enter()
    }
}

impl Drop for UrgentClipboardGuard {
    fn drop(&mut self) {
        let mut state = self.priority.state();
        state.urgent_count -= 1;
    }
}

/// 一次后台拉取的注册票据；注册之后的信号不会因等待 future 被取消而丢失。
pub(crate) struct BackgroundTicket {
    priority: &'static ClipboardPriority,
    receiver: watch::Receiver<u64>,
    generation: u64,
    initially_urgent: bool,
}

impl BackgroundTicket {
    /// 创建时立即注册；已有紧急 guard 时，即使其随后退出也会中断此票据。
    pub(crate) fn new() -> Self {
        CLIPBOARD_PRIORITY.ticket()
    }

    /// 等待注册后的广播或紧急操作。可安全地在 `select!` 中取消并重新等待。
    pub(crate) async fn interrupted(&mut self) {
        loop {
            {
                let state = self.priority.state();
                if self.initially_urgent
                    || state.urgent_count != 0
                    || state.generation != self.generation
                {
                    self.initially_urgent = false;
                    self.generation = state.generation;
                    return;
                }
            }
            // 发布通知在 state 解锁后进行；代数区分迟到的旧通知，避免新票据继承旧信号。
            // changed 保留注册后尚未观察的通知，覆盖检查状态与开始等待之间的竞态。
            self.receiver
                .changed()
                .await
                .expect("剪贴板优先级通知发送端始终存活");
        }
    }

    /// 返回当前是否仍有紧急拉取等待或执行，不代表历史广播是否尚未消费。
    pub(crate) fn urgent_active(&self) -> bool {
        self.priority.state().urgent_count != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, Future};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn waker() -> (Arc<WakeCounter>, Waker) {
        let counter = Arc::new(WakeCounter::default());
        (Arc::clone(&counter), Waker::from(counter))
    }

    fn poll<F: Future<Output = ()> + ?Sized>(future: Pin<&mut F>, waker: &Waker) -> Poll<()> {
        future.poll(&mut Context::from_waker(waker))
    }

    #[test]
    fn urgent_entry_interrupts_all_registered_waiters() {
        static PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);
        let mut first = PRIORITY.ticket();
        let mut second = PRIORITY.ticket();
        let (first_wakes, first_waker) = waker();
        let (second_wakes, second_waker) = waker();
        let mut first_wait = Box::pin(first.interrupted());
        let mut second_wait = Box::pin(second.interrupted());
        assert_eq!(poll(first_wait.as_mut(), &first_waker), Poll::Pending);
        assert_eq!(poll(second_wait.as_mut(), &second_waker), Poll::Pending);

        let _urgent = PRIORITY.enter();

        assert!(first_wakes.0.load(Ordering::SeqCst) > 0);
        assert!(second_wakes.0.load(Ordering::SeqCst) > 0);
        assert_eq!(poll(first_wait.as_mut(), &first_waker), Poll::Ready(()));
        assert_eq!(poll(second_wait.as_mut(), &second_waker), Poll::Ready(()));
    }

    #[test]
    fn completed_urgent_pull_is_stale_but_new_entry_is_retained() {
        static PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);
        drop(PRIORITY.enter());
        let mut ticket = PRIORITY.ticket();
        let (_, waker) = waker();
        {
            let mut wait = Box::pin(ticket.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Pending);
        }
        let urgent = PRIORITY.enter();
        let mut wait = Box::pin(ticket.interrupted());
        assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        drop(wait);
        drop(urgent);
        let mut later = PRIORITY.ticket();
        let mut later_wait = Box::pin(later.interrupted());
        assert_eq!(poll(later_wait.as_mut(), &waker), Poll::Pending);
    }

    #[test]
    fn delayed_notification_does_not_interrupt_a_new_ticket() {
        static PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);
        let mut old = PRIORITY.ticket();
        // 模拟广播更新代数后、实际通知前注册新票据。
        {
            let mut state = PRIORITY.state();
            state.generation = state.generation.wrapping_add(1);
            state.urgent_count += 1;
        }
        let mut during = PRIORITY.ticket();
        PRIORITY.state().urgent_count -= 1;
        let mut after = PRIORITY.ticket();
        PRIORITY.notify();
        let (_, waker) = waker();
        let mut old_wait = Box::pin(old.interrupted());
        let mut during_wait = Box::pin(during.interrupted());
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(old_wait.as_mut(), &waker), Poll::Ready(()));
        assert_eq!(poll(during_wait.as_mut(), &waker), Poll::Ready(()));
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
        let _urgent = PRIORITY.enter();
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Ready(()));
    }

    #[test]
    fn urgent_guards_count_concurrently_and_leave_no_stale_signal() {
        static PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);
        let mut before = PRIORITY.ticket();
        let first = PRIORITY.enter();
        let second = PRIORITY.enter();
        let mut during = PRIORITY.ticket();
        assert!(during.urgent_active());
        drop(first);
        assert!(during.urgent_active());
        let (_, waker) = waker();
        {
            let mut wait = Box::pin(before.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        }
        // guard 仍存活时，再次等待也必须立即返回。
        {
            let mut wait = Box::pin(before.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        }
        drop(second);
        assert!(!during.urgent_active());
        let mut during_wait = Box::pin(during.interrupted());
        assert_eq!(poll(during_wait.as_mut(), &waker), Poll::Ready(()));
        let mut after = PRIORITY.ticket();
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
    }

    #[test]
    fn cancelling_wait_or_urgent_task_preserves_state() {
        static PRIORITY: LazyLock<ClipboardPriority> = LazyLock::new(ClipboardPriority::new);
        let mut ticket = PRIORITY.ticket();
        let (_, waker) = waker();
        {
            let mut wait = Box::pin(ticket.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Pending);
        }
        let mut urgent_task = Box::pin(async {
            let _guard = PRIORITY.enter();
            pending::<()>().await;
        });
        assert_eq!(poll(urgent_task.as_mut(), &waker), Poll::Pending);
        assert!(ticket.urgent_active());
        drop(urgent_task);
        assert!(!ticket.urgent_active());
        let mut wait = Box::pin(ticket.interrupted());
        assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        let mut after = PRIORITY.ticket();
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
    }
}
