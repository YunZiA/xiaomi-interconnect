//! macOS AppKit 主线程 Metal 投屏窗口及事件桥接。
//!
//! 负责在 AppKit 主事件循环中创建带原生窗口按钮的 `NSWindow` 与 `CAMetalLayer` 承载的自定义 `NSView`，
//! 在主线程构造并驱动 [`WgpuMirrorRenderer`]，并将鼠标/滚轮/悬停与窗口控制事件经由
//! [`MirrorInputHandler`] 转发至投屏会话；后台 `mirror-wgpu-<ip>` 线程仅等待帧信箱与动画节拍，
//! 通过原子合并标志向主队列异步派发渲染刷新。

mod window;

use super::super::window_ipc::MirrorInitStage;
use super::geometry::{
    compute_initial_window_geometry_for_display, compute_window_size_for_display,
};
use super::init_telemetry::{self, MirrorInitFailure};
use super::input::{ChromeAction, MirrorInputHandler};
use super::renderer::{RenderOutcome, WgpuMirrorRenderer};
use super::session_control::{
    query_mirror_focus_generation, query_protocol_video_aspect, MirrorWindowBackend,
};
use super::{notify_mirror_window_closed_backend, LatestFrameMailbox, WgpuReadyResult};
use crate::services::mirror::protocol::command_type;
use dispatch2::DispatchQueue;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{
    define_class, msg_send, AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly,
    ProtocolType,
};
use objc2_app_kit::{
    NSApplication, NSEvent, NSScreen, NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions,
    NSView, NSWindowDelegate, NSWindowOcclusionState, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotification, NSObject, NSObjectProtocol,
    NSPoint, NSRange, NSRangePointer, NSRect, NSSize, NSString,
};
use objc2_quartz_core::{CALayer, CAMetalLayer};
use raw_window_handle::{
    AppKitDisplayHandle, AppKitWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;
use window::MirrorWindow;

/// 控制栏弹簧动画活跃时的刷新节拍（约 60Hz）。
const ANIM_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// 无动画且无新帧时的低功耗空闲检查周期，避免空转消耗 CPU。
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 解锁完成后等待系统 Touch ID 面板完全退场的最长观察窗口。
const POST_UNLOCK_AWAIT_DISMISS: Duration = Duration::from_millis(600);
/// 已置前投屏窗后，兜底拦截系统将焦点回退给同包主窗口的短暂收敛窗口。
const POST_UNLOCK_SETTLE_WINDOW: Duration = Duration::from_millis(350);

/// macOS 前台应用分类，用于区分系统 Touch ID 代理、同包 `--ui` 主工作台与用户切走的其他应用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontmostAppKind {
    /// 当前投屏窗口进程自身。
    SelfMirror,
    /// 同 `.app` 包的另一个进程（即 `--ui` 主工作台窗口）。
    SiblingUiApp,
    /// macOS 系统身份认证弹窗进程（CoreServicesUIAgent / LocalAuthentication / SecurityAgent）。
    SystemAuthAgent,
    /// 其他第三方或系统常规应用。
    OtherApp,
}

fn classify_frontmost_app(
    bundle_id: Option<&str>,
    pid: i32,
    self_bundle_id: Option<&str>,
    self_pid: i32,
) -> FrontmostAppKind {
    if pid == self_pid {
        return FrontmostAppKind::SelfMirror;
    }
    if let Some(bid) = bundle_id {
        if matches!(
            bid,
            "com.apple.CoreServicesUIAgent"
                | "com.apple.LocalAuthentication.UIAgent"
                | "com.apple.SecurityAgent"
                | "com.apple.UserNotificationCenter"
        ) || bid.contains("LocalAuthentication")
            || bid.contains("CoreServicesUIAgent")
            || bid.contains("SecurityAgent")
        {
            return FrontmostAppKind::SystemAuthAgent;
        }
        if self_bundle_id.is_some_and(|self_bid| !self_bid.is_empty() && self_bid == bid) {
            return FrontmostAppKind::SiblingUiApp;
        }
    }
    FrontmostAppKind::OtherApp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusReclaimPhase {
    /// 等待系统认证弹窗淡出，淡出后立即将投屏窗口置前一次。
    AwaitingDismiss { deadline: Instant },
    /// 已置前一次；仅在认证弹窗尾帧仍把焦点回退给同包 `--ui` 主窗口时再兜底一次并立即收口。
    Settling { deadline: Instant },
}

/// 解锁完成后的单次事件驱动焦点恢复守卫，防止 Touch ID 关闭后 macOS 将 `--ui` 主窗口抬升到投屏窗之上。
struct PostUnlockFocusGuard {
    last_focus_gen: u64,
    phase: Option<FocusReclaimPhase>,
}

impl PostUnlockFocusGuard {
    fn new(initial_gen: u64) -> Self {
        Self {
            last_focus_gen: initial_gen,
            phase: None,
        }
    }

    fn is_active(&self) -> bool {
        self.phase.is_some()
    }

    fn observe_generation(&mut self, next_gen: u64, now: Instant) {
        if next_gen != self.last_focus_gen {
            self.last_focus_gen = next_gen;
            if next_gen > 0 {
                self.phase = Some(FocusReclaimPhase::AwaitingDismiss {
                    deadline: now + POST_UNLOCK_AWAIT_DISMISS,
                });
            }
        }
    }

    /// 按当前前台应用与窗口焦点态推进状态机；返回 `true` 时调用方应在释放状态锁后置前投屏窗口。
    fn step(&mut self, now: Instant, frontmost: FrontmostAppKind, is_key: bool) -> bool {
        let Some(phase) = self.phase else {
            return false;
        };
        match phase {
            FocusReclaimPhase::AwaitingDismiss { deadline } => {
                if now >= deadline {
                    self.phase = None;
                    return false;
                }
                match frontmost {
                    FrontmostAppKind::SystemAuthAgent => false,
                    FrontmostAppKind::SelfMirror if is_key => {
                        self.phase = Some(FocusReclaimPhase::Settling { deadline });
                        false
                    }
                    FrontmostAppKind::SelfMirror
                    | FrontmostAppKind::SiblingUiApp
                    | FrontmostAppKind::OtherApp => {
                        self.phase = Some(FocusReclaimPhase::Settling {
                            deadline: now + POST_UNLOCK_SETTLE_WINDOW,
                        });
                        true
                    }
                }
            }
            FocusReclaimPhase::Settling { deadline } => {
                if now >= deadline {
                    self.phase = None;
                    return false;
                }
                match frontmost {
                    FrontmostAppKind::SystemAuthAgent | FrontmostAppKind::SelfMirror => false,
                    FrontmostAppKind::SiblingUiApp => {
                        // 仅执行最后一次兜底置前并立即收口，绝不与用户手动切回主窗口对抗。
                        self.phase = None;
                        true
                    }
                    FrontmostAppKind::OtherApp => {
                        self.phase = None;
                        false
                    }
                }
            }
        }
    }
}

/// 在主线程查询当前 macOS 前台应用类型，不额外依赖 `objc2-app-kit` 的 `NSWorkspace` 特性。
fn current_frontmost_app_kind() -> FrontmostAppKind {
    autoreleasepool(|_| {
        let self_pid = std::process::id() as i32;
        let self_bundle_id = AnyClass::get(c"NSBundle").and_then(|cls| {
            // SAFETY: `cls` 已由 `AnyClass::get(c"NSBundle")` 确认存在，调用标准类方法 `mainBundle`。
            let main_bundle: Option<Retained<AnyObject>> = unsafe { msg_send![cls, mainBundle] };
            let bundle = main_bundle?;
            // SAFETY: `bundle` 为有效 `NSBundle` 实例，读取只读属性 `bundleIdentifier`。
            let bid: Option<Retained<NSString>> = unsafe { msg_send![&*bundle, bundleIdentifier] };
            bid.map(|s| s.to_string())
        });
        let Some(ws_cls) = AnyClass::get(c"NSWorkspace") else {
            return FrontmostAppKind::OtherApp;
        };
        // SAFETY: `ws_cls` 已由 `AnyClass::get(c"NSWorkspace")` 确认存在，调用标准类方法 `sharedWorkspace`。
        let ws: Option<Retained<AnyObject>> = unsafe { msg_send![ws_cls, sharedWorkspace] };
        let Some(ws) = ws else {
            return FrontmostAppKind::OtherApp;
        };
        // SAFETY: `ws` 为有效 `NSWorkspace` 实例，读取只读属性 `frontmostApplication`。
        let front: Option<Retained<AnyObject>> = unsafe { msg_send![&*ws, frontmostApplication] };
        let Some(front) = front else {
            return FrontmostAppKind::OtherApp;
        };
        // SAFETY: `front` 为有效 `NSRunningApplication` 实例，读取只读 `processIdentifier` 与 `bundleIdentifier`。
        let front_pid: i32 = unsafe { msg_send![&*front, processIdentifier] };
        // SAFETY: `front` 为有效 `NSRunningApplication` 实例，读取可空只读属性 `bundleIdentifier`。
        let front_bid: Option<Retained<NSString>> = unsafe { msg_send![&*front, bundleIdentifier] };
        let front_bid_str = front_bid.map(|s| s.to_string());
        classify_frontmost_app(
            front_bid_str.as_deref(),
            front_pid,
            self_bundle_id.as_deref(),
            self_pid,
        )
    })
}

/// 在主线程将未最小化的投屏窗口置前并获焦（必须在释放 `controller` 借用后调用，避免触发代理重入）。
fn bring_window_to_front_on_main(window: &MirrorWindow) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if window.isMiniaturized() {
        return;
    }
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    window.makeKeyAndOrderFront(None);
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSApp: *mut AnyObject;
}

/// CoreGraphics `CGColorSpace` 不透明类型声明，确保 `objc2` 调试态参数与返回值编码匹配 `^{CGColorSpace=}`。
#[repr(C)]
struct CGColorSpace {
    _priv: [u8; 0],
}

// SAFETY: `CGColorSpace` 为 CoreGraphics 不透明结构体指针，`RefEncode` 编码严格匹配 ObjC 运行时的 `^{CGColorSpace=}`。
unsafe impl RefEncode for CGColorSpace {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColorSpace", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: *const std::ffi::c_void;
    fn CGColorSpaceCreateWithName(name: *const std::ffi::c_void) -> *mut CGColorSpace;
    fn CGColorSpaceRelease(space: *mut CGColorSpace);
    #[cfg(test)]
    fn CGColorSpaceGetName(space: *const CGColorSpace) -> *const std::ffi::c_void;
}

#[cfg(test)]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFEqual(cf1: *const std::ffi::c_void, cf2: *const std::ffi::c_void) -> u8;
}

/// 为单个 `CAMetalLayer`（或已确认是 `CAMetalLayer` 的 `CALayer`）显式绑定 `kCGColorSpaceSRGB`
/// 并立即释放临时 `CGColorSpaceRef`。
///
/// `wgpu-hal` 在每次 `surface.configure` 时会将 `CAMetalLayer.colorspace` 重置为 `nil`
///（macOS 广色域屏幕上等价于未做色彩管理的 Display P3），因此需在创建与配置后显式重设。
fn apply_srgb_colorspace_to_metal_layer_ref(layer: &CALayer) {
    // SAFETY: `kCGColorSpaceSRGB` 为 CoreGraphics 静态常量，`CGColorSpaceCreateWithName` 返回非空引用后
    // 经 `CAMetalLayer.setColorspace:` 传递并立即 `CGColorSpaceRelease` 避免泄漏。
    unsafe {
        let cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if !cs.is_null() {
            let _: () = msg_send![layer, setColorspace: cs];
            CGColorSpaceRelease(cs);
        }
    }
}

fn apply_srgb_colorspace_to_metal_layer(layer: &CAMetalLayer) {
    apply_srgb_colorspace_to_metal_layer_ref(layer);
}

/// 递归扫描 `CALayer` 及其所有子层，为所有 `CAMetalLayer` 显式绑定 `kCGColorSpaceSRGB`，
/// 同时兼容 `wgpu-hal` 复用宿主主层或挂载子 `CAMetalLayer` 两种模式。
fn apply_srgb_colorspace_to_layer_tree(layer: &CALayer) {
    // SAFETY: `layer` 为有效主线程 `CALayer` 引用，查询其 ObjC 运行时类型与子层数组。
    let (is_metal, sublayers): (bool, Option<Retained<NSArray<CALayer>>>) = unsafe {
        let is_metal: bool = msg_send![layer, isKindOfClass: CAMetalLayer::class()];
        let sublayers: Option<Retained<NSArray<CALayer>>> = msg_send![layer, sublayers];
        (is_metal, sublayers)
    };
    if is_metal {
        apply_srgb_colorspace_to_metal_layer_ref(layer);
    }
    if let Some(sublayers) = sublayers {
        for sub in sublayers.iter() {
            apply_srgb_colorspace_to_layer_tree(&sub);
        }
    }
}

/// 为投屏视图关联的 `CAMetalLayer` 层树统一应用 sRGB 色彩空间。
fn apply_srgb_colorspace_to_view(view: &MirrorMetalView) {
    if let Some(layer) = view.layer() {
        apply_srgb_colorspace_to_layer_tree(&layer);
    }
}

/// 渲染一帧并在交换链发生重建（`Reconfigured`）后立即重设 sRGB 色彩空间，
/// 防止 `wgpu-hal` 在 `surface.configure` 时将 `CAMetalLayer.colorspace` 清回 `nil`。
fn render_frame_preserving_srgb(
    renderer: &mut WgpuMirrorRenderer,
    view: Option<&MirrorMetalView>,
) -> RenderOutcome {
    let outcome = renderer.render_frame();
    if outcome == RenderOutcome::Reconfigured {
        if let Some(view) = view {
            apply_srgb_colorspace_to_view(view);
        }
    }
    outcome
}

/// 后台泵线程与主队列渲染之间的背压门闩，确保同一时刻最多仅有一个渲染任务在途，
/// 彻底消除主线程尚未消费帧时后台线程的忙等空转与主队列洪泛。
struct MainTickState {
    in_flight: bool,
    anim_active: bool,
    consumed_seq: u64,
}

struct MainTickGate {
    state: Mutex<MainTickState>,
    cvar: Condvar,
}

impl MainTickGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(MainTickState {
                in_flight: false,
                anim_active: false,
                consumed_seq: 0,
            }),
            cvar: Condvar::new(),
        }
    }

    /// 若当前已有主线程渲染任务在途，则在 `Condvar` 上阻塞等待其完成或会话停止。
    fn wait_until_idle(&self, alive: &AtomicBool, stop_flag: &AtomicBool) -> Option<(u64, bool)> {
        let mut guard = self.state.lock().ok()?;
        while guard.in_flight {
            if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
                return None;
            }
            let (next_guard, _) = self
                .cvar
                .wait_timeout(guard, Duration::from_millis(50))
                .ok()?;
            guard = next_guard;
        }
        if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            return None;
        }
        Some((guard.consumed_seq, guard.anim_active))
    }

    fn mark_in_flight(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.in_flight = true;
        }
    }

    fn finish_tick(&self, consumed_seq: Option<u64>, anim_active: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.in_flight = false;
            if let Some(seq) = consumed_seq {
                guard.consumed_seq = seq;
            }
            guard.anim_active = anim_active;
        }
        self.cvar.notify_all();
    }

    fn notify_all(&self) {
        let _guard = self.state.lock();
        self.cvar.notify_all();
    }
}

/// 主线程单次渲染任务的 RAII 完成守卫，确保无论提前返回还是正常结束，
/// 仅在 `tick_render_on_main` 完全执行完毕后才释放 `in_flight` 并唤醒泵线程。
struct TickCompleteGuard {
    gate: Arc<MainTickGate>,
    consumed_seq: Option<u64>,
    anim_active: bool,
}

impl TickCompleteGuard {
    fn new(gate: Arc<MainTickGate>) -> Self {
        Self {
            gate,
            consumed_seq: None,
            anim_active: false,
        }
    }

    fn record(&mut self, consumed_seq: u64, anim_active: bool) {
        self.consumed_seq = Some(consumed_seq);
        self.anim_active = anim_active;
    }
}

impl Drop for TickCompleteGuard {
    fn drop(&mut self) {
        self.gate.finish_tick(self.consumed_seq, self.anim_active);
    }
}

/// 检测 AppKit 主事件循环是否正在运行。
///
/// 在无 GUI 的 `cargo test` 环境下 `NSApp` 为空或尚未进入运行态，
/// 提前返回 `false` 以避免向未运行的主队列派发任务导致死锁或超时。
pub(super) fn is_appkit_running() -> bool {
    // SAFETY: 读取 AppKit 全局单例指针 `NSApp`；非空时调用只读属性 `-[NSApplication isRunning]`。
    unsafe {
        let app = NSApp;
        if app.is_null() {
            return false;
        }
        msg_send![app, isRunning]
    }
}

/// 将 AppKit 视图内左下角原点的逻辑点坐标转换为物理像素左上角坐标。
pub(super) fn appkit_point_to_physical_px(
    point_x: f64,
    point_y: f64,
    view_height_pt: f64,
    backing_scale: f64,
) -> (f32, f32) {
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale
    } else {
        1.0
    };
    let px = (point_x * scale) as f32;
    let py = ((view_height_pt - point_y) * scale) as f32;
    (px, py)
}

/// 将 AppKit 逻辑点尺寸换算为物理像素尺寸（至少为 `1x1`）。
pub(super) fn logical_size_to_physical_px(
    width_pt: f64,
    height_pt: f64,
    backing_scale: f64,
) -> (u32, u32) {
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale
    } else {
        1.0
    };
    let w = (width_pt * scale).round().max(1.0) as u32;
    let h = (height_pt * scale).round().max(1.0) as u32;
    (w, h)
}

/// 主线程持有的投屏窗口控制器状态，由 `Rc<RefCell<...>>` 独占管理，绝不跨线程直接访问。
struct MirrorControllerState {
    renderer: Option<WgpuMirrorRenderer>,
    input: MirrorInputHandler,
    window: Option<Retained<MirrorWindow>>,
    view: Option<Retained<MirrorMetalView>>,
    delegate: Option<Retained<MirrorWindowDelegate>>,
    source_ip: String,
    context: MirrorWindowBackend,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    last_seq: u64,
    tick_gate: Arc<MainTickGate>,
    last_window_aspect: f32,
    focus_guard: PostUnlockFocusGuard,
    closed: bool,
}

type SharedController = Rc<RefCell<MirrorControllerState>>;

/// 跨线程传递的主线程控制器不透明指针包装；仅在主队列异步闭包中解引用，
/// 并由退出阶段的唯一清理闭包通过 `Rc::from_raw` 回收所有权。
#[derive(Clone, Copy)]
struct MainThreadControllerHandle(usize);

// SAFETY: `MainThreadControllerHandle` 仅存储不透明地址用于跨线程传递到主队列，
// 所有解引用与引用计数操作均严格限定在主线程闭包中执行。
unsafe impl Send for MainThreadControllerHandle {}
// SAFETY: 同上，该包装类型不提供任何非主线程解引用能力，可安全在主队列任务间共享。
unsafe impl Sync for MainThreadControllerHandle {}

impl MainThreadControllerHandle {
    fn from_rc(rc: &SharedController) -> Self {
        Self(Rc::into_raw(Rc::clone(rc)) as usize)
    }

    /// 借用主线程控制器（仅限主线程且在 `into_rc` 回收前调用）。
    unsafe fn borrow_rc(self) -> Option<SharedController> {
        let ptr = self.0 as *const RefCell<MirrorControllerState>;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 调用方保证当前位于主线程且 `into_rc` 尚未回收；先递增强引用计数再构造 `Rc`，保持原有强引用平衡。
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }

    /// 回收创建时持有的强引用（仅限主线程退出清理时调用一次）。
    unsafe fn into_rc(self) -> Option<SharedController> {
        let ptr = self.0 as *const RefCell<MirrorControllerState>;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 调用方保证当前位于主线程且仅在退出阶段调用一次，精确匹配 `from_rc` 的 `Rc::into_raw`。
        unsafe { Some(Rc::from_raw(ptr)) }
    }
}

struct MirrorViewIvars {
    controller: RefCell<Option<SharedController>>,
    marked_text: RefCell<String>,
    marked_selection: RefCell<NSRange>,
    ime_anchor: RefCell<NSPoint>,
}

define_class!(
    /// 承载 `CAMetalLayer` 并处理指针/滚轮/悬停事件的自定义 `NSView`。
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiaomiMirrorMetalView"]
    #[ivars = MirrorViewIvars]
    struct MirrorMetalView;

    impl MirrorMetalView {
        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let Some(window) = self.window() else {
                return;
            };
            if !window.isKeyWindow() {
                return;
            }
            if let Some(code) = macos_android_keycode(event.keyCode()) {
                let ime_owns_key = !self.ivars().marked_text.borrow().is_empty()
                    && matches!(event.keyCode(), 36 | 48 | 51 | 123..=126);
                if !ime_owns_key {
                    if let Some(controller) = self.controller() {
                        let state = controller.borrow();
                        if !state.closed {
                            state.input.on_android_key(code, 0);
                        }
                    }
                    return;
                }
            }
            let events = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&events);
        }

        #[unsafe(method_id(makeBackingLayer))]
        fn make_backing_layer(&self) -> Retained<CALayer> {
            let layer = CAMetalLayer::new();
            layer.setOpaque(false);
            apply_srgb_colorspace_to_metal_layer(&layer);
            Retained::into_super(layer)
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(window) = self.window() {
                let _ = window.makeFirstResponder(Some(self));
            }
            self.ivars().ime_anchor.replace(event.locationInWindow());
            let Some(controller) = self.controller() else {
                return;
            };
            let Some((x, y)) = self.event_physical_pos(event) else {
                return;
            };
            let action = {
                let mut state_guard = controller.borrow_mut();
                let state = &mut *state_guard;
                if state.closed {
                    return;
                }
                let Some(renderer) = state.renderer.as_mut() else {
                    return;
                };
                let win_w = renderer.surface_config.width as f32;
                let win_h = renderer.surface_config.height as f32;
                let rect = renderer.compute_video_rect();
                let act = state.input.on_left_down(x, y, win_w, win_h, rect);
                if matches!(act, ChromeAction::Redraw) {
                    renderer.pressed_id = state.input.pressed_id;
                    render_frame_preserving_srgb(renderer, state.view.as_deref());
                }
                act
            };
            if matches!(action, ChromeAction::StartWindowDrag) {
                if let Some(window) = self.window() {
                    window.performWindowDragWithEvent(event);
                }
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.handle_pointer_move(event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.handle_pointer_move(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let Some(controller) = self.controller() else {
                return;
            };
            let mut state_guard = controller.borrow_mut();
            let state = &mut *state_guard;
            if state.closed {
                return;
            }
            if state.input.on_pointer_leave() {
                let hover_id = state.input.hover_id;
                if let Some(renderer) = state.renderer.as_mut() {
                    renderer.hover_id = hover_id;
                    render_frame_preserving_srgb(renderer, state.view.as_deref());
                }
                state.mailbox.notify_waiters();
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let Some(controller) = self.controller() else {
                return;
            };
            let Some((x, y)) = self.event_physical_pos(event) else {
                return;
            };
            let pin_change = {
                let mut state_guard = controller.borrow_mut();
                let state = &mut *state_guard;
                if state.closed {
                    return;
                }
                let Some(renderer) = state.renderer.as_mut() else {
                    return;
                };
                let win_w = renderer.surface_config.width as f32;
                let win_h = renderer.surface_config.height as f32;
                let rect = renderer.compute_video_rect();
                let action = state.input.on_left_up(x, y, win_w, win_h, rect);
                renderer.pressed_id = state.input.pressed_id;
                let change = match action {
                    ChromeAction::TogglePin => {
                        renderer.is_pinned = !renderer.is_pinned;
                        state.window.clone().map(|window| (window, renderer.is_pinned))
                    }
                    ChromeAction::Redraw => None,
                    _ => return,
                };
                render_frame_preserving_srgb(renderer, state.view.as_deref());
                change
            };

            if let Some((window, pinned)) = pin_change {
                window.set_pinned(pinned);
            }
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, _event: &NSEvent) {
            let Some(controller) = self.controller() else {
                return;
            };
            let state = controller.borrow();
            if !state.closed {
                state.input.control.send_android_command(command_type::BACK);
            }
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            // AppKit 中键编号固定为 2
            if event.buttonNumber() != 2 {
                return;
            }
            let Some(controller) = self.controller() else {
                return;
            };
            let state = controller.borrow();
            if !state.closed {
                state.input.control.send_android_command(command_type::HOME);
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let delta_y = event.scrollingDeltaY();
            if delta_y.abs() <= 0.01 {
                return;
            }
            let Some(controller) = self.controller() else {
                return;
            };
            let Some((x, y)) = self.event_physical_pos(event) else {
                return;
            };
            let state = controller.borrow();
            if state.closed {
                return;
            }
            let Some(renderer) = state.renderer.as_ref() else {
                return;
            };
            let rect = renderer.compute_video_rect();
            state
                .input
                .control
                .send_scroll_swipe(x, y, delta_y > 0.0, rect);
        }
    }

    unsafe impl NSTextInputClient for MirrorMetalView {
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insertText_replacementRange(
            &self,
            string: &AnyObject,
            _replacement_range: NSRange,
        ) {
            let Some(text) = text_from_input_object(string) else {
                return;
            };
            self.ivars().marked_text.borrow_mut().clear();
            self.ivars().marked_selection.replace(NSRange::new(0, 0));
            if let Some(controller) = self.controller() {
                let state = controller.borrow();
                if !state.closed {
                    state.input.on_text_input(&text);
                }
            }
        }

        #[unsafe(method(doCommandBySelector:))]
        unsafe fn doCommandBySelector(&self, selector: objc2::runtime::Sel) {
            if !self.ivars().marked_text.borrow().is_empty() {
                return;
            }
            let code = if selector == objc2::sel!(deleteBackward:) {
                Some(67)
            } else if selector == objc2::sel!(deleteForward:) {
                Some(112)
            } else if selector == objc2::sel!(insertNewline:) {
                Some(66)
            } else if selector == objc2::sel!(insertTab:) {
                Some(61)
            } else if selector == objc2::sel!(moveLeft:) {
                Some(21)
            } else if selector == objc2::sel!(moveRight:) {
                Some(22)
            } else if selector == objc2::sel!(moveUp:) {
                Some(19)
            } else if selector == objc2::sel!(moveDown:) {
                Some(20)
            } else if selector == objc2::sel!(moveToBeginningOfLine:) {
                Some(122)
            } else if selector == objc2::sel!(moveToEndOfLine:) {
                Some(123)
            } else if selector == objc2::sel!(pageUp:) {
                Some(92)
            } else if selector == objc2::sel!(pageDown:) {
                Some(93)
            } else if selector == objc2::sel!(cancelOperation:) {
                Some(111)
            } else {
                None
            };
            if let (Some(code), Some(controller)) = (code, self.controller()) {
                let state = controller.borrow();
                if !state.closed {
                    state.input.on_android_key(code, 0);
                }
            }
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn setMarkedText_selectedRange_replacementRange(
            &self,
            string: &AnyObject,
            selected_range: NSRange,
            _replacement_range: NSRange,
        ) {
            if let Some(text) = text_from_input_object(string) {
                self.ivars().marked_text.replace(text);
                self.ivars().marked_selection.replace(selected_range);
            }
        }

        #[unsafe(method(unmarkText))]
        fn unmarkText(&self) {
            self.ivars().marked_text.borrow_mut().clear();
            self.ivars().marked_selection.replace(NSRange::new(0, 0));
        }

        #[unsafe(method(selectedRange))]
        fn selectedRange(&self) -> NSRange {
            *self.ivars().marked_selection.borrow()
        }

        #[unsafe(method(markedRange))]
        fn markedRange(&self) -> NSRange {
            let marked_text = self.ivars().marked_text.borrow();
            if marked_text.is_empty() {
                NSRange::new(usize::MAX, 0)
            } else {
                NSRange::new(0, marked_text.encode_utf16().count())
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn hasMarkedText(&self) -> bool {
            !self.ivars().marked_text.borrow().is_empty()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributedSubstringForProposedRange_actualRange(
            &self,
            _range: NSRange,
            actual_range: NSRangePointer,
        ) -> Option<Retained<objc2_foundation::NSAttributedString>> {
            if !actual_range.is_null() {
                unsafe { actual_range.write(NSRange::new(usize::MAX, 0)) };
            }
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn validAttributesForMarkedText(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::from_slice(&[])
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn firstRectForCharacterRange_actualRange(
            &self,
            _range: NSRange,
            actual_range: NSRangePointer,
        ) -> NSRect {
            if !actual_range.is_null() {
                unsafe { actual_range.write(NSRange::new(usize::MAX, 0)) };
            }
            let Some(window) = self.window() else {
                return NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
            };
            let anchor = *self.ivars().ime_anchor.borrow();
            window.convertRectToScreen(NSRect::new(anchor, NSSize::new(1.0, 20.0)))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn characterIndexForPoint(&self, _point: NSPoint) -> usize {
            usize::MAX
        }
    }
);

fn text_from_input_object(object: &AnyObject) -> Option<String> {
    object
        .downcast_ref::<NSString>()
        .map(NSString::to_string)
        .or_else(|| {
            object
                .downcast_ref::<NSAttributedString>()
                .map(|text| text.string().to_string())
        })
}

fn macos_android_keycode(key_code: u16) -> Option<u32> {
    match key_code {
        36 | 76 => Some(66),
        48 => Some(61),
        51 => Some(67),
        53 => Some(111),
        115 => Some(122),
        116 => Some(92),
        117 => Some(112),
        119 => Some(123),
        121 => Some(93),
        123 => Some(21),
        124 => Some(22),
        125 => Some(20),
        126 => Some(19),
        _ => None,
    }
}

impl MirrorMetalView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MirrorViewIvars {
            controller: RefCell::new(None),
            marked_text: RefCell::new(String::new()),
            marked_selection: RefCell::new(NSRange::new(0, 0)),
            ime_anchor: RefCell::new(NSPoint::new(0.0, 0.0)),
        });
        // SAFETY: 已持有主线程 `MainThreadMarker`，调用父类 `NSView` 的指定初始化器 `initWithFrame:`。
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_controller(&self, controller: Option<SharedController>) {
        *self.ivars().controller.borrow_mut() = controller;
    }

    fn controller(&self) -> Option<SharedController> {
        self.ivars().controller.borrow().clone()
    }

    fn event_physical_pos(&self, event: &NSEvent) -> Option<(f32, f32)> {
        let local = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        let scale = self.window().map(|w| w.backingScaleFactor()).unwrap_or(1.0);
        Some(appkit_point_to_physical_px(
            local.x,
            local.y,
            bounds.size.height,
            scale,
        ))
    }

    fn handle_pointer_move(&self, event: &NSEvent) {
        let Some(controller) = self.controller() else {
            return;
        };
        let Some((x, y)) = self.event_physical_pos(event) else {
            return;
        };
        let mut state_guard = controller.borrow_mut();
        let state = &mut *state_guard;
        if state.closed {
            return;
        }
        let Some(renderer) = state.renderer.as_mut() else {
            return;
        };
        let win_w = renderer.surface_config.width as f32;
        let win_h = renderer.surface_config.height as f32;
        let rect = renderer.compute_video_rect();
        if state.input.on_pointer_move(x, y, win_w, win_h, rect) {
            renderer.hover_id = state.input.hover_id;
            render_frame_preserving_srgb(renderer, state.view.as_deref());
            state.mailbox.notify_waiters();
        }
    }
}

struct MirrorDelegateIvars {
    controller: RefCell<Option<SharedController>>,
}

define_class!(
    /// 监听窗口尺寸变化、屏幕 DPI 切换与关闭事件的 `NSWindowDelegate`。
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "XiaomiMirrorWindowDelegate"]
    #[ivars = MirrorDelegateIvars]
    struct MirrorWindowDelegate;

    // SAFETY: `MirrorWindowDelegate` 继承自 `NSObject`，满足 `NSObjectProtocol` 协议要求。
    unsafe impl NSObjectProtocol for MirrorWindowDelegate {}

    // SAFETY: `MirrorWindowDelegate` 在主线程实现所需 `NSWindowDelegate` 回调且方法签名与 AppKit 协议一致。
    unsafe impl NSWindowDelegate for MirrorWindowDelegate {
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            if let Some(controller) = self.controller() {
                sync_surface_size_on_main(&controller);
            }
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            if let Some(controller) = self.controller() {
                sync_surface_size_on_main(&controller);
            }
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            let Some(controller) = self.controller() else {
                return;
            };
            let mut state_guard = controller.borrow_mut();
            let state = &mut *state_guard;
            if state.closed {
                return;
            }
            let is_visible = state
                .window
                .as_ref()
                .is_some_and(|w| w.occlusionState().contains(NSWindowOcclusionState::Visible));
            if is_visible {
                if let Some(renderer) = state.renderer.as_mut() {
                    render_frame_preserving_srgb(renderer, state.view.as_deref());
                }
            }
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            let Some(controller) = self.controller() else {
                return;
            };
            let window_to_focus = {
                let mut state_guard = controller.borrow_mut();
                let state = &mut *state_guard;
                if state.closed || !state.focus_guard.is_active() {
                    return;
                }
                let frontmost = current_frontmost_app_kind();
                if state.focus_guard.step(Instant::now(), frontmost, false) {
                    state.window.clone()
                } else {
                    None
                }
            };
            if let Some(window) = window_to_focus {
                bring_window_to_front_on_main(&window);
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            if let Some(controller) = self.controller() {
                // `windowWillClose:` 触发时窗口已在关闭流程中，无需再次调用 `window.close()`。
                close_controller_on_main(&controller, false);
            }
        }
    }
);

impl MirrorWindowDelegate {
    fn new(mtm: MainThreadMarker, controller: SharedController) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MirrorDelegateIvars {
            controller: RefCell::new(Some(controller)),
        });
        // SAFETY: 已持有主线程 `MainThreadMarker`，调用父类 `NSObject` 的 `init` 初始化器。
        unsafe { msg_send![super(this), init] }
    }

    fn set_controller(&self, controller: Option<SharedController>) {
        *self.ivars().controller.borrow_mut() = controller;
    }

    fn controller(&self) -> Option<SharedController> {
        self.ivars().controller.borrow().clone()
    }
}

/// 同步 `CAMetalLayer.contentsScale` 与 `WgpuMirrorRenderer` 物理尺寸并重绘。
fn sync_surface_size_on_main(controller: &SharedController) -> Option<RenderOutcome> {
    let mut state_guard = controller.borrow_mut();
    let state = &mut *state_guard;
    if state.closed {
        return None;
    }
    let (Some(window), Some(view)) = (state.window.as_ref(), state.view.as_ref()) else {
        return None;
    };
    let scale = window.backingScaleFactor();
    if let Some(layer) = view.layer() {
        layer.setContentsScale(scale);
    }
    let bounds = view.bounds();
    let (phys_w, phys_h) =
        logical_size_to_physical_px(bounds.size.width, bounds.size.height, scale);
    if let Some(renderer) = state.renderer.as_mut() {
        let titlebar_height = window.titlebar_height_px();
        window.set_controls_alpha(state.input.chrome_anim);
        state.input.native_titlebar_height = titlebar_height;
        renderer.native_titlebar_height = titlebar_height;
        renderer.resize(phys_w, phys_h);
        // `renderer.resize` 内部会重新调用 `surface.configure`，随后需重新锁定 sRGB 色彩空间。
        apply_srgb_colorspace_to_view(view);
        return Some(render_frame_preserving_srgb(renderer, Some(view)));
    }
    None
}

/// 获取当前主屏幕可用区域逻辑宽高（点）。
fn current_screen_logical_size(mtm: MainThreadMarker) -> (u32, u32) {
    if let Some(screen) = NSScreen::mainScreen(mtm) {
        let visible = screen.visibleFrame();
        return (
            visible.size.width.round().max(640.0) as u32,
            visible.size.height.round().max(480.0) as u32,
        );
    }
    (1440, 900)
}

/// 获取当前主屏幕的 DPI 缩放因子（Retina 为 2.0，普通屏为 1.0）。
fn current_screen_backing_scale(mtm: MainThreadMarker) -> f32 {
    NSScreen::mainScreen(mtm)
        .map(|screen| screen.backingScaleFactor() as f32)
        .filter(|scale| scale.is_finite() && *scale > 0.25)
        .unwrap_or(1.0)
}

/// 按视频宽高比调整普通窗口；原生全屏期间只更新视频布局，由 AppKit 管理窗口尺寸。
fn resize_window_for_aspect_on_main(controller: &SharedController, aspect: f32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let (screen_w, screen_h) = current_screen_logical_size(mtm);
    let window_opt = {
        let state = controller.borrow();
        if state.closed {
            return;
        }
        state.window.clone()
    };
    if let Some(window) = window_opt {
        let backing_scale = (window.backingScaleFactor() as f32).max(0.25);
        let titlebar_pt = window.titlebar_height_px() / backing_scale;
        let (nw, nh) = compute_window_size_for_display(
            screen_w,
            screen_h,
            aspect,
            1.0,
            backing_scale,
            titlebar_pt,
        );
        if !window.styleMask().contains(NSWindowStyleMask::FullScreen) {
            window.setContentSize(NSSize::new(nw as f64, nh as f64));
        }
        sync_surface_size_on_main(controller);
    }
}

/// 主线程单帧刷新：推进控制栏弹簧动画、暂存最新 YUV 帧、检测横竖屏宽高比变化并渲染。
/// 返回 `(last_seq, anim_active)` 供后台泵线程选择 16ms 动画节拍或 100ms 空闲节拍。
fn tick_render_on_main(controller: &SharedController) -> (u64, bool) {
    let (pending_resize, window_to_focus, consumed_seq, anim_active) = {
        let mut state_guard = controller.borrow_mut();
        let state = &mut *state_guard;
        if state.closed {
            return (state.last_seq, false);
        }
        if !state.alive.load(Ordering::Acquire) || state.stop_flag.load(Ordering::Acquire) {
            let seq = state.last_seq;
            drop(state_guard);
            close_controller_on_main(controller, true);
            return (seq, false);
        }

        let now = Instant::now();
        let focus_gen = query_mirror_focus_generation(&state.context, &state.source_ip);
        state.focus_guard.observe_generation(focus_gen, now);
        let window_to_focus = if state.focus_guard.is_active() {
            let is_key = state.window.as_ref().is_some_and(|w| w.isKeyWindow());
            let frontmost = current_frontmost_app_kind();
            if state.focus_guard.step(now, frontmost, is_key) {
                state.window.clone()
            } else {
                None
            }
        } else {
            None
        };
        let focus_guard_active = state.focus_guard.is_active();

        let mut needs_redraw = false;
        let anim_active = state.input.tick_animation();
        if anim_active {
            let chrome_anim = state.input.chrome_anim;
            if let Some(window) = state.window.as_ref() {
                window.set_controls_alpha(chrome_anim);
            }
            if let Some(renderer) = state.renderer.as_mut() {
                renderer.chrome_anim = chrome_anim;
                needs_redraw = true;
            }
        }

        let mut last_seq = state.last_seq;
        let next_frame = state.mailbox.take_if_newer(&mut last_seq);
        state.last_seq = last_seq;

        let mut aspect_resize = None;
        if let Some(frame) = next_frame {
            if let Some(renderer) = state.renderer.as_mut() {
                renderer.stage_frame(frame);
                needs_redraw = true;
            }
        } else {
            let proto_aspect = query_protocol_video_aspect(&state.context, &state.source_ip);
            if let Some(renderer) = state.renderer.as_mut() {
                if let Some(aspect) = proto_aspect {
                    if !renderer.has_video || (aspect > 1.0) != (renderer.video_aspect > 1.0) {
                        renderer.video_aspect = aspect;
                    }
                }
                if renderer.poll_corner_radii_changed() {
                    needs_redraw = true;
                }
            }
        }

        if let Some(renderer) = state.renderer.as_ref() {
            if (renderer.video_aspect - state.last_window_aspect).abs() > 0.06 {
                let next_aspect = renderer.video_aspect;
                state.last_window_aspect = next_aspect;
                aspect_resize = Some(next_aspect);
            }
        }

        if needs_redraw && aspect_resize.is_none() {
            if let Some(renderer) = state.renderer.as_mut() {
                render_frame_preserving_srgb(renderer, state.view.as_deref());
            }
        }
        (
            aspect_resize,
            window_to_focus,
            last_seq,
            anim_active || focus_guard_active,
        )
    };

    if let Some(aspect) = pending_resize {
        resize_window_for_aspect_on_main(controller, aspect);
    }
    if let Some(window) = window_to_focus {
        bring_window_to_front_on_main(&window);
    }
    (consumed_seq, anim_active)
}

/// 幂等关闭主线程窗口、释放 wgpu 渲染器并通知投屏会话结束。
fn close_controller_on_main(controller: &SharedController, close_ns_window: bool) {
    let (window_opt, source_ip, context, stop_flag) = {
        let mut state = controller.borrow_mut();
        if state.closed {
            return;
        }
        state.closed = true;
        state.alive.store(false, Ordering::Release);
        state.stop_flag.store(true, Ordering::Release);
        state.mailbox.notify_waiters();
        state.tick_gate.notify_all();

        // 先释放 wgpu surface 与渲染器，避免在 NSView 销毁后继续持有 Metal layer 引用。
        state.renderer = None;
        if let Some(view) = state.view.take() {
            view.set_controller(None);
        }
        if let Some(delegate) = state.delegate.take() {
            delegate.set_controller(None);
        }
        let window_opt = state.window.take();
        if let Some(win) = window_opt.as_ref() {
            win.setDelegate(None);
        }
        (
            window_opt,
            state.source_ip.clone(),
            state.context.clone(),
            state.stop_flag.clone(),
        )
    };

    notify_mirror_window_closed_backend(&context, &source_ip, &stop_flag);
    if close_ns_window {
        if let Some(window) = window_opt {
            window.close();
        }
    }
}

/// 在 AppKit 主线程创建窗口、`CAMetalLayer` 视图、代理与 `WgpuMirrorRenderer`。
fn create_window_on_main(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    tick_gate: Arc<MainTickGate>,
    context: MirrorWindowBackend,
) -> Result<MainThreadControllerHandle, MirrorInitFailure> {
    let t_win = std::time::Instant::now();
    let Some(mtm) = MainThreadMarker::new() else {
        let reason = "macOS 投屏窗口必须在主线程创建";
        init_telemetry::log_stage_failed(
            MirrorInitStage::NativeWindow,
            t_win.elapsed(),
            "invalid_state",
            &reason,
        );
        return Err(MirrorInitFailure::new(
            MirrorInitStage::NativeWindow,
            reason,
        ));
    };
    let (screen_w, screen_h) = current_screen_logical_size(mtm);
    let initial_backing_scale = current_screen_backing_scale(mtm);
    const DEFAULT_MACOS_TITLEBAR_PT: f32 = 28.0;
    let initial_aspect = query_protocol_video_aspect(&context, &source_ip).unwrap_or(9.0 / 20.0);
    let (init_w_pt, init_h_pt, init_x_pt, init_y_pt) = compute_initial_window_geometry_for_display(
        screen_w,
        screen_h,
        initial_aspect,
        initial_backing_scale,
        DEFAULT_MACOS_TITLEBAR_PT,
    );

    let (origin_x, origin_y) = if let Some(screen) = NSScreen::mainScreen(mtm) {
        let visible = screen.visibleFrame();
        // AppKit 屏幕坐标系原点位于左下角，将顶部偏移换算为底部坐标。
        let y_from_bottom =
            visible.origin.y + (visible.size.height - init_h_pt as f64 - init_y_pt as f64).max(0.0);
        (visible.origin.x + init_x_pt as f64, y_from_bottom)
    } else {
        (init_x_pt as f64, init_y_pt as f64)
    };

    let frame = NSRect::new(
        NSPoint::new(origin_x, origin_y),
        NSSize::new(init_w_pt as f64, init_h_pt as f64),
    );
    let window = MirrorWindow::new(mtm, frame, &title);

    let backing_scale = window.backingScaleFactor();
    let actual_titlebar_pt = window.titlebar_height_px() / (backing_scale as f32).max(0.25);
    let (final_w_pt, final_h_pt) = if (actual_titlebar_pt - DEFAULT_MACOS_TITLEBAR_PT).abs() > 0.5
        || ((backing_scale as f32) - initial_backing_scale).abs() > 0.05
    {
        let (w, h) = compute_window_size_for_display(
            screen_w,
            screen_h,
            initial_aspect,
            1.0,
            backing_scale as f32,
            actual_titlebar_pt,
        );
        window.setContentSize(NSSize::new(w as f64, h as f64));
        (w, h)
    } else {
        (init_w_pt, init_h_pt)
    };

    let view_frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(final_w_pt as f64, final_h_pt as f64),
    );
    let view = MirrorMetalView::new(mtm, view_frame);
    view.setWantsLayer(true);

    if let Some(layer) = view.layer() {
        layer.setContentsScale(backing_scale);
        layer.setOpaque(false);
    }

    // 注册全视图可见区跟踪区域，接收悬停与离开事件以驱动控制栏显隐动画。
    let tracking_opts = NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::MouseMoved
        | NSTrackingAreaOptions::ActiveAlways
        | NSTrackingAreaOptions::InVisibleRect;
    let owner: &AnyObject = view.as_ref();
    // SAFETY: 在主线程构造 `NSTrackingArea` 并绑定到 `view`；`view` 在移除/释放前持续持有该跟踪区域。
    let tracking_area = unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            view_frame,
            tracking_opts,
            Some(owner),
            None,
        )
    };
    view.addTrackingArea(&tracking_area);
    window.setContentView(Some(&view));

    let Some(view_ptr) = NonNull::new(Retained::as_ptr(&view) as *mut std::ffi::c_void) else {
        let reason = "macOS 投屏视图句柄无效";
        init_telemetry::log_stage_failed(
            MirrorInitStage::NativeWindow,
            t_win.elapsed(),
            "internal",
            &reason,
        );
        window.close();
        return Err(MirrorInitFailure::new(
            MirrorInitStage::NativeWindow,
            reason,
        ));
    };
    init_telemetry::log_stage_ok(MirrorInitStage::NativeWindow, t_win.elapsed());
    let raw_display = RawDisplayHandle::AppKit(AppKitDisplayHandle::new());
    let raw_window = RawWindowHandle::AppKit(AppKitWindowHandle::new(view_ptr));
    let (phys_w, phys_h) =
        logical_size_to_physical_px(final_w_pt as f64, final_h_pt as f64, backing_scale);

    // SAFETY: `view_ptr` 指向主线程已挂载 `CAMetalLayer` 的有效 `MirrorMetalView`，
    // 且 `close_controller_on_main` 保证先释放 `renderer` 再释放 `view` 与 `window`。
    let mut renderer =
        match unsafe { WgpuMirrorRenderer::new(raw_display, raw_window, phys_w, phys_h) } {
            Ok(r) => r,
            Err(err) => {
                warn!("初始化 macOS Metal 投屏渲染器失败: {err}");
                window.close();
                return Err(err.into_failure("初始化 macOS Metal 投屏渲染器失败"));
            }
        };
    // `WgpuMirrorRenderer::new` 首次 `surface.configure` 完成后，显式锁定层树内所有 `CAMetalLayer` 为 sRGB。
    apply_srgb_colorspace_to_view(&view);
    renderer.source_ip = source_ip.clone();
    renderer.context = context.clone();
    renderer.video_aspect = initial_aspect;
    context.register_window_open(&source_ip, stop_flag.clone());

    let initial_focus_gen = query_mirror_focus_generation(&context, &source_ip);
    let controller = Rc::new(RefCell::new(MirrorControllerState {
        renderer: Some(renderer),
        input: MirrorInputHandler::new(source_ip.clone(), context.clone()),
        window: Some(window.clone()),
        view: Some(view.clone()),
        delegate: None,
        source_ip,
        context,
        mailbox,
        alive,
        stop_flag,
        last_seq: 0,
        tick_gate,
        last_window_aspect: initial_aspect,
        focus_guard: PostUnlockFocusGuard::new(initial_focus_gen),
        closed: false,
    }));

    let delegate = MirrorWindowDelegate::new(mtm, Rc::clone(&controller));
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    view.set_controller(Some(Rc::clone(&controller)));
    controller.borrow_mut().delegate = Some(delegate);

    let t_first = std::time::Instant::now();
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    window.makeKeyAndOrderFront(None);
    let first_outcome = sync_surface_size_on_main(&controller);
    init_telemetry::log_first_frame(t_first.elapsed(), first_outcome);

    Ok(MainThreadControllerHandle::from_rc(&controller))
}

/// 后台泵循环：先通过 `MainTickGate` 等待在途主线程渲染彻底完成，再按动画/空闲节拍等待帧信箱，
/// 避免主线程尚未消费帧时 0ns 空转占满 P-core。
fn run_pump_loop_with_dispatcher<F>(
    mailbox: &LatestFrameMailbox,
    alive: &AtomicBool,
    stop_flag: &AtomicBool,
    gate: &MainTickGate,
    mut dispatch_tick: F,
) where
    F: FnMut(),
{
    while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
        let Some((consumed_seq, anim_active)) = gate.wait_until_idle(alive, stop_flag) else {
            break;
        };
        let wait_timeout = if anim_active {
            ANIM_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        };
        mailbox.wait_for_newer(consumed_seq, wait_timeout);
        if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            break;
        }
        gate.mark_in_flight();
        dispatch_tick();
    }
}

pub(super) fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<WgpuReadyResult>,
    context: MirrorWindowBackend,
) {
    // 严格守卫：无 AppKit 主事件循环时立即返回，禁止阻塞等待主队列。
    if !is_appkit_running() {
        let reason = "macOS 投屏窗口子进程必须在主线程启动";
        init_telemetry::log_stage_failed(
            MirrorInitStage::NativeWindow,
            Duration::ZERO,
            "invalid_state",
            &reason,
        );
        let _ = ready_tx.send(Err(MirrorInitFailure::new(
            MirrorInitStage::NativeWindow,
            reason,
        )));
        return;
    }

    let (init_tx, init_rx) =
        mpsc::sync_channel::<Result<MainThreadControllerHandle, MirrorInitFailure>>(1);
    let tick_gate = Arc::new(MainTickGate::new());
    let source_ip_main = source_ip.clone();
    let title_main = title;
    let mailbox_main = mailbox.clone();
    let alive_main = alive.clone();
    let stop_main = stop_flag.clone();
    let tick_gate_main = Arc::clone(&tick_gate);
    let context_main = context.clone();

    DispatchQueue::main().exec_async(move || {
        autoreleasepool(|_| {
            let handle = create_window_on_main(
                source_ip_main,
                title_main,
                mailbox_main,
                alive_main,
                stop_main,
                tick_gate_main,
                context_main,
            );
            let _ = init_tx.send(handle);
        });
    });

    let t_main_wait = std::time::Instant::now();
    let handle = match init_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(handle)) => handle,
        Ok(Err(failure)) => {
            let _ = ready_tx.send(Err(failure));
            return;
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::ReadyForward,
                t_main_wait.elapsed(),
                "timeout",
                &"timeout",
            );
            let _ = ready_tx.send(Err(MirrorInitFailure::new(
                MirrorInitStage::ReadyForward,
                "等待 macOS 主队列创建投屏窗口超时",
            )));
            return;
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::ReadyForward,
                t_main_wait.elapsed(),
                "disconnected",
                &"disconnected",
            );
            let _ = ready_tx.send(Err(MirrorInitFailure::new(
                MirrorInitStage::ReadyForward,
                "等待 macOS 主队列创建投屏窗口失败: disconnected",
            )));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));

    run_pump_loop_with_dispatcher(&mailbox, &alive, &stop_flag, &tick_gate, || {
        let gate_for_main = Arc::clone(&tick_gate);
        DispatchQueue::main().exec_async(move || {
            autoreleasepool(|_| {
                let mut guard = TickCompleteGuard::new(gate_for_main);
                // SAFETY: 本闭包运行在 AppKit 主队列上，且泵循环结束后才派发 `into_rc` 清理闭包（主队列 FIFO 保序）。
                if let Some(controller) = unsafe { handle.borrow_rc() } {
                    let (seq, anim) = tick_render_on_main(&controller);
                    guard.record(seq, anim);
                }
            });
        });
    });

    alive.store(false, Ordering::Release);
    stop_flag.store(true, Ordering::Release);
    tick_gate.notify_all();

    // 在主队列安全关闭窗口并释放渲染器与控制器强引用。
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    DispatchQueue::main().exec_async(move || {
        autoreleasepool(|_| {
            // SAFETY: 泵循环已退出且主队列 FIFO 保证所有先前 `borrow_rc` 闭包均已执行完毕，此处唯一一次回收控制器强引用。
            if let Some(controller) = unsafe { handle.into_rc() } {
                close_controller_on_main(&controller, true);
            }
            let _ = done_tx.send(());
        });
    });
    let _ = done_rx.recv_timeout(Duration::from_millis(500));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_view_registers_as_an_appkit_text_input_client() {
        let protocol = <dyn NSTextInputClient>::protocol().expect("AppKit 输入法协议已加载");
        let conforms: bool =
            unsafe { msg_send![MirrorMetalView::class(), conformsToProtocol: protocol] };
        assert!(conforms);
    }

    #[test]
    fn text_edit_keys_map_to_android_keycodes() {
        assert_eq!(macos_android_keycode(51), Some(67));
        assert_eq!(macos_android_keycode(36), Some(66));
        assert_eq!(macos_android_keycode(123), Some(21));
        assert_eq!(macos_android_keycode(124), Some(22));
    }

    #[test]
    fn appkit_bottom_left_points_convert_to_top_left_physical_pixels() {
        // Retina 2x 屏下，视图高度 800pt：
        // 左下角 (0, 0) -> 物理左上角坐标 (0, 1600)
        assert_eq!(
            appkit_point_to_physical_px(0.0, 0.0, 800.0, 2.0),
            (0.0, 1600.0)
        );
        // 左上角 (0, 800) -> 物理左上角坐标 (0, 0)
        assert_eq!(
            appkit_point_to_physical_px(0.0, 800.0, 800.0, 2.0),
            (0.0, 0.0)
        );
        // 中心点 (200, 400) -> (400, 800)
        assert_eq!(
            appkit_point_to_physical_px(200.0, 400.0, 800.0, 2.0),
            (400.0, 800.0)
        );
        // 非法缩放因子回退 1.0
        assert_eq!(
            appkit_point_to_physical_px(100.0, 150.0, 500.0, 0.0),
            (100.0, 350.0)
        );
        assert_eq!(logical_size_to_physical_px(390.0, 844.0, 2.0), (780, 1688));
        assert_eq!(logical_size_to_physical_px(0.0, 0.0, 2.0), (1, 1));
        assert_eq!(
            logical_size_to_physical_px(400.0, 600.0, f64::NAN),
            (400, 600)
        );
    }

    #[test]
    fn metal_layer_explicitly_uses_srgb_colorspace() {
        let layer = CAMetalLayer::new();
        apply_srgb_colorspace_to_metal_layer(&layer);
        // SAFETY: 读取 `CAMetalLayer.colorspace` 并通过 CoreGraphics/CoreFoundation 只读函数校验其名称等于 `kCGColorSpaceSRGB`。
        unsafe {
            let cs: *const CGColorSpace = msg_send![&*layer, colorspace];
            assert!(!cs.is_null(), "CAMetalLayer 应显式设置 sRGB colorspace");
            let name = CGColorSpaceGetName(cs);
            assert!(
                !name.is_null(),
                "CGColorSpaceGetName 应返回有效色彩空间名称"
            );
            assert_ne!(
                CFEqual(name, kCGColorSpaceSRGB),
                0,
                "CAMetalLayer colorspace 必须精确匹配 kCGColorSpaceSRGB"
            );
        }
    }

    #[test]
    fn non_running_appkit_guard_returns_false_without_deadlock() {
        assert!(!is_appkit_running());
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        run_platform_wgpu_window(
            "192.0.2.10".to_string(),
            "测试投屏窗口".to_string(),
            Arc::new(LatestFrameMailbox::default()),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            ready_tx,
            MirrorWindowBackend::default(),
        );
        assert!(matches!(
            ready_rx.recv_timeout(Duration::from_millis(200)),
            Ok(Err(_))
        ));
    }

    #[test]
    fn pump_loop_blocks_instead_of_busy_spinning_while_tick_in_flight() {
        use super::super::DecodedYuvFrame;
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        let dummy_frame =
            || DecodedYuvFrame::yuv420p(4, 4, vec![16; 16], vec![128; 4], vec![128; 4]);

        let mailbox = Arc::new(LatestFrameMailbox::default());
        let alive = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(MainTickGate::new());
        let dispatch_count = Arc::new(AtomicUsize::new(0));
        let (tick_tx, tick_rx) = mpsc::channel::<()>();

        // 推入第 1 帧使 mailbox.has_newer(0) == true。
        mailbox.publish(dummy_frame());

        let mb = Arc::clone(&mailbox);
        let al = Arc::clone(&alive);
        let st = Arc::clone(&stop_flag);
        let gt = Arc::clone(&gate);
        let dc = Arc::clone(&dispatch_count);
        let pump_thread = std::thread::spawn(move || {
            run_pump_loop_with_dispatcher(&mb, &al, &st, &gt, || {
                dc.fetch_add(1, Ordering::SeqCst);
                let _ = tick_tx.send(());
            });
        });

        // 收到第 1 次派发后模拟主线程慢渲染 60ms（期间不清除 in_flight）。
        assert!(tick_rx.recv_timeout(Duration::from_millis(100)).is_ok());
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            dispatch_count.load(Ordering::SeqCst),
            1,
            "主线程在途渲染期间泵线程不得重复派发或空转"
        );

        // 消费第 1 帧并标记无动画空闲，随后 120ms 内最多触发少量空闲节拍。
        let mut seq = 0u64;
        assert!(mailbox.take_if_newer(&mut seq).is_some());
        gate.finish_tick(Some(seq), false);

        let idle_start = Instant::now();
        while idle_start.elapsed() < Duration::from_millis(120) {
            if tick_rx.recv_timeout(Duration::from_millis(20)).is_ok() {
                let _ = mailbox.take_if_newer(&mut seq);
                gate.finish_tick(Some(seq), false);
            }
        }
        let count_after_idle = dispatch_count.load(Ordering::SeqCst);
        assert!(
            count_after_idle <= 3,
            "空闲 120ms 派发次数应受 100ms 空闲节拍限制，实际为 {count_after_idle}"
        );

        // 推入第 2 帧后应在 40ms 内立即唤醒并派发。
        let wake_start = Instant::now();
        mailbox.publish(dummy_frame());
        assert!(
            tick_rx.recv_timeout(Duration::from_millis(40)).is_ok(),
            "新帧到达后应在 40ms 内唤醒泵线程（已耗时 {:?}）",
            wake_start.elapsed()
        );
        let _ = mailbox.take_if_newer(&mut seq);
        gate.finish_tick(Some(seq), false);

        // 设置 stop_flag 并通知后应在 100ms 内干净退出。
        let exit_start = Instant::now();
        stop_flag.store(true, Ordering::Release);
        mailbox.notify_waiters();
        gate.notify_all();
        pump_thread.join().expect("泵线程应正常退出");
        assert!(
            exit_start.elapsed() < Duration::from_millis(100),
            "停止信号下发后泵线程应在 100ms 内退出"
        );
    }

    #[test]
    fn post_unlock_focus_classifier_distinguishes_self_sibling_auth_and_other_apps() {
        let self_bid = Some("com.xiaomi.interconnect");
        assert_eq!(
            classify_frontmost_app(self_bid, 100, self_bid, 100),
            FrontmostAppKind::SelfMirror
        );
        assert_eq!(
            classify_frontmost_app(self_bid, 200, self_bid, 100),
            FrontmostAppKind::SiblingUiApp
        );
        assert_eq!(
            classify_frontmost_app(Some("com.apple.CoreServicesUIAgent"), 300, self_bid, 100),
            FrontmostAppKind::SystemAuthAgent
        );
        assert_eq!(
            classify_frontmost_app(
                Some("com.apple.LocalAuthentication.UIAgent"),
                301,
                self_bid,
                100,
            ),
            FrontmostAppKind::SystemAuthAgent
        );
        assert_eq!(
            classify_frontmost_app(Some("com.google.Chrome"), 400, self_bid, 100),
            FrontmostAppKind::OtherApp
        );
    }

    #[test]
    fn post_unlock_focus_guard_reclaims_from_sibling_ui_without_looping_or_stealing_other_apps() {
        let t0 = Instant::now();
        let mut guard = PostUnlockFocusGuard::new(0);
        assert!(!guard.is_active());

        // 1. 收到焦点恢复代次：若系统认证弹窗仍在淡出，先等待；淡出后主窗口抢焦立即收回一次。
        guard.observe_generation(1, t0);
        assert!(guard.is_active());
        assert!(!guard.step(
            t0 + Duration::from_millis(20),
            FrontmostAppKind::SystemAuthAgent,
            false
        ));
        assert!(guard.step(
            t0 + Duration::from_millis(60),
            FrontmostAppKind::SiblingUiApp,
            false
        ));
        // 进入 Settling 后，若尾帧再被同包主窗口抢焦一次，仅做最后一次兜底并立即收口，绝不死循环。
        assert!(guard.is_active());
        assert!(guard.step(
            t0 + Duration::from_millis(90),
            FrontmostAppKind::SiblingUiApp,
            false
        ));
        assert!(!guard.is_active());
        assert!(!guard.step(
            t0 + Duration::from_millis(120),
            FrontmostAppKind::SiblingUiApp,
            false
        ));

        // 2. Settling 阶段若用户主动切换到其他第三方应用，立即停止守卫且绝不抢焦点。
        guard.observe_generation(2, t0 + Duration::from_secs(1));
        assert!(guard.step(
            t0 + Duration::from_secs(1) + Duration::from_millis(10),
            FrontmostAppKind::SiblingUiApp,
            false,
        ));
        assert!(guard.is_active());
        assert!(!guard.step(
            t0 + Duration::from_secs(1) + Duration::from_millis(50),
            FrontmostAppKind::OtherApp,
            false,
        ));
        assert!(!guard.is_active());
    }
}
