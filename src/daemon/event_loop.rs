//! 三端零 GPUI 后台守护进程主循环。
//!
//! - Linux：纯 Tokio 循环（`ksni` 走 D-Bus，零 GTK/X11/Wayland/Vulkan 依赖）。
//! - Windows：主线程运行原生 `user32` 消息循环（`MsgWaitForMultipleObjects` + `PeekMessageW`），
//!   由后台 Tokio 任务通过 `PostThreadMessageW` 唤醒。
//! - macOS：主线程以 `NSApplicationActivationPolicy::Accessory` 运行无 Dock、无窗口的 `NSApplication::run()`，
//!   由后台 Tokio 任务通过 `DispatchQueue::main()` 派发托盘图标更新与退出信号。

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Notify;

use crate::runtime::Runtime;

use super::supervisor::ChildSupervisor;

fn make_tray_callbacks(
    open_notify: &Arc<Notify>,
    quit_notify: &Arc<Notify>,
) -> (Arc<dyn Fn() + Send + Sync>, Arc<dyn Fn() + Send + Sync>) {
    let open = Arc::clone(open_notify);
    let quit = Arc::clone(quit_notify);
    (
        Arc::new(move || open.notify_one()),
        Arc::new(move || quit.notify_one()),
    )
}

/// 在当前主线程运行平台专属的后台守护进程事件循环，直到收到退出指令或系统终止信号。
pub(super) fn run(
    runtime: Arc<Runtime>,
    supervisor: Arc<ChildSupervisor>,
    open_notify: Arc<Notify>,
    quit_notify: Arc<Notify>,
    on_open_mishare_send: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
) {
    #[cfg(target_os = "linux")]
    {
        let _ = on_open_mishare_send;
        linux::run(runtime, supervisor, open_notify, quit_notify);
    }

    #[cfg(target_os = "windows")]
    {
        let _ = on_open_mishare_send;
        windows_loop::run(runtime, supervisor, open_notify, quit_notify);
    }

    #[cfg(target_os = "macos")]
    macos::run(runtime, supervisor, open_notify, quit_notify, on_open_mishare_send);

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (runtime, supervisor, open_notify, on_open_mishare_send);
        crate::host::async_rt::shared_runtime().block_on(async move {
            quit_notify.notified().await;
        });
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Arc;
    use std::time::Instant;

    use tokio::signal::unix::{SignalKind, signal};
    use tokio::sync::Notify;

    use crate::runtime::Runtime;

    use super::super::supervisor::ChildSupervisor;
    use super::super::tray::{AppTrayManager, TrayInitConfig};
    use super::make_tray_callbacks;

    pub(super) fn run(
        runtime: Arc<Runtime>,
        supervisor: Arc<ChildSupervisor>,
        open_notify: Arc<Notify>,
        quit_notify: Arc<Notify>,
    ) {
        let (on_open, on_quit) = make_tray_callbacks(&open_notify, &quit_notify);
        let mut tray = match AppTrayManager::init(TrayInitConfig { on_open, on_quit }) {
            Ok(tray) => Some(tray),
            Err(err) => {
                tracing::warn!(%err, "Linux 系统托盘初始化失败，后台服务继续运行");
                None
            }
        };

        crate::host::async_rt::shared_runtime().block_on(async move {
            let mut sigint = signal(SignalKind::interrupt()).ok();
            let mut sigterm = signal(SignalKind::terminate()).ok();

            loop {
                let next_flash_due = tray.as_ref().and_then(AppTrayManager::next_change);
                tokio::select! {
                    biased;
                    _ = quit_notify.notified() => break,
                    _ = async {
                        if let Some(sig) = sigint.as_mut() {
                            let _ = sig.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => break,
                    _ = async {
                        if let Some(sig) = sigterm.as_mut() {
                            let _ = sig.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => break,
                    _ = open_notify.notified() => {
                        supervisor.activate_or_spawn_ui();
                    }
                    _ = runtime.wait_for_tray_flash_change() => {
                        let requested = runtime.take_tray_flash_requested();
                        if let Some(tray) = tray.as_mut() {
                            tray.refresh_locale();
                            if runtime.tray_flash_enabled() {
                                if requested {
                                    tray.trigger_flash();
                                }
                            } else {
                                tray.cancel_flash();
                            }
                        }
                    }
                    _ = async {
                        if let Some(due) = next_flash_due {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        if let (Some(tray), Some(due)) = (tray.as_mut(), next_flash_due) {
                            // 使用 `max(due)` 消除 Tokio 定时器亚毫秒级提前唤醒导致的空转。
                            tray.tick_flash(Instant::now().max(due));
                        }
                    }
                }
            }
        });
    }
}

#[cfg(target_os = "windows")]
mod windows_loop {
    use std::sync::Arc;
    use std::time::Instant;

    use tokio::sync::{Notify, watch};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
        PostThreadMessageW, QS_ALLINPUT, TranslateMessage, WM_APP, WM_QUIT,
    };

    use crate::runtime::Runtime;

    use super::super::supervisor::ChildSupervisor;
    use super::super::tray::{AppTrayManager, TrayInitConfig};
    use super::make_tray_callbacks;

    const WM_APP_OPEN: u32 = WM_APP + 1;
    const WM_APP_QUIT: u32 = WM_APP + 2;
    const WM_APP_FLASH: u32 = WM_APP + 3;
    const WM_APP_TOGGLE_COMPAT_RENDER: u32 = WM_APP + 4;

    pub(super) fn run(
        runtime: Arc<Runtime>,
        supervisor: Arc<ChildSupervisor>,
        open_notify: Arc<Notify>,
        quit_notify: Arc<Notify>,
    ) {
        // SAFETY: `GetCurrentThreadId` 为无前置条件的只读 Win32 线程查询，返回当前主线程 ID 供后台任务跨线程投递消息。
        let main_tid = unsafe { GetCurrentThreadId() };
        let (on_open, on_quit) = make_tray_callbacks(&open_notify, &quit_notify);
        let compat_toggle_notify = Arc::new(Notify::new());
        let on_toggle_compat_render: Arc<dyn Fn() + Send + Sync> = {
            let notify = Arc::clone(&compat_toggle_notify);
            Arc::new(move || notify.notify_one())
        };
        let compat_render_checked = crate::host::ui_prefs::load(supervisor.data_dir()).compat_render;
        let mut tray = match AppTrayManager::init(TrayInitConfig {
            on_open,
            on_quit,
            compat_render_checked,
            on_toggle_compat_render,
        }) {
            Ok(tray) => Some(tray),
            Err(err) => {
                tracing::warn!(%err, "Windows 系统托盘初始化失败，后台服务继续运行");
                None
            }
        };

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let bridge_rt = Arc::clone(&runtime);
        let bridge_task = crate::host::async_rt::shared_runtime().spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = quit_notify.notified() => {
                        // SAFETY: `main_tid` 为仍在运行 Win32 消息循环的主线程 ID，`WM_APP_QUIT` 为自定义无指针负载消息。
                        unsafe {
                            let _ = PostThreadMessageW(main_tid, WM_APP_QUIT, WPARAM(0), LPARAM(0));
                        }
                        break;
                    }
                    res = tokio::signal::ctrl_c() => {
                        if res.is_ok() {
                            // SAFETY: `main_tid` 为主线程 ID，`WM_APP_QUIT` 为自定义无指针负载消息。
                            unsafe {
                                let _ = PostThreadMessageW(main_tid, WM_APP_QUIT, WPARAM(0), LPARAM(0));
                            }
                            break;
                        }
                    }
                    _ = open_notify.notified() => {
                        // SAFETY: `main_tid` 为主线程 ID，`WM_APP_OPEN` 为自定义无指针负载消息。
                        unsafe {
                            let _ = PostThreadMessageW(main_tid, WM_APP_OPEN, WPARAM(0), LPARAM(0));
                        }
                    }
                    _ = compat_toggle_notify.notified() => {
                        // SAFETY: `main_tid` 为主线程 ID，`WM_APP_TOGGLE_COMPAT_RENDER` 为自定义无指针负载消息。
                        unsafe {
                            let _ = PostThreadMessageW(
                                main_tid,
                                WM_APP_TOGGLE_COMPAT_RENDER,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    _ = bridge_rt.wait_for_tray_flash_change() => {
                        // SAFETY: `main_tid` 为主线程 ID，`WM_APP_FLASH` 为自定义无指针负载消息。
                        unsafe {
                            let _ = PostThreadMessageW(main_tid, WM_APP_FLASH, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            }
        });

        let mut msg = MSG::default();
        'main_loop: loop {
            let timeout_ms = match tray.as_ref().and_then(AppTrayManager::next_change) {
                Some(due) => {
                    let remain = due.saturating_duration_since(Instant::now());
                    remain.as_millis().min(u32::MAX as u128).max(1) as u32
                }
                None => INFINITE,
            };

            // SAFETY: 当前位于 Win32 UI 主线程，`&mut msg` 为有效栈变量；`MsgWaitForMultipleObjects`、`PeekMessageW`、`TranslateMessage` 与 `DispatchMessageW` 均操作本线程消息队列。
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, false, timeout_ms, QS_ALLINPUT);
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    match msg.message {
                        WM_QUIT | WM_APP_QUIT => break 'main_loop,
                        WM_APP_OPEN => {
                            if let Some(tray) = tray.as_ref() {
                                tray.set_compat_render_checked(
                                    crate::host::ui_prefs::load(supervisor.data_dir()).compat_render,
                                );
                            }
                            supervisor.activate_or_spawn_ui();
                        }
                        WM_APP_TOGGLE_COMPAT_RENDER => {
                            let next_enabled = tray.as_ref().map_or_else(
                                || !crate::host::ui_prefs::load(supervisor.data_dir()).compat_render,
                                AppTrayManager::is_compat_render_checked,
                            );
                            match crate::host::ui_prefs::set_compat_render(
                                supervisor.data_dir(),
                                next_enabled,
                            ) {
                                Ok(()) => {
                                    if let Some(tray) = tray.as_ref() {
                                        tray.set_compat_render_checked(next_enabled);
                                    }
                                    tracing::info!(
                                        status = i64::from(next_enabled),
                                        "已切换 Windows 图形兼容模式配置"
                                    );
                                    supervisor.restart_ui_if_running();
                                }
                                Err(err) => {
                                    if let Some(tray) = tray.as_ref() {
                                        tray.set_compat_render_checked(!next_enabled);
                                    }
                                    tracing::warn!(%err, "保存 Windows 图形兼容模式配置失败");
                                }
                            }
                        }
                        WM_APP_FLASH => {
                            let requested = runtime.take_tray_flash_requested();
                            if let Some(tray) = tray.as_mut() {
                                tray.refresh_locale();
                                if runtime.tray_flash_enabled() {
                                    if requested {
                                        tray.trigger_flash();
                                    }
                                } else {
                                    tray.cancel_flash();
                                }
                            }
                        }
                        _ => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
            }

            if let Some(tray) = tray.as_mut() {
                tray.tick_flash(Instant::now());
            }
        }

        let _ = stop_tx.send(true);
        bridge_task.abort();
        drop(tray);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, define_class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
    };
    use objc2_foundation::{NSArray, NSNotification, NSObject, NSPoint, NSURL};
    use tokio::signal::unix::{SignalKind, signal};
    use tokio::sync::{Notify, watch};

    use crate::runtime::Runtime;

    use super::super::supervisor::ChildSupervisor;
    use super::super::tray::{AppTrayManager, TrayFlashState, TrayInitConfig};
    use super::make_tray_callbacks;

    /// 将常驻后台守护进程收敛为 `Accessory`（无 Dock 图标、无菜单栏抢占），未生效时打印诊断日志。
    fn ensure_daemon_accessory_policy(mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
            && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
        {
            tracing::warn!(
                "macOS 后台守护进程切换 Accessory 激活策略未生效，请确认 .app 的 Info.plist 已包含 LSUIElement=true"
            );
        }
    }

    struct DaemonDelegateIvars {
        open_notify: Arc<Notify>,
        on_open_mishare_send: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "XiaomiInterconnectDaemonAppDelegate"]
        #[ivars = DaemonDelegateIvars]
        struct DaemonAppDelegate;

        impl DaemonAppDelegate {
            /// 启动完成时再次收敛为 `Accessory`，防止裸二进制启动或系统启动回调期间误注册 Dock 图标。
            #[unsafe(method(applicationDidFinishLaunching:))]
            fn application_did_finish_launching(&self, _notification: &NSNotification) {
                if let Some(mtm) = MainThreadMarker::new() {
                    ensure_daemon_accessory_policy(mtm);
                }
            }

            /// 响应 macOS 重新打开应用事件（如点击程序坞图标或再次打开 `.app`），触发唤醒或拉起 `--ui`。
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn application_should_handle_reopen(
                &self,
                _sender: &NSApplication,
                _has_visible_windows: Bool,
            ) -> Bool {
                self.ivars().open_notify.notify_one();
                Bool::YES
            }

            /// 响应自定义 URL Scheme（如访达扩展发起的 `xiaomi-interconnect://mishare-send`）。
            #[unsafe(method(application:openURLs:))]
            fn application_open_urls(&self, _application: &NSApplication, urls: &NSArray<NSURL>) {
                let count = urls.count();
                let mut raw_urls = Vec::with_capacity(count);
                for idx in 0..count {
                    let url = urls.objectAtIndex(idx);
                    if let Some(abs) = url.absoluteString() {
                        raw_urls.push(abs.to_string());
                    }
                }
                if let Some(paths) = crate::host::finder_send::consume_urls(&raw_urls) {
                    (self.ivars().on_open_mishare_send)(paths);
                }
            }
        }
    );

    impl DaemonAppDelegate {
        fn new(
            open_notify: Arc<Notify>,
            on_open_mishare_send: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
        ) -> Retained<Self> {
            let this = Self::alloc().set_ivars(DaemonDelegateIvars {
                open_notify,
                on_open_mishare_send,
            });
            // SAFETY: 父类 `NSObject` 的无参 `init` 始终有效。
            unsafe { msg_send![super(this), init] }
        }
    }

    thread_local! {
        /// 仅在主线程访问的 macOS 托盘实例，避免跨线程传递 `!Send` AppKit 句柄。
        static MAIN_TRAY: RefCell<Option<AppTrayManager>> = const { RefCell::new(None) };
    }

    fn dispatch_tray_visual(flash_on: bool) {
        DispatchQueue::main().exec_async(move || {
            MAIN_TRAY.with(|slot| {
                if let Some(tray) = slot.borrow().as_ref() {
                    tray.set_flash_visual(flash_on);
                }
            });
        });
    }

    fn dispatch_tray_locale() {
        DispatchQueue::main().exec_async(|| {
            MAIN_TRAY.with(|slot| {
                if let Some(tray) = slot.borrow().as_ref() {
                    tray.refresh_locale();
                }
            });
        });
    }

    fn stop_macos_app(mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        app.stop(None);
        // `NSApplication::stop` 需等待下一条事件才跳出 `run()`，投递空应用事件立刻唤醒；
        // `context` 参数在 AppKit 中固定传 `nil`，直接通过 `msg_send!` 调用避免额外引入 `NSGraphicsContext` 特性。
        // SAFETY: 已持有 `MainThreadMarker` 确保运行在主线程；选择器签名与 AppKit `NSEvent` 类方法严格一致，空 `context` 指针为官方文档允许值。
        let event: Option<Retained<NSEvent>> = unsafe {
            msg_send![
                NSEvent::class(),
                otherEventWithType: NSEventType::ApplicationDefined,
                location: NSPoint::new(0.0, 0.0),
                modifierFlags: NSEventModifierFlags::empty(),
                timestamp: 0.0f64,
                windowNumber: 0isize,
                context: std::ptr::null::<AnyObject>(),
                subtype: 0i16,
                data1: 0isize,
                data2: 0isize,
            ]
        };
        if let Some(event) = event {
            app.postEvent_atStart(&event, true);
        }
    }

    pub(super) fn run(
        runtime: Arc<Runtime>,
        supervisor: Arc<ChildSupervisor>,
        open_notify: Arc<Notify>,
        quit_notify: Arc<Notify>,
        on_open_mishare_send: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    ) {
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::error!("macOS 后台守护进程主循环必须在主线程执行");
            return;
        };

        let app = NSApplication::sharedApplication(mtm);
        // 无 Dock 图标、无菜单栏抢占、无 NSWindow / Metal 上下文。
        ensure_daemon_accessory_policy(mtm);

        // 注册应用代理以承接系统级 reopen 与自定义 URL 打开事件，在 `app.run()` 期间保持存活并在退出后解绑。
        let delegate = DaemonAppDelegate::new(Arc::clone(&open_notify), on_open_mishare_send);
        // SAFETY: `delegate` 实现了 `applicationShouldHandleReopen:hasVisibleWindows:` 与 `application:openURLs:`，且整个 `app.run()` 期间有效。
        unsafe {
            let _: () = msg_send![&*app, setDelegate: &*delegate];
        }

        let (on_open, on_quit) = make_tray_callbacks(&open_notify, &quit_notify);
        match AppTrayManager::init(TrayInitConfig { on_open, on_quit }) {
            Ok(tray) => {
                MAIN_TRAY.with(|slot| {
                    *slot.borrow_mut() = Some(tray);
                });
            }
            Err(err) => {
                tracing::warn!(%err, "macOS 菜单栏托盘初始化失败，后台服务继续运行");
            }
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        let rt_handle = crate::host::async_rt::shared_runtime();

        // 任务 1：处理激活/拉起 `--ui` 请求。
        let mut open_stop = stop_rx.clone();
        let open_task = rt_handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    res = open_stop.changed() => {
                        if res.is_err() || *open_stop.borrow() {
                            break;
                        }
                    }
                    _ = open_notify.notified() => {
                        supervisor.activate_or_spawn_ui();
                    }
                }
            }
        });

        // 任务 2：单源 `TrayFlashState` 驱动闪烁状态与定时步进，仅向主队列派发最终视觉态，消除双时钟竞态。
        let mut flash_stop = stop_rx.clone();
        let flash_task = rt_handle.spawn(async move {
            let mut flash = TrayFlashState::default();

            loop {
                let next_due = flash.next_change();
                tokio::select! {
                    biased;
                    res = flash_stop.changed() => {
                        if res.is_err() || *flash_stop.borrow() {
                            break;
                        }
                    }
                    _ = runtime.wait_for_tray_flash_change() => {
                        dispatch_tray_locale();
                        let requested = runtime.take_tray_flash_requested();
                        if runtime.tray_flash_enabled() {
                            if requested {
                                flash.trigger(Instant::now());
                                dispatch_tray_visual(true);
                            }
                        } else if flash.cancel() {
                            dispatch_tray_visual(false);
                        }
                    }
                    _ = async {
                        if let Some(due) = next_due {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        if let Some(due) = next_due {
                            if let Some(flash_on) = flash.tick(Instant::now().max(due)) {
                                dispatch_tray_visual(flash_on);
                            }
                        }
                    }
                }
            }
        });

        // 任务 3：监听退出信号（菜单退出 / RPC SystemShutdown / SIGINT / SIGTERM）并停止 NSApplication。
        let mut quit_stop = stop_rx;
        let quit_task = rt_handle.spawn(async move {
            let mut sigint = signal(SignalKind::interrupt()).ok();
            let mut sigterm = signal(SignalKind::terminate()).ok();

            tokio::select! {
                biased;
                res = quit_stop.changed() => {
                    if res.is_err() || *quit_stop.borrow() {
                        return;
                    }
                }
                _ = quit_notify.notified() => {}
                _ = async {
                    if let Some(sig) = sigint.as_mut() {
                        let _ = sig.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = async {
                    if let Some(sig) = sigterm.as_mut() {
                        let _ = sig.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }

            DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    stop_macos_app(mtm);
                }
            });
        });

        app.run();

        // SAFETY: 退出事件循环后立即解除 `NSApplication.delegate` 弱引用，避免悬空指针。
        unsafe {
            let _: () = msg_send![&*app, setDelegate: std::ptr::null::<AnyObject>()];
        }
        drop(delegate);

        let _ = stop_tx.send(true);
        open_task.abort();
        flash_task.abort();
        quit_task.abort();

        MAIN_TRAY.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
    }
}
