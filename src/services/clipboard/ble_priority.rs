//! 协调剪贴板广告触发的紧急拉取与可中断的后台拉取，不改变 GATT 会话锁的职责。

use crate::host::lock_policy::LatchMutex;
use std::sync::Arc;
use tokio::sync::watch;

struct PriorityState {
    generation: u64,
    urgent_count: usize,
}

pub(crate) struct ClipboardPriority {
    state: LatchMutex<PriorityState>,
    notification: watch::Sender<u64>,
}

impl ClipboardPriority {
    pub(crate) fn new() -> Arc<Self> {
        let (notification, _) = watch::channel(0);
        Arc::new(Self {
            state: LatchMutex::new(PriorityState {
                generation: 0,
                urgent_count: 0,
            }),
            notification,
        })
    }

    fn notify(&self) {
        // 唤醒器可能执行任意代码，因此不能持有 state 锁调用它。
        self.notification
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// 进入时立即广播；应在等待设备槽位或 GATT 会话锁之前创建。
    pub(crate) fn enter(self: &Arc<Self>) -> UrgentClipboardGuard {
        self.state.with(|state| {
            state.urgent_count += 1;
            state.generation = state.generation.wrapping_add(1);
        });
        // 先创建 guard：即使唤醒过程发生 panic，展开栈时也会恢复计数。
        let guard = UrgentClipboardGuard { priority: self.clone() };
        self.notify();
        guard
    }

    /// 已有紧急 guard 时，即使其随后退出也会中断此票据。
    pub(crate) fn ticket(self: &Arc<Self>) -> BackgroundTicket {
        // 订阅与读取代数、活动计数必须在同一把锁内，才能确定注册先后。
        self.state.with(|state| BackgroundTicket {
            priority: self.clone(),
            receiver: self.notification.subscribe(),
            generation: state.generation,
            initially_urgent: state.urgent_count != 0,
        })
    }
}

/// 标记一个正在等待或执行的紧急剪贴板拉取；取消任务时 Drop 自动撤销标记。
pub(crate) struct UrgentClipboardGuard {
    priority: Arc<ClipboardPriority>,
}

impl Drop for UrgentClipboardGuard {
    fn drop(&mut self) {
        self.priority.state.with(|state| {
            state.urgent_count -= 1;
        });
    }
}

/// 一次后台拉取的注册票据；注册之后的信号不会因等待 future 被取消而丢失。
pub(crate) struct BackgroundTicket {
    priority: Arc<ClipboardPriority>,
    receiver: watch::Receiver<u64>,
    generation: u64,
    initially_urgent: bool,
}

impl BackgroundTicket {
    /// 等待注册后的广播或紧急操作。可安全地在 `select!` 中取消并重新等待。
    pub(crate) async fn interrupted(&mut self) {
        loop {
            let ready = self.priority.state.with(|state| {
                if self.initially_urgent
                    || state.urgent_count != 0
                    || state.generation != self.generation
                {
                    self.initially_urgent = false;
                    self.generation = state.generation;
                    true
                } else {
                    false
                }
            });
            if ready {
                return;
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
        self.priority.state.with(|state| state.urgent_count != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, Future};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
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

    #[test]
    fn urgent_pulls_do_not_preempt_another_runtime_generation() {
        let first = ClipboardPriority::new();
        let second = ClipboardPriority::new();
        let mut first_ticket = first.ticket();
        let mut second_ticket = second.ticket();
        let (_, waker) = waker();
        let _urgent = first.enter();
        assert_eq!(poll(Box::pin(first_ticket.interrupted()).as_mut(), &waker), Poll::Ready(()));
        assert_eq!(poll(Box::pin(second_ticket.interrupted()).as_mut(), &waker), Poll::Pending);
    }

    fn poll<F: Future<Output = ()> + ?Sized>(future: Pin<&mut F>, waker: &Waker) -> Poll<()> {
        future.poll(&mut Context::from_waker(waker))
    }

    #[test]
    fn urgent_entry_interrupts_all_registered_waiters() {
        let priority = ClipboardPriority::new();
        let mut first = priority.ticket();
        let mut second = priority.ticket();
        let (first_wakes, first_waker) = waker();
        let (second_wakes, second_waker) = waker();
        let mut first_wait = Box::pin(first.interrupted());
        let mut second_wait = Box::pin(second.interrupted());
        assert_eq!(poll(first_wait.as_mut(), &first_waker), Poll::Pending);
        assert_eq!(poll(second_wait.as_mut(), &second_waker), Poll::Pending);

        let _urgent = priority.enter();

        assert!(first_wakes.0.load(Ordering::SeqCst) > 0);
        assert!(second_wakes.0.load(Ordering::SeqCst) > 0);
        assert_eq!(poll(first_wait.as_mut(), &first_waker), Poll::Ready(()));
        assert_eq!(poll(second_wait.as_mut(), &second_waker), Poll::Ready(()));
    }

    #[test]
    fn completed_urgent_pull_is_stale_but_new_entry_is_retained() {
        let priority = ClipboardPriority::new();
        drop(priority.enter());
        let mut ticket = priority.ticket();
        let (_, waker) = waker();
        {
            let mut wait = Box::pin(ticket.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Pending);
        }
        let urgent = priority.enter();
        let mut wait = Box::pin(ticket.interrupted());
        assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        drop(wait);
        drop(urgent);
        let mut later = priority.ticket();
        let mut later_wait = Box::pin(later.interrupted());
        assert_eq!(poll(later_wait.as_mut(), &waker), Poll::Pending);
    }

    #[test]
    fn delayed_notification_does_not_interrupt_a_new_ticket() {
        let priority = ClipboardPriority::new();
        let mut old = priority.ticket();
        // 模拟广播更新代数后、实际通知前注册新票据。
        priority.state.with(|state| {
            state.generation = state.generation.wrapping_add(1);
            state.urgent_count += 1;
        });
        let mut during = priority.ticket();
        priority.state.with(|state| {
            state.urgent_count -= 1;
        });
        let mut after = priority.ticket();
        priority.notify();
        let (_, waker) = waker();
        let mut old_wait = Box::pin(old.interrupted());
        let mut during_wait = Box::pin(during.interrupted());
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(old_wait.as_mut(), &waker), Poll::Ready(()));
        assert_eq!(poll(during_wait.as_mut(), &waker), Poll::Ready(()));
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
        let _urgent = priority.enter();
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Ready(()));
    }

    #[test]
    fn urgent_guards_count_concurrently_and_leave_no_stale_signal() {
        let priority = ClipboardPriority::new();
        let mut before = priority.ticket();
        let first = priority.enter();
        let second = priority.enter();
        let mut during = priority.ticket();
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
        let mut after = priority.ticket();
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
    }

    #[test]
    fn cancelling_wait_or_urgent_task_preserves_state() {
        let priority = ClipboardPriority::new();
        let mut ticket = priority.ticket();
        let (_, waker) = waker();
        {
            let mut wait = Box::pin(ticket.interrupted());
            assert_eq!(poll(wait.as_mut(), &waker), Poll::Pending);
        }
        let mut urgent_task = Box::pin(async {
            let _guard = priority.enter();
            pending::<()>().await;
        });
        assert_eq!(poll(urgent_task.as_mut(), &waker), Poll::Pending);
        assert!(ticket.urgent_active());
        drop(urgent_task);
        assert!(!ticket.urgent_active());
        let mut wait = Box::pin(ticket.interrupted());
        assert_eq!(poll(wait.as_mut(), &waker), Poll::Ready(()));
        let mut after = priority.ticket();
        let mut after_wait = Box::pin(after.interrupted());
        assert_eq!(poll(after_wait.as_mut(), &waker), Poll::Pending);
    }
}
