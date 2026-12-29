//! Win32 原生窗口及消息循环。

mod frame;

use super::input::{ChromeAction, MirrorInputHandler};
use super::renderer::WgpuMirrorRenderer;
use super::session_control::{query_protocol_video_aspect, MirrorWindowBackend};
use super::windows_scroll::WheelScroll;
use super::{notify_mirror_window_closed_backend, LatestFrameMailbox, WgpuReadyResult};
use crate::services::mirror::protocol::command_type;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tracing::warn;

#[cfg(target_os = "windows")]
struct Win32WindowState {
    renderer: WgpuMirrorRenderer,
    input: MirrorInputHandler,
    wheel: WheelScroll,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn mirror_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{LRESULT, POINT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetWindowLongPtrW, IsZoomed, SetWindowPos, ShowWindow, GWLP_USERDATA,
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        WM_CAPTURECHANGED, WM_CLOSE, WM_DESTROY, WM_ENTERSIZEMOVE, WM_KILLFOCUS, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SIZE,
    };

    // SAFETY: `hwnd` 由 Win32 窗口过程在创建线程同步传入，查询关联的 `Win32WindowState` 指针。
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32WindowState };
    if state_ptr.is_null() {
        // SAFETY: 尚未绑定状态时按 Win32 契约转发给默认窗口过程 `DefWindowProcW`。
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `state_ptr` 指向 `run_platform_wgpu_window` 栈上 `Box<Win32WindowState>`，
    // 窗口过程与消息循环在同一线程串行运行，且释放 `state` 前已清零 `GWLP_USERDATA`。
    let state = unsafe { &mut *state_ptr };

    let mut point = POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    };
    // Microsoft Learn 的 WM_MOUSEWHEEL 契约使用屏幕坐标，其余客户区鼠标消息已是本地坐标。
    if msg == WM_MOUSEWHEEL {
        // SAFETY: `hwnd` 为当前有效窗口句柄，`&mut point` 为栈上坐标结构。
        let converted = unsafe { ScreenToClient(hwnd, &mut point) }.as_bool();
        if !converted {
            return LRESULT(0);
        }
    }
    let (x, y) = (point.x as f32, point.y as f32);
    let win_w = state.renderer.surface_config.width as f32;
    let win_h = state.renderer.surface_config.height as f32;

    match msg {
        WM_SIZE => {
            state.wheel.finish(&state.input.control);
            let nw = (lparam.0 & 0xFFFF) as u32;
            let nh = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if nw > 0 && nh > 0 {
                state.renderer.resize(nw, nh);
                state.renderer.render_frame();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let rect = state.renderer.compute_video_rect();
            if state.input.on_pointer_move(x, y, win_w, win_h, rect) {
                state.renderer.hover_id = state.input.hover_id;
                state.renderer.render_frame();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL => {
            let rect = state.renderer.compute_video_rect();
            let hit = state.input.windows_target(
                x,
                y,
                [win_w, win_h],
                rect,
                state.renderer.last_corner_radii,
            );
            if msg == WM_MOUSEWHEEL {
                // SAFETY: `GetCapture` 为无前提条件的当前线程鼠标捕获窗口查询。
                let captured = unsafe { GetCapture() };
                if hit == -1 && captured != hwnd {
                    state.wheel.push(
                        (wparam.0 >> 16) as i16,
                        [x, y],
                        rect,
                        Instant::now(),
                        &state.input.control,
                    );
                }
                return LRESULT(0);
            }
            state.wheel.finish(&state.input.control);
            if msg != WM_LBUTTONDOWN {
                if hit == -1 {
                    let command = if msg == WM_RBUTTONDOWN {
                        command_type::BACK
                    } else {
                        command_type::HOME
                    };
                    state.input.control.send_android_command(command);
                }
                return LRESULT(0);
            }
            let action = state.input.on_target_down(hit, x, y, rect);
            if action == ChromeAction::StartWindowDrag {
                frame::start_drag(hwnd, point);
                return LRESULT(0);
            }
            if action == ChromeAction::Redraw {
                state.renderer.pressed_id = state.input.pressed_id;
                state.renderer.render_frame();
            }
            // SAFETY: `hwnd` 为当前线程有效窗口句柄，按下左键后捕获鼠标以接收窗口外抬起事件。
            let _ = unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let rect = state.renderer.compute_video_rect();
            let act = state.input.on_left_up(x, y, win_w, win_h, rect);
            state.renderer.pressed_id = state.input.pressed_id;
            match act {
                ChromeAction::CloseWindow => {
                    state.alive.store(false, Ordering::Release);
                    state.stop_flag.store(true, Ordering::Release);
                }
                ChromeAction::MinimizeWindow => {
                    // SAFETY: `hwnd` 为当前线程有效窗口句柄，请求最小化。
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    }
                }
                ChromeAction::ToggleZoom => {
                    // SAFETY: `hwnd` 为当前线程有效窗口句柄，查询最大化状态并切换恢复/最大化。
                    unsafe {
                        let cmd = if IsZoomed(hwnd).as_bool() {
                            SW_RESTORE
                        } else {
                            SW_MAXIMIZE
                        };
                        let _ = ShowWindow(hwnd, cmd);
                    }
                }
                ChromeAction::TogglePin => {
                    state.renderer.is_pinned = !state.renderer.is_pinned;
                    let z_order = if state.renderer.is_pinned {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    };
                    state.renderer.render_frame();
                    // SAFETY: `hwnd` 为当前线程有效窗口句柄，切换置顶 Z 序。
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(z_order),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE,
                        );
                    }
                }
                ChromeAction::Redraw => {
                    state.renderer.render_frame();
                }
                _ => {}
            }
            // ReleaseCapture 会同步重入 WM_CAPTURECHANGED，先完成本次状态更新。
            // SAFETY: `GetCapture` 与 `ReleaseCapture` 均操作当前线程的鼠标捕获状态。
            let captured = unsafe { GetCapture() };
            if captured == hwnd {
                // SAFETY: 当前窗口正持有鼠标捕获，释放捕获。
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_KILLFOCUS | WM_ENTERSIZEMOVE => {
            state.wheel.finish(&state.input.control);
            if msg == WM_CAPTURECHANGED {
                state
                    .input
                    .cancel_press(state.renderer.compute_video_rect());
                state.renderer.pressed_id = state.input.pressed_id;
            }
            // SAFETY: 按 Win32 消息契约将系统状态通知转发给 `DefWindowProcW`。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE | WM_DESTROY => {
            state.wheel.finish(&state.input.control);
            state.alive.store(false, Ordering::Release);
            state.stop_flag.store(true, Ordering::Release);
            LRESULT(0)
        }
        _ => {
            // SAFETY: 未处理的 Win32 消息按契约交由 `DefWindowProcW` 默认处理。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

#[cfg(target_os = "windows")]
pub(super) fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<WgpuReadyResult>,
    context: MirrorWindowBackend,
) {
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
    };
    use std::num::NonZeroIsize;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetClientRect, LoadCursorW, LoadImageW,
        PeekMessageW, RegisterClassW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
        GWLP_USERDATA, HICON, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MSG, PM_REMOVE,
        SW_SHOW, WINDOW_EX_STYLE, WNDCLASSW,
    };

    // SAFETY: 本线程独占创建并驱动 Win32 投屏窗口：`class_name`/`title_wide` 均为 NUL 结尾 UTF-16，
    // `WgpuMirrorRenderer` 持有有效 `hwnd` 且在退出时严格按 `清零 GWLP_USERDATA -> drop(state) -> DestroyWindow(hwnd)` 顺序销毁。
    unsafe {
        let hinstance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("获取 Win32 模块句柄失败: {err}")));
                return;
            }
        };

        // 从当前可执行文件内嵌资源序号 1 加载应用图标；携带 LR_SHARED 以便 Win32 自动派生小图标。
        let app_icon = LoadImageW(
            Some(hinstance.into()),
            PCWSTR(1 as *const u16),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        )
        .map(|handle| HICON(handle.0))
        .unwrap_or_default();

        let class_name: Vec<u16> = "XiaomiMirrorWgpuWindow\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mirror_wnd_proc),
            hIcon: app_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let initial_aspect =
            query_protocol_video_aspect(&context, &source_ip).unwrap_or(9.0 / 20.0);
        let (left, top, width, height) = frame::initial_bounds(initial_aspect);
        let title_wide: Vec<u16> = format!("{title}\0").encode_utf16().collect();
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            frame::style(),
            left,
            top,
            width,
            height,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("创建 Win32 投屏窗口失败: {err}")));
                return;
            }
        };

        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err() || client.right <= 0 || client.bottom <= 0 {
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(Err("获取 Win32 投屏窗口客户区失败".into()));
            return;
        }
        let (init_w, init_h) = (client.right as u32, client.bottom as u32);
        let Some(hwnd_nz) = NonZeroIsize::new(hwnd.0 as isize) else {
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(Err("Win32 投屏窗口句柄无效".into()));
            return;
        };
        let mut win_handle = Win32WindowHandle::new(hwnd_nz);
        win_handle.hinstance = NonZeroIsize::new(hinstance.0 as isize);

        let raw_display = RawDisplayHandle::Windows(WindowsDisplayHandle::new());
        let raw_window = RawWindowHandle::Win32(win_handle);

        let mut renderer = match WgpuMirrorRenderer::new(raw_display, raw_window, init_w, init_h) {
            Ok(r) => r,
            Err(err) => {
                warn!(%err, "初始化 Windows WGPU 投屏渲染器失败");
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(Err(format!("初始化 Windows WGPU 投屏渲染器失败: {err}")));
                return;
            }
        };

        renderer.source_ip = source_ip.clone();
        renderer.context = context.clone();
        renderer.video_aspect = initial_aspect;
        context.register_window_open(&source_ip, stop_flag.clone());
        let mut state = Box::new(Win32WindowState {
            renderer,
            input: MirrorInputHandler::new(source_ip.clone(), context.clone()),
            wheel: WheelScroll::default(),
            alive: alive.clone(),
            stop_flag: stop_flag.clone(),
        });
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&mut *state as *mut Win32WindowState) as isize,
        );

        let _ = ready_tx.send(Ok(()));
        state.renderer.render_frame();

        let mut last_seq = 0u64;
        let mut last_window_aspect = initial_aspect;
        let mut msg = MSG::default();
        while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            state.wheel.tick(Instant::now(), &state.input.control);
            let mut needs_redraw = false;
            if state.input.tick_animation() {
                state.renderer.chrome_anim = state.input.chrome_anim;
                needs_redraw = true;
            }
            if let Some(frame) = mailbox.take_if_newer(&mut last_seq) {
                state.renderer.stage_frame(frame);
                needs_redraw = true;
            } else {
                if let Some(proto_aspect) = query_protocol_video_aspect(&context, &source_ip) {
                    if !state.renderer.has_video
                        || (proto_aspect > 1.0) != (state.renderer.video_aspect > 1.0)
                    {
                        state.renderer.video_aspect = proto_aspect;
                    }
                }
                if state.renderer.poll_corner_radii_changed() {
                    needs_redraw = true;
                }
            }
            if (state.renderer.video_aspect - last_window_aspect).abs() > 0.06 {
                last_window_aspect = state.renderer.video_aspect;
                state.wheel.finish(&state.input.control);
                frame::resize_for_aspect(hwnd, last_window_aspect);
                needs_redraw = true;
            }
            if needs_redraw {
                state.renderer.render_frame();
            } else {
                mailbox.wait_for_newer(last_seq, Duration::from_millis(1));
            }
        }

        state.wheel.finish(&state.input.control);
        alive.store(false, Ordering::Release);
        stop_flag.store(true, Ordering::Release);
        notify_mirror_window_closed_backend(&context, &source_ip, &stop_flag);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(state);
        let _ = DestroyWindow(hwnd);
    }
}
