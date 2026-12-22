//! 与页面无关的全局反馈，以及页面私有的二次确认状态。

use std::time::{Duration, Instant};

use gpui::{Context, EntityId};

#[derive(Clone, Copy)]
pub(crate) enum Recovery {
    Login,
    InterconnectSettings,
}

impl gpui::EventEmitter<Recovery> for FeedbackBus {}

#[derive(Default)]
pub(crate) struct FeedbackBus {
    toast: Option<String>,
    toast_generation: u64,
    busy: Vec<(EntityId, String)>,
}

impl FeedbackBus {
    pub(crate) fn message(&self) -> Option<String> {
        self.toast
            .clone()
            .or_else(|| self.busy.last().map(|(_, message)| message.clone()))
    }

    pub(crate) fn busy_for(&self, owner: EntityId) -> Option<String> {
        self.busy
            .iter()
            .find(|(id, _)| *id == owner)
            .map(|(_, message)| message.clone())
    }

    pub(crate) fn set_busy(
        &mut self,
        owner: EntityId,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.busy.retain(|(id, _)| *id != owner);
        if let Some(message) = message {
            self.busy.push((owner, message));
        }
        cx.notify();
    }

    pub(crate) fn toast(&mut self, message: String, cx: &mut Context<Self>) {
        self.toast_generation = self.toast_generation.wrapping_add(1);
        let generation = self.toast_generation;
        self.toast = Some(message);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2400))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_generation == generation {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// 确认令牌只属于当前页面；代数区分连续点击同一个操作时的不同确认窗口。
#[derive(Default)]
pub(crate) struct ConfirmGuard {
    pending: Option<(String, Instant)>,
    generation: u64,
}

impl ConfirmGuard {
    pub(crate) const TIMEOUT: Duration = Duration::from_millis(3800);

    pub(crate) fn request(&mut self, key: String) -> bool {
        if self.is_confirming(&key) {
            self.clear();
            return true;
        }
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some((key, Instant::now()));
        false
    }

    pub(crate) fn as_deref(&self) -> Option<&str> {
        self.pending
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Self::TIMEOUT)
            .map(|(key, _)| key.as_str())
    }

    pub(crate) fn is_confirming(&self, key: &str) -> bool {
        self.as_deref() == Some(key)
    }

    pub(crate) fn clear(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

pub(crate) trait Confirmable: Sized + 'static {
    fn confirm_guard(&mut self) -> &mut ConfirmGuard;

    fn request_confirm(&mut self, key: impl Into<String>, cx: &mut Context<Self>) -> bool {
        let guard = self.confirm_guard();
        let confirmed = guard.request(key.into());
        let generation = guard.generation;
        cx.notify();
        if !confirmed {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ConfirmGuard::TIMEOUT).await;
                let _ = this.update(cx, |this, cx| {
                    let guard = this.confirm_guard();
                    if guard.generation == generation && guard.clear() {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext, TestAppContext};

    #[test]
    fn confirms_are_isolated_and_require_same_key() {
        let mut first = ConfirmGuard::default();
        let mut second = ConfirmGuard::default();
        assert!(!first.request("delete".into()));
        assert!(!second.request("delete".into()));
        assert!(first.request("delete".into()));
        assert!(second.is_confirming("delete"));
        assert!(!second.request("clear".into()));
        assert!(second.clear());
    }

    #[gpui::test]
    fn clearing_one_busy_owner_does_not_clear_another(cx: &mut TestAppContext) {
        let first = cx.new(|_| ());
        let second = cx.new(|_| ());
        let feedback = cx.new(|_| FeedbackBus::default());
        feedback.update(cx, |bus, cx| {
            bus.set_busy(first.entity_id(), Some("上传".into()), cx);
            bus.set_busy(second.entity_id(), Some("登录".into()), cx);
            bus.set_busy(first.entity_id(), None, cx);
            assert_eq!(bus.busy_for(first.entity_id()), None);
            assert_eq!(bus.busy_for(second.entity_id()).as_deref(), Some("登录"));
            assert_eq!(bus.message().as_deref(), Some("登录"));
        });
    }
}
