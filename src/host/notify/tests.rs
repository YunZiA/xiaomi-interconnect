//! 在调用线程捕获通过真实偏好判定的通知，不依赖图形会话，也不修改进程级策略或环境变量。

use super::{NotificationCategory, NotificationPreferences};
use std::cell::RefCell;

struct TestDesktop {
    preferences: NotificationPreferences,
    deliveries: Vec<NotificationCategory>,
}

thread_local! {
    static DESKTOP: RefCell<Option<TestDesktop>> = const { RefCell::new(None) };
}

pub(super) fn preferences() -> Option<NotificationPreferences> {
    DESKTOP.with_borrow(|slot| slot.as_ref().map(|desktop| desktop.preferences))
}

pub(super) fn capture(category: NotificationCategory) -> bool {
    DESKTOP.with_borrow_mut(|slot| {
        let Some(desktop) = slot else { return false };
        desktop.deliveries.push(category);
        true
    })
}

fn emit_all_categories(preferences: NotificationPreferences) -> Vec<NotificationCategory> {
    DESKTOP.set(Some(TestDesktop {
        preferences,
        deliveries: Vec::new(),
    }));
    super::text_received("hello", None);
    super::media_received("image", "a.png", None);
    super::media_receiving("image", "a.png", None);
    super::mishare_receiving("a.bin", "1 KB", None);
    super::mishare_received("a.bin", None, "a.bin".into());
    super::mishare_sending("a.bin", "1 KB", None, Some(std::path::Path::new("a.bin")));
    super::mishare_sent("a.bin", None, None);
    super::phone_notification_received("org.example.chat", "Title", "Body", "", None);
    super::ringfind_alert("Example");
    DESKTOP.take().unwrap().deliveries
}

#[test]
fn notification_entry_points_route_to_expected_categories_and_policy() {
    use NotificationCategory::{Clipboard, MiShare, PhoneNotification, RingFind};

    let expected = [
        Clipboard,
        Clipboard,
        Clipboard,
        MiShare,
        MiShare,
        MiShare,
        MiShare,
        PhoneNotification,
        RingFind,
    ];
    let mut preferences = NotificationPreferences::default();
    assert_eq!(emit_all_categories(preferences), expected);
    for blocked in NotificationCategory::ALL {
        preferences.set(blocked, false);
        let allowed: Vec<_> = expected
            .into_iter()
            .filter(|&item| item != blocked)
            .collect();
        assert_eq!(emit_all_categories(preferences), allowed, "{blocked:?}");
        preferences.set(blocked, true);
    }
    preferences.enabled = false;
    assert!(emit_all_categories(preferences).is_empty());
}
