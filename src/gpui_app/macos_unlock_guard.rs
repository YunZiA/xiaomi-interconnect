//! macOS `--ui` 主窗口原位保序守卫。
//!
//! 投屏触发跨端解锁时，后台 `--daemon` 调用 `LAContext` 弹出系统 Touch ID 面板（`CoreServicesUIAgent`）。
//! 面板关闭瞬间，macOS WindowServer 会将焦点回退给同包唯一的 `Regular` 进程（`--ui` 主工作台），
//! 把主窗口从其他应用（如浏览器/IDE）或投屏窗下方强行抬升至最前。
//!
//! 本模块在收到 `MirrorUnlockGuard { active: true }` 时，通过 `CGWindowListCopyWindowInfo`
//! 快照主窗口正上方的其他进程 `layer == 0` 窗口锚点；一旦系统在无用户点击的情况下误激活 `--ui`，
//! 立即经跨进程 `-[NSWindow orderWindow:NSWindowBelow relativeTo:]` 将主窗口原位钉回原锚点之下并让出激活态。

use std::cell::RefCell;
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSWindow, NSWindowOrderingMode};
use objc2_foundation::{NSNotification, NSObject, NSString};

/// `CGWindowListOption`：`kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements`。
const CG_WINDOW_LIST_ON_SCREEN_NO_DESKTOP: u32 = (1 << 0) | (1 << 4);
/// `kCGNullWindowID`。
const CG_NULL_WINDOW_ID: u32 = 0;
/// 本机验证结束后继续守护的时间窗，覆盖 `CoreServicesUIAgent` 淡出及 WindowServer 延迟回退激活。
const POST_FINISH_GUARD_WINDOW: Duration = Duration::from_millis(450);
/// `PostFinish` 阶段首次触发原位恢复后的合并收敛窗口，覆盖同一次退场成对的 `WillBecomeActive` + `DidBecomeActive`。
const POST_RESTORE_COALESCE_WINDOW: Duration = Duration::from_millis(100);

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGWindowNumber: *const AnyObject;
    static kCGWindowOwnerPID: *const AnyObject;
    static kCGWindowLayer: *const AnyObject;
    static kCGWindowAlpha: *const AnyObject;
    static kCGWindowBounds: *const AnyObject;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut AnyObject;
}

/// 从 `CGWindowListCopyWindowInfo` 提取的轻量全局窗口条目（按从前到后排序）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct GlobalWindowInfo {
    window_id: isize,
    owner_pid: i32,
    layer: i32,
    alpha: f64,
    width: f64,
    height: f64,
}

/// 主窗口解锁前在全局 Z 序中的锚点位置。
#[derive(Debug, Clone, PartialEq, Eq)]
enum MainWindowAnchor {
    /// 钉回首个仍存活的上方窗口之下（按离主窗口由近及远排列，容错中间窗口被关闭）。
    BelowAny(Vec<isize>),
    /// 解锁前主窗口不在当前在屏列表（如位于其他桌面空间或被完全遮挡），退回底层。
    SendToBack,
    /// 解锁前主窗口本就处于最前或用户正在操作 `--ui`，不做任何重排。
    KeepFrontmost,
}

/// 根据解锁前的全局在屏窗口列表计算主窗口的保序锚点。
fn resolve_main_window_anchor(
    windows: &[GlobalWindowInfo],
    self_win_id: isize,
    self_pid: i32,
    app_was_active: bool,
) -> MainWindowAnchor {
    if app_was_active {
        return MainWindowAnchor::KeepFrontmost;
    }
    let mut above_others: Vec<isize> = Vec::new();
    for win in windows {
        if win.window_id == self_win_id {
            if above_others.is_empty() {
                return MainWindowAnchor::KeepFrontmost;
            }
            above_others.reverse();
            above_others.truncate(4);
            return MainWindowAnchor::BelowAny(above_others);
        }
        if win.owner_pid != self_pid
            && win.layer == 0
            && win.alpha > 0.01
            && win.width >= 32.0
            && win.height >= 32.0
        {
            above_others.push(win.window_id);
        }
    }
    MainWindowAnchor::SendToBack
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GuardPhase {
    Inactive,
    Armed {
        anchor: MainWindowAnchor,
        self_win_id: isize,
    },
    PostFinish {
        anchor: MainWindowAnchor,
        self_win_id: isize,
        deadline: Instant,
        restored_once: bool,
    },
}

/// 主窗口保序守卫状态机（严格限定于主线程访问）。
struct MainWindowUnlockZGuard {
    phase: GuardPhase,
}

impl MainWindowUnlockZGuard {
    const fn new() -> Self {
        Self {
            phase: GuardPhase::Inactive,
        }
    }

    fn arm(&mut self, anchor: MainWindowAnchor, self_win_id: isize) {
        if matches!(anchor, MainWindowAnchor::KeepFrontmost) {
            self.phase = GuardPhase::Inactive;
            return;
        }
        self.phase = GuardPhase::Armed {
            anchor,
            self_win_id,
        };
    }

    fn on_auth_finished(&mut self, now: Instant) {
        if let GuardPhase::Armed {
            anchor,
            self_win_id,
        } = std::mem::replace(&mut self.phase, GuardPhase::Inactive)
        {
            self.phase = GuardPhase::PostFinish {
                anchor,
                self_win_id,
                deadline: now + POST_FINISH_GUARD_WINDOW,
                restored_once: false,
            };
        }
    }

    fn disarm(&mut self) {
        self.phase = GuardPhase::Inactive;
    }

    /// 评估当前激活事件是否需要恢复主窗口原位；若检测到物理鼠标按键或用户切窗修饰键按下则立刻撤防。
    fn should_restore(
        &mut self,
        now: Instant,
        mouse_buttons_pressed: usize,
        user_switch_modifier_held: bool,
    ) -> Option<(isize, MainWindowAnchor)> {
        if mouse_buttons_pressed != 0 || user_switch_modifier_held {
            self.phase = GuardPhase::Inactive;
            return None;
        }
        match &mut self.phase {
            GuardPhase::Inactive => None,
            GuardPhase::Armed {
                anchor,
                self_win_id,
            } => Some((*self_win_id, anchor.clone())),
            GuardPhase::PostFinish {
                anchor,
                self_win_id,
                deadline,
                restored_once,
            } => {
                if now >= *deadline {
                    self.phase = GuardPhase::Inactive;
                    None
                } else {
                    if !*restored_once {
                        *deadline = (*deadline).min(now + POST_RESTORE_COALESCE_WINDOW);
                        *restored_once = true;
                    }
                    Some((*self_win_id, anchor.clone()))
                }
            }
        }
    }
}

thread_local! {
    static Z_GUARD: RefCell<MainWindowUnlockZGuard> = const { RefCell::new(MainWindowUnlockZGuard::new()) };
    static OBSERVER: RefCell<Option<Retained<XiaomiUiUnlockGuardObserver>>> = const { RefCell::new(None) };
}

define_class!(
    /// 监听 `--ui` 主线程应用激活通知的轻量观察者，用于在 Touch ID 退场误激活时瞬间还原主窗口层级。
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiaomiUiUnlockGuardObserver"]
    struct XiaomiUiUnlockGuardObserver;

    impl XiaomiUiUnlockGuardObserver {
        #[unsafe(method(handleAppWillBecomeActive:))]
        fn handle_app_will_become_active(&self, _notification: &NSNotification) {
            try_restore_on_main();
        }

        #[unsafe(method(handleAppDidBecomeActive:))]
        fn handle_app_did_become_active(&self, _notification: &NSNotification) {
            try_restore_on_main();
        }
    }
);

impl XiaomiUiUnlockGuardObserver {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        // SAFETY: 已在主线程持有 `MainThreadMarker`，调用父类 `NSObject` 的 `init` 初始化器。
        unsafe { msg_send![super(this), init] }
    }
}

/// 在 `--ui` 主线程安装一次激活通知观察者（幂等）。
pub(super) fn install() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    OBSERVER.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let observer = XiaomiUiUnlockGuardObserver::new(mtm);
        let Some(center_cls) = AnyClass::get(c"NSNotificationCenter") else {
            return;
        };
        autoreleasepool(|_| {
            // SAFETY: `center_cls` 已由 `AnyClass::get(c"NSNotificationCenter")` 确认存在，调用标准类方法 `defaultCenter`。
            let center: Option<Retained<AnyObject>> =
                unsafe { msg_send![center_cls, defaultCenter] };
            let Some(center) = center else {
                return;
            };
            let will_name = NSString::from_str("NSApplicationWillBecomeActiveNotification");
            let did_name = NSString::from_str("NSApplicationDidBecomeActiveNotification");
            let obs_ref: &AnyObject = observer.as_ref();
            let nil_obj: *const AnyObject = std::ptr::null();
            // SAFETY: `center`、`obs_ref`、`will_name` 与选择器均有效，观察者生命周期由 thread-local `OBSERVER` 持有至进程退出。
            let _: () = unsafe {
                msg_send![
                    &*center,
                    addObserver: obs_ref,
                    selector: sel!(handleAppWillBecomeActive:),
                    name: &*will_name,
                    object: nil_obj
                ]
            };
            // SAFETY: 同上，注册 `NSApplicationDidBecomeActiveNotification` 回调。
            let _: () = unsafe {
                msg_send![
                    &*center,
                    addObserver: obs_ref,
                    selector: sel!(handleAppDidBecomeActive:),
                    name: &*did_name,
                    object: nil_obj
                ]
            };
        });
        *slot.borrow_mut() = Some(observer);
    });
}

/// 主动撤防（用于托盘、Dock 或访达等显式用户唤起主窗口入口前）。
pub(super) fn disarm() {
    Z_GUARD.with(|guard| guard.borrow_mut().disarm());
}

/// 响应守护进程广播的投屏解锁守卫状态变更（必须在主线程调用）。
pub(super) fn on_mirror_unlock_guard(active: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    install();
    if active {
        let app = NSApplication::sharedApplication(mtm);
        let app_was_active = app.isActive();
        let Some(main_win) = find_primary_workspace_window(&app) else {
            disarm();
            return;
        };
        let self_win_id = main_win.windowNumber();
        let self_pid = std::process::id() as i32;
        let windows = query_on_screen_windows();
        let anchor = resolve_main_window_anchor(&windows, self_win_id, self_pid, app_was_active);
        Z_GUARD.with(|guard| guard.borrow_mut().arm(anchor, self_win_id));
    } else {
        Z_GUARD.with(|guard| guard.borrow_mut().on_auth_finished(Instant::now()));
        let app = NSApplication::sharedApplication(mtm);
        if app.isActive() {
            try_restore_on_main();
        }
    }
}

fn find_primary_workspace_window(app: &NSApplication) -> Option<Retained<NSWindow>> {
    let windows = app.windows();
    let mut best: Option<(f64, Retained<NSWindow>)> = None;
    for win in windows.iter() {
        if !win.isVisible() || win.isMiniaturized() || win.level() != 0 {
            continue;
        }
        let frame = win.frame();
        if frame.size.width < 200.0 || frame.size.height < 200.0 {
            continue;
        }
        let area = frame.size.width * frame.size.height;
        if best.as_ref().is_none_or(|(best_area, _)| area > *best_area) {
            best = Some((area, win));
        }
    }
    best.map(|(_, w)| w)
}

fn find_window_by_number(app: &NSApplication, win_id: isize) -> Option<Retained<NSWindow>> {
    app.windows()
        .iter()
        .find(|win| win.windowNumber() == win_id && win.isVisible() && !win.isMiniaturized())
}

fn query_on_screen_windows() -> Vec<GlobalWindowInfo> {
    autoreleasepool(|_| {
        // SAFETY: 按 CoreGraphics `CGWindowListCopyWindowInfo` 契约传入合法标志位与 `kCGNullWindowID`，
        // 返回 `+1` 拥有型 `CFArrayRef`（与 `NSArray` 免桥接兼容），由 `Retained::from_raw` 接管释放。
        let raw_arr =
            unsafe { CGWindowListCopyWindowInfo(CG_WINDOW_LIST_ON_SCREEN_NO_DESKTOP, CG_NULL_WINDOW_ID) };
        if raw_arr.is_null() {
            return Vec::new();
        }
        // SAFETY: `raw_arr` 非空且由 `CGWindowListCopyWindowInfo` 按 Create/Copy 规则返回 `+1` 引用计数，
        // `Retained::from_raw` 接管其所有权并在作用域结束时释放。
        let arr: Retained<AnyObject> = match unsafe { Retained::from_raw(raw_arr) } {
            Some(arr) => arr,
            None => return Vec::new(),
        };
        // SAFETY: `arr` 为有效的 `NSArray` 实例，读取元素数量 `count`。
        let count: usize = unsafe { msg_send![&*arr, count] };
        let mut out = Vec::with_capacity(count);
        let width_key = NSString::from_str("Width");
        let height_key = NSString::from_str("Height");
        for idx in 0..count {
            // SAFETY: `idx < count`，调用 `NSArray::objectAtIndex:` 获取窗口字典。
            let dict: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*arr, objectAtIndex: idx] };
            let Some(dict) = dict else {
                continue;
            };
            // SAFETY: `kCGWindowNumber` 等均为 CoreGraphics 静态 `CFStringRef` 常量，`dict` 为有效 `NSDictionary`。
            let num_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: kCGWindowNumber] };
            // SAFETY: 同上，读取窗口所属 PID。
            let pid_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: kCGWindowOwnerPID] };
            // SAFETY: 同上，读取窗口层级。
            let layer_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: kCGWindowLayer] };
            // SAFETY: 同上，读取窗口不透明度。
            let alpha_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: kCGWindowAlpha] };
            // SAFETY: 同上，读取窗口边界字典。
            let bounds_obj: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: kCGWindowBounds] };

            let (Some(num_obj), Some(pid_obj), Some(layer_obj)) = (num_obj, pid_obj, layer_obj)
            else {
                continue;
            };
            // SAFETY: 上述对象均为 CoreGraphics 写入的 `NSNumber`，读取标量值。
            let window_id: isize = unsafe { msg_send![&*num_obj, integerValue] };
            // SAFETY: 同上，`NSNumber` 读取 `intValue`。
            let owner_pid: i32 = unsafe { msg_send![&*pid_obj, intValue] };
            // SAFETY: 同上，`NSNumber` 读取 `intValue`。
            let layer: i32 = unsafe { msg_send![&*layer_obj, intValue] };
            let alpha: f64 = alpha_obj.map_or(1.0, |obj| {
                // SAFETY: `obj` 为 `NSNumber`，读取 `doubleValue`。
                unsafe { msg_send![&*obj, doubleValue] }
            });
            let (width, height) = if let Some(bounds) = bounds_obj {
                // SAFETY: `bounds` 为 `NSDictionary`，读取 `"Width"` 与 `"Height"` 数值对象。
                let w_obj: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*bounds, objectForKey: &*width_key] };
                // SAFETY: 同上，读取 `"Height"`。
                let h_obj: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*bounds, objectForKey: &*height_key] };
                let w = w_obj.map_or(0.0, |obj| {
                    // SAFETY: `obj` 为 `NSNumber`，读取 `doubleValue`。
                    unsafe { msg_send![&*obj, doubleValue] }
                });
                let h = h_obj.map_or(0.0, |obj| {
                    // SAFETY: `obj` 为 `NSNumber`，读取 `doubleValue`。
                    unsafe { msg_send![&*obj, doubleValue] }
                });
                (w, h)
            } else {
                (0.0, 0.0)
            };
            out.push(GlobalWindowInfo {
                window_id,
                owner_pid,
                layer,
                alpha,
                width,
                height,
            });
        }
        out
    })
}

fn try_restore_on_main() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let pressed = NSEvent::pressedMouseButtons();
    let command_held = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command);
    let restore = Z_GUARD.with(|guard| {
        guard
            .borrow_mut()
            .should_restore(Instant::now(), pressed, command_held)
    });
    let Some((self_win_id, anchor)) = restore else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(window) = find_window_by_number(&app, self_win_id) else {
        return;
    };
    match anchor {
        MainWindowAnchor::BelowAny(candidates) => {
            let live = query_on_screen_windows();
            let target = candidates.into_iter().find(|cid| {
                live.iter()
                    .any(|w| w.window_id == *cid && w.layer == 0 && w.alpha > 0.01)
            });
            if let Some(other_win) = target {
                window.orderWindow_relativeTo(NSWindowOrderingMode::Below, other_win);
            } else {
                window.orderBack(None);
            }
            app.deactivate();
        }
        MainWindowAnchor::SendToBack => {
            window.orderBack(None);
            app.deactivate();
        }
        MainWindowAnchor::KeepFrontmost => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(window_id: isize, owner_pid: i32, layer: i32) -> GlobalWindowInfo {
        GlobalWindowInfo {
            window_id,
            owner_pid,
            layer,
            alpha: 1.0,
            width: 800.0,
            height: 600.0,
        }
    }

    #[test]
    fn resolve_anchor_preserves_exact_window_above_main_across_apps() {
        // [Mirror(10), IDE(20), Main(30), Browser(40)] -> 主窗口应钉回 IDE(20) 下方（Mirror(10) 为兜底）
        let list = vec![win(10, 1001, 0), win(20, 2002, 0), win(30, 3003, 0), win(40, 4004, 0)];
        assert_eq!(
            resolve_main_window_anchor(&list, 30, 3003, false),
            MainWindowAnchor::BelowAny(vec![20, 10])
        );

        // [Mirror(10), Main(30), IDE(20)] -> 主窗口应钉回 Mirror(10) 下方
        let list2 = vec![win(10, 1001, 0), win(30, 3003, 0), win(20, 2002, 0)];
        assert_eq!(
            resolve_main_window_anchor(&list2, 30, 3003, false),
            MainWindowAnchor::BelowAny(vec![10])
        );

        // 系统弹窗（layer > 0）不计入普通层锚点
        let list3 = vec![win(99, 9999, 25), win(10, 1001, 0), win(30, 3003, 0)];
        assert_eq!(
            resolve_main_window_anchor(&list3, 30, 3003, false),
            MainWindowAnchor::BelowAny(vec![10])
        );

        // 主窗口已在最顶或 --ui 本就处于激活态 -> 不干涉
        assert_eq!(
            resolve_main_window_anchor(&[win(30, 3003, 0), win(20, 2002, 0)], 30, 3003, false),
            MainWindowAnchor::KeepFrontmost
        );
        assert_eq!(
            resolve_main_window_anchor(&list, 30, 3003, true),
            MainWindowAnchor::KeepFrontmost
        );

        // 主窗口不在当前在屏列表中（位于其他空间） -> SendToBack
        assert_eq!(
            resolve_main_window_anchor(&[win(10, 1001, 0), win(20, 2002, 0)], 30, 3003, false),
            MainWindowAnchor::SendToBack
        );
    }

    #[test]
    fn guard_state_machine_handles_single_bounce_coalescing_expiry_and_user_disarm() {
        let t0 = Instant::now();
        let mut guard = MainWindowUnlockZGuard::new();
        assert_eq!(guard.should_restore(t0, 0, false), None);

        guard.arm(MainWindowAnchor::BelowAny(vec![20, 10]), 30);
        assert_eq!(
            guard.should_restore(t0, 0, false),
            Some((30, MainWindowAnchor::BelowAny(vec![20, 10])))
        );

        // 认证结束后进入 PostFinish 守卫期：首次恢复（WillBecomeActive @ +40ms）将剩余窗口收敛至 100ms，
        // 同一次退场成对的 DidBecomeActive（@ +55ms）仍能通过，随后（@ +180ms）自动撤防为 Inactive。
        guard.on_auth_finished(t0);
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(40), 0, false),
            Some((30, MainWindowAnchor::BelowAny(vec![20, 10])))
        );
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(55), 0, false),
            Some((30, MainWindowAnchor::BelowAny(vec![20, 10])))
        );
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(180), 0, false),
            None
        );
        assert_eq!(guard.phase, GuardPhase::Inactive);

        // PostFinish 空闲超过 POST_FINISH_GUARD_WINDOW（450ms）自动过期撤防。
        guard.arm(MainWindowAnchor::BelowAny(vec![20]), 30);
        guard.on_auth_finished(t0);
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(450), 0, false),
            None
        );
        assert_eq!(guard.phase, GuardPhase::Inactive);

        // 按住用户切窗修饰键（如 Cmd+Tab）时，无论 Armed 还是 PostFinish 均立即撤防。
        guard.arm(MainWindowAnchor::BelowAny(vec![20]), 30);
        assert_eq!(guard.should_restore(t0, 0, true), None);
        assert_eq!(guard.phase, GuardPhase::Inactive);
        assert_eq!(guard.should_restore(t0, 0, false), None);

        guard.arm(MainWindowAnchor::BelowAny(vec![20]), 30);
        guard.on_auth_finished(t0);
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(20), 0, true),
            None
        );
        assert_eq!(guard.phase, GuardPhase::Inactive);
        assert_eq!(
            guard.should_restore(t0 + Duration::from_millis(30), 0, false),
            None
        );

        // 用户物理点击窗口（pressedMouseButtons != 0）时立刻撤防，绝不把用户点开的窗口推回去。
        guard.arm(MainWindowAnchor::BelowAny(vec![20]), 30);
        assert_eq!(guard.should_restore(t0, 1, false), None);
        assert_eq!(guard.phase, GuardPhase::Inactive);
        assert_eq!(guard.should_restore(t0, 0, false), None);
    }
}
