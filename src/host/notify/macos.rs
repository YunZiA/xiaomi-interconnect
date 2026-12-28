//! macOS 原生桌面通知适配（基于 `UNUserNotificationCenter`）。
//!
//! 关键安全护栏：仅当进程运行在有效 `.app` Bundle 中（`NSBundle::mainBundle().bundleIdentifier().is_some()`）
//! 时才访问 `UNUserNotificationCenter::currentNotificationCenter()`；在裸二进制或 `cargo test` 环境下
//! 调用该 API 会触发 Objective-C `NSInternalInconsistencyException` 崩溃，此时交由上层优雅回退至 `notify-rust`。

use block2::{DynBlock, RcBlock};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSSet, NSString, NSURL,
};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationAttachment, UNNotificationCategory,
    UNNotificationCategoryOptions, UNNotificationDefaultActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

const CATEGORY_MISHARE_RECV: &str = "com.xiaomi.interconnect.mishare.recv";
const CATEGORY_MISHARE_SEND: &str = "com.xiaomi.interconnect.mishare.send";
const ACTION_OPEN_FILE: &str = "com.xiaomi.interconnect.action.open_file";
const ACTION_OPEN_WINDOW: &str = "com.xiaomi.interconnect.action.open_window";
const USER_INFO_OPEN_PATH_KEY: &str = "open_path";

/// 进程级持有的通知中心代理实例，避免 `UNUserNotificationCenter.delegate` 弱引用悬空。
struct DelegateHolder(Retained<NotificationDelegate>);

// SAFETY: `NotificationDelegate` 不含可变 Rust 状态，仅作为 Objective-C 静态代理句柄驻留。
unsafe impl Send for DelegateHolder {}
// SAFETY: `NotificationDelegate` 不含可变 Rust 状态，只读共享引用跨线程安全。
unsafe impl Sync for DelegateHolder {}

static NOTIFICATION_CENTER_INIT: OnceLock<Option<DelegateHolder>> = OnceLock::new();
/// 记录上次注册 macOS 通知动作分类时的语言编码（0=未注册，1=中文，2=英文），切语言时自动重注册。
static REGISTERED_CATEGORY_LOCALE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

fn current_category_locale_code() -> u8 {
    match crate::i18n::current_locale() {
        crate::i18n::Locale::ZhCn => 1,
        crate::i18n::Locale::EnUs => 2,
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "XiaomiInterconnectNotificationDelegate"]
    #[ivars = ()]
    struct NotificationDelegate;

    // SAFETY: `NotificationDelegate` 继承自 `NSObject`，天然满足 `NSObjectProtocol` 协议契约。
    unsafe impl NSObjectProtocol for NotificationDelegate {}

    // SAFETY: `NotificationDelegate` 按 Apple `UNUserNotificationCenterDelegate` 协议签名实现了可选代理回调方法。
    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present_notification(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            let options = UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound;
            completion_handler.call((options,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive_notification_response(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            handle_notification_response(response);
            completion_handler.call(());
        }
    }
);

impl NotificationDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: 父类 `NSObject` 的无参 `init` 始终有效。
        unsafe { msg_send![super(this), init] }
    }
}

/// 检测当前进程是否处于合法 `.app` Bundle 环境中。
pub(super) fn has_valid_app_bundle() -> bool {
    autoreleasepool(|_| NSBundle::mainBundle().bundleIdentifier().is_some())
}

/// 确保 `UNUserNotificationCenter` 仅在合法 `.app` Bundle 中完成一次性初始化。
pub(super) fn is_available() -> bool {
    NOTIFICATION_CENTER_INIT
        .get_or_init(|| {
            if !has_valid_app_bundle() {
                tracing::debug!(
                    "当前进程未运行在 .app Bundle 中，跳过 UNUserNotificationCenter 并回退至 notify-rust"
                );
                return None;
            }
            autoreleasepool(|_| {
                let center = UNUserNotificationCenter::currentNotificationCenter();
                let delegate = NotificationDelegate::new();
                let proto = ProtocolObject::from_ref(&*delegate);
                center.setDelegate(Some(proto));

                register_notification_categories(&center);

                let auth_options = UNAuthorizationOptions::Alert
                    | UNAuthorizationOptions::Sound
                    | UNAuthorizationOptions::Badge;
                let auth_handler = RcBlock::new(|granted: Bool, err: *mut NSError| {
                    if !err.is_null() {
                        // SAFETY: 回调错误指针非空时由系统保证为有效 `NSError`。
                        let err_ref = unsafe { &*err };
                        tracing::warn!(
                            error = %err_ref.localizedDescription(),
                            "请求 macOS 通知权限失败"
                        );
                    } else if !granted.as_bool() {
                        tracing::info!("用户尚未授予 macOS 桌面通知权限");
                    }
                });
                center.requestAuthorizationWithOptions_completionHandler(
                    auth_options,
                    &auth_handler,
                );

                Some(DelegateHolder(delegate))
            })
        })
        .is_some()
}

fn register_notification_categories(center: &UNUserNotificationCenter) {
    let locale_code = current_category_locale_code();
    let open_file_action = UNNotificationAction::actionWithIdentifier_title_options(
        &NSString::from_str(ACTION_OPEN_FILE),
        &NSString::from_str(crate::i18n::host::notify_action_show_file()),
        UNNotificationActionOptions::Foreground,
    );
    let recv_actions = NSArray::from_slice(&[&*open_file_action]);
    let empty_intents: Retained<NSArray<NSString>> = NSArray::from_slice(&[]);
    let recv_category =
        UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
            &NSString::from_str(CATEGORY_MISHARE_RECV),
            &recv_actions,
            &empty_intents,
            UNNotificationCategoryOptions::empty(),
        );

    let open_window_action = UNNotificationAction::actionWithIdentifier_title_options(
        &NSString::from_str(ACTION_OPEN_WINDOW),
        &NSString::from_str(crate::i18n::host::notify_action_open_mishare()),
        UNNotificationActionOptions::Foreground,
    );
    let send_actions = NSArray::from_slice(&[&*open_window_action]);
    let send_category =
        UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
            &NSString::from_str(CATEGORY_MISHARE_SEND),
            &send_actions,
            &empty_intents,
            UNNotificationCategoryOptions::empty(),
        );

    let categories = NSSet::from_slice(&[&*recv_category, &*send_category]);
    center.setNotificationCategories(&categories);
    REGISTERED_CATEGORY_LOCALE.store(locale_code, std::sync::atomic::Ordering::Release);
}

/// 动作响应路由分类（纯逻辑，便于无 AppKit 环境单元测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum NotificationClickAction {
    OpenFile(PathBuf),
    ActivateApp,
    Ignore,
}

fn classify_click_action(
    action_id: &str,
    default_action_id: &str,
    category_id: &str,
    open_path: Option<&str>,
) -> NotificationClickAction {
    if action_id == ACTION_OPEN_FILE
        || (action_id == default_action_id && category_id == CATEGORY_MISHARE_RECV)
    {
        if let Some(raw) = open_path.map(str::trim).filter(|s| !s.is_empty()) {
            return NotificationClickAction::OpenFile(PathBuf::from(raw));
        }
        return NotificationClickAction::Ignore;
    }
    if action_id == ACTION_OPEN_WINDOW
        || (action_id == default_action_id && category_id == CATEGORY_MISHARE_SEND)
    {
        return NotificationClickAction::ActivateApp;
    }
    NotificationClickAction::Ignore
}

fn handle_notification_response(response: &UNNotificationResponse) {
    let action_id = response.actionIdentifier().to_string();
    // SAFETY: `UNNotificationDefaultActionIdentifier` 为系统静态常量。
    let default_action_id = unsafe { UNNotificationDefaultActionIdentifier }.to_string();
    let content = response.notification().request().content();
    let category_id = content.categoryIdentifier().to_string();
    let user_info = content.userInfo();

    let key = NSString::from_str(USER_INFO_OPEN_PATH_KEY);
    let open_path = user_info
        .objectForKey(&*key as &AnyObject)
        .and_then(|val| val.downcast::<NSString>().ok())
        .map(|s| s.to_string());

    match classify_click_action(
        &action_id,
        &default_action_id,
        &category_id,
        open_path.as_deref(),
    ) {
        NotificationClickAction::OpenFile(path) => {
            let target = if path.exists() {
                path
            } else {
                path.parent().map(Path::to_path_buf).unwrap_or(path)
            };
            if let Err(err) = super::super::file_manager::open_path(&target) {
                tracing::debug!(?err, "打开 macOS 互传通知目标路径失败");
            }
        }
        NotificationClickAction::ActivateApp => {
            activate_application();
        }
        NotificationClickAction::Ignore => {}
    }
}

fn activate_application() {
    // 优先通过后台宿主注册的激活回调唤醒/拉起独立 `--ui` 进程，避免在无窗 Accessory 后台上激活空应用。
    if super::trigger_activate_ui() {
        return;
    }
    if let Some(ui_exe) = super::resolve_ui_executable() {
        let _ = Command::new(ui_exe)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// 为通知附件复制临时图标副本（`UNNotificationAttachment` 会移走原文件，不能直接传入缓存图标）。
fn stage_icon_attachment_copy(icon_path: &Path) -> Option<PathBuf> {
    if !icon_path.is_file() {
        return None;
    }
    let ext = icon_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("png");
    let staged = std::env::temp_dir().join(format!(
        "xiaomi-interconnect-notify-icon-{}.{ext}",
        uuid::Uuid::new_v4()
    ));
    std::fs::copy(icon_path, &staged).ok()?;
    Some(staged)
}

/// 通过 `UNUserNotificationCenter` 投递通知；仅在 `is_available() == true` 时调用。
fn deliver_native(
    title: &str,
    body: &str,
    category: Option<&str>,
    open_path: Option<&Path>,
    app_icon: Option<&Path>,
) {
    if !is_available() {
        return;
    }
    let category = category.map(str::to_owned);
    let open_path = open_path.map(Path::to_path_buf);
    let staged_icon = app_icon.and_then(stage_icon_attachment_copy);

    autoreleasepool(|_| {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        if REGISTERED_CATEGORY_LOCALE.load(std::sync::atomic::Ordering::Acquire)
            != current_category_locale_code()
        {
            register_notification_categories(&center);
        }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));

        if let Some(cat) = category.as_deref() {
            content.setCategoryIdentifier(&NSString::from_str(cat));
        }

        if let Some(path) = open_path.as_deref() {
            let key = NSString::from_str(USER_INFO_OPEN_PATH_KEY);
            let val = NSString::from_str(&path.to_string_lossy());
            let dict = NSDictionary::from_slices(&[&*key], &[&*val]);
            // SAFETY: `NSDictionary<NSString, NSString>` 与无类型 `NSDictionary` 布局完全一致。
            let untyped = unsafe { &*(&*dict as *const _ as *const NSDictionary) };
            // SAFETY: `untyped` 仅含可属性列表序列化的 `NSString` 键值，满足 `UNMutableNotificationContent::setUserInfo` 契约。
            unsafe {
                content.setUserInfo(untyped);
            }
        }

        if let Some(icon_copy) = staged_icon.as_deref() {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&icon_copy.to_string_lossy()));
            let attach_id = NSString::from_str(&format!("icon-{}", uuid::Uuid::new_v4()));
            // SAFETY: `options` 为 `None`，`url` 为有效的本地文件 URL。
            match unsafe {
                UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                    &attach_id, &url, None,
                )
            } {
                Ok(attachment) => {
                    let list = NSArray::from_slice(&[&*attachment]);
                    content.setAttachments(&list);
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err.localizedDescription(),
                        "附加 macOS 通知图标失败，继续发送纯文本通知"
                    );
                    let _ = std::fs::remove_file(icon_copy);
                }
            }
        }

        let request_id = NSString::from_str(&format!("xiaomi-{}", uuid::Uuid::new_v4()));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &request_id,
            &content,
            None,
        );
        let completion = RcBlock::new(|err: *mut NSError| {
            if !err.is_null() {
                // SAFETY: 回调错误指针非空时由系统保证为有效 `NSError`。
                let err_ref = unsafe { &*err };
                tracing::warn!(
                    error = %err_ref.localizedDescription(),
                    "macOS UNUserNotificationCenter 投递通知失败"
                );
            }
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&completion));
    });
}

/// 投递普通通知（支持可选缓存图标附件）。
pub(super) fn show_from_notification(notification: &notify_rust::Notification) -> bool {
    if !is_available() {
        return false;
    }
    let icon_path = Path::new(&notification.icon);
    let app_icon = icon_path.is_file().then_some(icon_path);
    deliver_native(
        &notification.summary,
        &notification.body,
        None,
        None,
        app_icon,
    );
    true
}

/// 投递附带「查看文件」动作的互传接收通知。
pub(super) fn show_mishare_open_file(summary: &str, body: &str, open_path: Option<&Path>) -> bool {
    if !is_available() {
        return false;
    }
    let category = open_path.map(|_| CATEGORY_MISHARE_RECV);
    deliver_native(summary, body, category, open_path, None);
    true
}

/// 投递附带「打开互传窗口」动作的互传发送通知。
pub(super) fn show_mishare_open_window(summary: &str, body: &str, has_action: bool) -> bool {
    if !is_available() {
        return false;
    }
    let category = has_action.then_some(CATEGORY_MISHARE_SEND);
    deliver_native(summary, body, category, None, None);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_click_action_routes_recv_file_and_send_window_actions() {
        let default_id = "com.apple.UNNotificationDefaultActionIdentifier";
        assert_eq!(
            classify_click_action(
                ACTION_OPEN_FILE,
                default_id,
                CATEGORY_MISHARE_RECV,
                Some("/tmp/demo-file.png"),
            ),
            NotificationClickAction::OpenFile(PathBuf::from("/tmp/demo-file.png"))
        );
        assert_eq!(
            classify_click_action(
                default_id,
                default_id,
                CATEGORY_MISHARE_RECV,
                Some("/tmp/demo-file.png"),
            ),
            NotificationClickAction::OpenFile(PathBuf::from("/tmp/demo-file.png"))
        );
        assert_eq!(
            classify_click_action(ACTION_OPEN_WINDOW, default_id, CATEGORY_MISHARE_SEND, None),
            NotificationClickAction::ActivateApp
        );
        assert_eq!(
            classify_click_action(default_id, default_id, CATEGORY_MISHARE_SEND, None),
            NotificationClickAction::ActivateApp
        );
        assert_eq!(
            classify_click_action(default_id, default_id, "", None),
            NotificationClickAction::Ignore
        );
    }

    #[test]
    fn bare_test_binary_guardrail_does_not_crash_and_reports_no_bundle() {
        // 在 cargo test 裸二进制中严禁调用 UNUserNotificationCenter，应安全返回 false。
        assert!(!has_valid_app_bundle());
        assert!(!is_available());
    }
}
