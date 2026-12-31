//! Runtime 装配层持有当前运行代次的会话端口。
pub use crate::continuity::session::service_events::*;
use crate::host::lock_policy::LatchMutex;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// 业务线程统一唤醒信号（单调序号 + 条件变量）。
///
/// 消费者每轮排空前先读取 `snapshot()`，末尾无积压且未停止时再调用 `wait_until()`，
/// 避免在“排空完成 → 入睡”窗口内丢失并发投递的唤醒。
#[derive(Default)]
pub(crate) struct BusinessWake {
    seq: Mutex<u64>,
    condvar: Condvar,
}

impl BusinessWake {
    /// 递增序号并唤醒等待中的业务线程。
    pub(crate) fn notify(&self) {
        if let Ok(mut seq) = self.seq.lock() {
            *seq = seq.wrapping_add(1);
            self.condvar.notify_one();
        }
    }

    /// 读取当前唤醒序号，供本轮循环末尾比对是否出现新唤醒。
    pub(crate) fn snapshot(&self) -> u64 {
        self.seq.lock().map(|seq| *seq).unwrap_or(0)
    }

    /// 构造可跨线程共享的轻量唤醒闭包。
    pub(crate) fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let wake = Arc::clone(self);
        Arc::new(move || wake.notify())
    }

    /// 阻塞等待直至序号变化、收到停止信号或到达 `deadline`。
    /// 返回 `true` 表示因新唤醒/停止信号醒来，`false` 表示超时到期。
    pub(crate) fn wait_until(
        &self,
        observed: u64,
        deadline: Instant,
        stop: &ServiceStopToken,
    ) -> bool {
        let Ok(mut seq) = self.seq.lock() else {
            return true;
        };
        while *seq == observed {
            if stop.is_stopped() {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let Ok((next, timed)) = self.condvar.wait_timeout(seq, remaining) else {
                return true;
            };
            seq = next;
            if *seq != observed || stop.is_stopped() {
                return true;
            }
            if timed.timed_out() {
                return false;
            }
        }
        true
    }
}

struct ActiveBus {
    events: ServiceEventSink,
    commands: Arc<XiaomiServiceCommandBus>,
    wake: Option<Arc<BusinessWake>>,
}

#[derive(Default)]
pub(crate) struct RuntimeServiceBus {
    current: LatchMutex<Option<ActiveBus>>,
    pub(crate) wlan_count: Arc<std::sync::atomic::AtomicU64>,
}
impl RuntimeServiceBus {
    pub(crate) fn install(
        &self,
        events: ServiceEventSink,
        commands: Arc<XiaomiServiceCommandBus>,
        wake: Arc<BusinessWake>,
    ) {
        if let Some(old) = self.current.with(|slot| {
            slot.replace(ActiveBus {
                events,
                commands,
                wake: Some(wake),
            })
        }) {
            old.events.close();
            if let Some(old_wake) = old.wake {
                old_wake.notify();
            }
        }
    }
    pub(crate) fn clear(&self) {
        if let Some(old) = self.current.with(Option::take) {
            old.events.close();
            if let Some(old_wake) = old.wake {
                old_wake.notify();
            }
        }
    }
    pub(crate) fn wake_business_loop(&self) {
        let wake = self
            .current
            .with(|slot| slot.as_ref().and_then(|bus| bus.wake.clone()));
        if let Some(wake) = wake {
            wake.notify();
        }
    }
    pub(crate) fn events(&self) -> ServiceEventSink {
        self.current.with(|slot| {
            slot.as_ref()
                .map(|bus| bus.events.clone())
                .unwrap_or_default()
        })
    }
    /// 原生回调只能向已装配且尚未停止的业务端口交付，不允许以空事件汇返回成功。
    pub(crate) fn active_events(&self) -> Option<ServiceEventSink> {
        self.current.with(|slot| {
            slot.as_ref()
                .filter(|bus| !bus.commands.is_stopped())
                .map(|bus| bus.events.clone())
        })
    }
    pub(crate) fn send(&self, command: XiaomiServiceCommand) -> bool {
        let bus = self
            .current
            .with(|slot| slot.as_ref().map(|bus| Arc::clone(&bus.commands)));
        let Some(bus) = bus else {
            return false;
        };
        bus.publish_command(command)
    }
}

/// 从对端设备上报的 `business_services` 列表中提取可读中文能力标签。
/// 展示用能力标签的固定顺序（跨端剪贴板 → 小米互传 → 通知流转 → 响铃查找）。
///
/// 手机 `business_services` 的排列顺序因机型/系统版本而异，界面与持久化都必须按这个
/// 顺序输出，否则两台设备的徽章顺序会不一致（同一台设备重连后也可能变）。
pub const HUMAN_CAPABILITY_ORDER: [&str; 4] = ["跨端剪贴板", "小米互传", "通知流转", "响铃查找"];

pub fn extract_human_capabilities(
    services: &[crate::continuity::wire::sync_frame::BusinessServiceInfoFrame],
) -> Vec<String> {
    human_capabilities_from_names(services.iter().map(|s| s.service_name.as_str()))
}

pub(super) fn human_capabilities_from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut present = [false; HUMAN_CAPABILITY_ORDER.len()];
    for name in names {
        if name.eq_ignore_ascii_case("universalClipboard") {
            present[0] = true;
        } else if matches!(
            name,
            "miShareBasic" | "miLyraShare" | "miLyraShareTransfer" | "miOneHopShareBasic"
        ) {
            present[1] = true;
        } else if name == "NotificationTrans" || name == "notifi_trans" {
            present[2] = true;
        } else if name == "shared_channel" || name == "ringfind" {
            present[3] = true;
        }
    }
    HUMAN_CAPABILITY_ORDER
        .iter()
        .zip(present)
        .filter(|(_, present)| *present)
        .map(|(label, _)| (*label).to_string())
        .collect()
}

#[cfg(test)]
mod capability_order_tests {
    use super::extract_human_capabilities;
    use crate::continuity::wire::sync_frame::BusinessServiceInfoFrame;

    #[test]
    fn stop_token_is_scoped_to_service_generation() {
        let previous = super::ServiceStopToken::default();
        let worker = previous.clone();
        previous.request_stop();
        let next = super::ServiceStopToken::default();
        assert!(worker.is_stopped());
        assert!(!next.is_stopped());
    }

    fn service(name: &str) -> BusinessServiceInfoFrame {
        BusinessServiceInfoFrame {
            service_name: name.to_owned(),
            package_name: String::new(),
            service_data: Vec::new(),
            flag: 0,
            customized_app_name: String::new(),
        }
    }

    #[test]
    fn human_capabilities_follow_fixed_order() {
        let services = vec![
            service("ringfind"),
            service("universalClipboard"),
            service("notifi_trans"),
            service("miShareBasic"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传", "通知流转", "响铃查找"]
        );
    }

    #[test]
    fn human_capabilities_ignore_unknown_and_duplicates() {
        let services = vec![
            service("miShareBasic"),
            service("miShareBasic"),
            service("someUnknownService"),
            service("UniversalClipboard"),
        ];
        assert_eq!(
            extract_human_capabilities(&services),
            vec!["跨端剪贴板", "小米互传"]
        );
    }

    #[test]
    fn business_wake_does_not_lose_notify_before_wait_and_respects_stop_and_deadline() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let wake = Arc::new(super::BusinessWake::default());
        let stop = super::ServiceStopToken::default();

        // 在 snapshot 与 wait_until 之间发生的 notify 绝不丢失。
        let seen = wake.snapshot();
        wake.notify();
        let start = Instant::now();
        assert!(wake.wait_until(seen, start + Duration::from_secs(5), &stop));
        assert!(start.elapsed() < Duration::from_millis(50));

        // 无唤醒时按截止时间返回 false。
        let seen = wake.snapshot();
        let start = Instant::now();
        assert!(!wake.wait_until(seen, start + Duration::from_millis(25), &stop));
        assert!(start.elapsed() >= Duration::from_millis(20));

        // 停止信号（含子令牌）立即唤醒正在休眠的等待者。
        let parent_stop = super::ServiceStopToken::default();
        let child_stop = parent_stop.child();
        let _stop_wake_guard = child_stop.register_wake(wake.waker());
        let waiter_wake = Arc::clone(&wake);
        let waiter_stop = child_stop.clone();
        let seen = wake.snapshot();
        let handle = std::thread::spawn(move || {
            let t0 = Instant::now();
            let woken = waiter_wake.wait_until(seen, t0 + Duration::from_secs(5), &waiter_stop);
            (woken, t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(15));
        parent_stop.request_stop();
        let (woken, elapsed) = handle.join().unwrap();
        assert!(woken);
        assert!(elapsed < Duration::from_millis(500));
    }

}
