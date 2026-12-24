//! X11 原生窗口及事件循环。

use super::geometry::{compute_initial_window_geometry, compute_window_size_for_aspect};
use super::input::{ChromeAction, MirrorInputHandler};
use super::renderer::WgpuMirrorRenderer;
use super::session_control::{query_protocol_video_aspect, MirrorWindowBackend};
use super::{notify_mirror_window_closed_backend, LatestFrameMailbox};
use crate::services::mirror::protocol::command_type;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tracing::warn;

pub(super) fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
    context: MirrorWindowBackend,
) {
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, XlibDisplayHandle, XlibWindowHandle,
    };
    use std::ffi::CString;
    use std::ptr::NonNull;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XConfigureEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        event: libc::c_ulong,
        window: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
        width: libc::c_int,
        height: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XButtonEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        root: libc::c_ulong,
        subwindow: libc::c_ulong,
        time: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
        x_root: libc::c_int,
        y_root: libc::c_int,
        state: libc::c_uint,
        button: libc::c_uint,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XMotionEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        root: libc::c_ulong,
        subwindow: libc::c_ulong,
        time: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        message_type: libc::c_ulong,
        format: libc::c_int,
        data_l: [libc::c_long; 5],
    }

    #[repr(C)]
    union XEvent {
        type_: libc::c_int,
        configure: XConfigureEvent,
        button: XButtonEvent,
        motion: XMotionEvent,
        client: XClientMessageEvent,
        pad: [libc::c_long; 24],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XVisualInfo {
        visual: *mut libc::c_void,
        visualid: libc::c_ulong,
        screen: libc::c_int,
        depth: libc::c_int,
        class: libc::c_int,
        red_mask: libc::c_ulong,
        green_mask: libc::c_ulong,
        blue_mask: libc::c_ulong,
        colormap_size: libc::c_int,
        bits_per_rgb: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XSetWindowAttributes {
        background_pixmap: libc::c_ulong,
        background_pixel: libc::c_ulong,
        border_pixmap: libc::c_ulong,
        border_pixel: libc::c_ulong,
        bit_gravity: libc::c_int,
        win_gravity: libc::c_int,
        backing_store: libc::c_int,
        backing_planes: libc::c_ulong,
        backing_pixel: libc::c_ulong,
        save_under: libc::c_int,
        event_mask: libc::c_long,
        do_not_propagate_mask: libc::c_long,
        override_redirect: libc::c_int,
        colormap: libc::c_ulong,
        cursor: libc::c_ulong,
    }

    unsafe {
        use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_LAZY};
        let Ok(x11) = Library::open(Some("libX11.so.6"), RTLD_LAZY | RTLD_GLOBAL) else {
            let _ = ready_tx.send(false);
            return;
        };

        // 必需符号缺失时通知上层回退，不构造无效函数指针。
        macro_rules! required_symbol {
            ($ty:ty, $name:literal) => {
                match x11
                    .get::<Option<$ty>>(concat!($name, "\0").as_bytes())
                    .ok()
                    .and_then(|symbol| *symbol)
                {
                    Some(function) => function,
                    None => {
                        tracing::warn!(symbol = $name, "X11 缺少投屏窗口必需符号");
                        let _ = ready_tx.send(false);
                        return;
                    }
                }
            };
        }

        type XInitThreadsFn = unsafe extern "C" fn() -> libc::c_int;
        type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XDefaultScreenFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XDisplayWidthFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int;
        type XDisplayHeightFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int;
        type XRootWindowFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_ulong;
        type XBlackPixelFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_ulong;
        type XMatchVisualInfoFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_int,
            libc::c_int,
            libc::c_int,
            *mut XVisualInfo,
        ) -> libc::c_int;
        type XCreateColormapFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *mut libc::c_void,
            libc::c_int,
        ) -> libc::c_ulong;
        type XCreateWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            libc::c_uint,
            libc::c_uint,
            libc::c_uint,
            libc::c_int,
            libc::c_uint,
            *mut libc::c_void,
            libc::c_ulong,
            *mut XSetWindowAttributes,
        ) -> libc::c_ulong;
        type XCreateSimpleWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            libc::c_uint,
            libc::c_uint,
            libc::c_uint,
            libc::c_ulong,
            libc::c_ulong,
        ) -> libc::c_ulong;
        type XSelectInputFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, libc::c_long) -> libc::c_int;
        type XStoreNameFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *const libc::c_char,
        ) -> libc::c_int;
        type XInternAtomFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *const libc::c_char,
            libc::c_int,
        ) -> libc::c_ulong;
        type XChangePropertyFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_ulong,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            *const libc::c_uchar,
            libc::c_int,
        ) -> libc::c_int;
        type XSetWMProtocolsFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *mut libc::c_ulong,
            libc::c_int,
        ) -> libc::c_int;
        type XMapWindowFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XIconifyWindowFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, libc::c_int) -> libc::c_int;
        type XResizeWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_uint,
            libc::c_uint,
        ) -> libc::c_int;
        type XUngrabPointerFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XSendEventFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_long,
            *mut XEvent,
        ) -> libc::c_int;
        type XDestroyWindowFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XFlushFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XPendingFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XNextEventFn = unsafe extern "C" fn(*mut libc::c_void, *mut XEvent) -> libc::c_int;
        type XConnectionNumberFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        let x_match_visual_info = required_symbol!(XMatchVisualInfoFn, "XMatchVisualInfo");
        let x_create_colormap = required_symbol!(XCreateColormapFn, "XCreateColormap");
        let x_create_window = required_symbol!(XCreateWindowFn, "XCreateWindow");
        let x_init_threads = x11
            .get::<Option<XInitThreadsFn>>(b"XInitThreads\0")
            .ok()
            .and_then(|symbol| *symbol);
        let x_open_display = required_symbol!(XOpenDisplayFn, "XOpenDisplay");
        let x_close_display = required_symbol!(XCloseDisplayFn, "XCloseDisplay");
        let x_default_screen = required_symbol!(XDefaultScreenFn, "XDefaultScreen");
        let x_display_width = required_symbol!(XDisplayWidthFn, "XDisplayWidth");
        let x_display_height = required_symbol!(XDisplayHeightFn, "XDisplayHeight");
        let x_root_window = required_symbol!(XRootWindowFn, "XRootWindow");
        let x_black_pixel = required_symbol!(XBlackPixelFn, "XBlackPixel");
        let x_create_simple_window = required_symbol!(XCreateSimpleWindowFn, "XCreateSimpleWindow");
        let x_select_input = required_symbol!(XSelectInputFn, "XSelectInput");
        let x_store_name = required_symbol!(XStoreNameFn, "XStoreName");
        let x_intern_atom = required_symbol!(XInternAtomFn, "XInternAtom");
        let x_change_property = required_symbol!(XChangePropertyFn, "XChangeProperty");
        let x_set_wm_protocols = required_symbol!(XSetWMProtocolsFn, "XSetWMProtocols");
        let x_map_window = required_symbol!(XMapWindowFn, "XMapWindow");
        let x_iconify_window = required_symbol!(XIconifyWindowFn, "XIconifyWindow");
        let x_resize_window = required_symbol!(XResizeWindowFn, "XResizeWindow");
        let x_ungrab_pointer = required_symbol!(XUngrabPointerFn, "XUngrabPointer");
        let x_send_event = required_symbol!(XSendEventFn, "XSendEvent");
        let x_destroy_window = required_symbol!(XDestroyWindowFn, "XDestroyWindow");
        let x_flush = required_symbol!(XFlushFn, "XFlush");
        let x_pending = required_symbol!(XPendingFn, "XPending");
        let x_next_event = required_symbol!(XNextEventFn, "XNextEvent");
        let x_connection_number = x11
            .get::<Option<XConnectionNumberFn>>(b"XConnectionNumber\0")
            .ok()
            .and_then(|symbol| *symbol);
        if let Some(x_init_threads) = x_init_threads {
            x_init_threads();
        }
        let dpy = x_open_display(std::ptr::null());
        if dpy.is_null() {
            let _ = ready_tx.send(false);
            return;
        }
        let x11_fd = x_connection_number.map_or(-1, |f| f(dpy));

        let screen = x_default_screen(dpy);
        let screen_w = x_display_width(dpy, screen).max(0) as u32;
        let screen_h = x_display_height(dpy, screen).max(0) as u32;
        let initial_aspect = query_protocol_video_aspect(&context, &source_ip).unwrap_or(9.0 / 20.0);
        let (init_w, init_h, init_x, init_y) =
            compute_initial_window_geometry(screen_w, screen_h, initial_aspect);
        let root = x_root_window(dpy, screen);
        let black = x_black_pixel(dpy, screen);

        // 事件掩码：窗口曝光、按键、指针移动与结构变化。
        // 同时监听指针离开窗口。
        const EVENT_MASK: libc::c_long =
            (1 << 15) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 17);
        // 创建 32 位 ARGB TrueColor 窗口，让合成器混合 GPU 抗锯齿圆角。
        let mut vinfo: XVisualInfo = std::mem::zeroed();
        let win = if x_match_visual_info(dpy, screen, 32, 4, &mut vinfo) != 0
            && !vinfo.visual.is_null()
        {
            let cmap = x_create_colormap(dpy, root, vinfo.visual, 0);
            let mut swa: XSetWindowAttributes = std::mem::zeroed();
            swa.colormap = cmap;
            swa.background_pixel = 0;
            swa.border_pixel = 0;
            swa.event_mask = EVENT_MASK;
            // 窗口属性位掩码：CWBackPixel、CWBorderPixel、CWEventMask、CWColormap。
            let mask: libc::c_ulong = (1 << 1) | (1 << 3) | (1 << 11) | (1 << 13);
            x_create_window(
                dpy,
                root,
                init_x,
                init_y,
                init_w,
                init_h,
                0,
                32,
                1, // InputOutput
                vinfo.visual,
                mask,
                &mut swa,
            )
        } else {
            let w =
                x_create_simple_window(dpy, root, init_x, init_y, init_w, init_h, 0, black, black);
            if w != 0 {
                x_select_input(dpy, w, EVENT_MASK);
            }
            w
        };
        if win == 0 {
            x_close_display(dpy);
            let _ = ready_tx.send(false);
            return;
        }

        // 移除系统窗口装饰（_MOTIF_WM_HINTS：flags = 2，decorations = 0）。
        let motif_hints_atom = x_intern_atom(dpy, b"_MOTIF_WM_HINTS\0".as_ptr() as _, 0);
        if motif_hints_atom != 0 {
            let motif_hints: [libc::c_ulong; 5] = [2, 0, 0, 0, 0];
            x_change_property(
                dpy,
                win,
                motif_hints_atom,
                motif_hints_atom,
                32,
                0,
                motif_hints.as_ptr() as *const libc::c_uchar,
                5,
            );
        }
        let _ = x_select_input;
        if let Ok(c_title) = CString::new(title.as_str()) {
            x_store_name(dpy, win, c_title.as_ptr());
        }
        // 设置 EWMH UTF-8 窗口标题。
        let utf8_string = x_intern_atom(dpy, b"UTF8_STRING\0".as_ptr() as _, 0);
        let net_wm_name = x_intern_atom(dpy, b"_NET_WM_NAME\0".as_ptr() as _, 0);
        let net_wm_icon_name = x_intern_atom(dpy, b"_NET_WM_ICON_NAME\0".as_ptr() as _, 0);
        let title_bytes = title.as_bytes();
        for prop in [net_wm_name, net_wm_icon_name, 39, 37] {
            if prop != 0 {
                x_change_property(
                    dpy,
                    win,
                    prop,
                    utf8_string,
                    8,
                    0,
                    title_bytes.as_ptr(),
                    title_bytes.len() as libc::c_int,
                );
            }
        }
        let wm_class_bytes = b"xiaomi_interconnect\0Com.xiaomi.interconnect\0";
        x_change_property(
            dpy,
            win,
            67,
            31,
            8,
            0,
            wm_class_bytes.as_ptr(),
            wm_class_bytes.len() as libc::c_int,
        );

        let mut wm_delete = x_intern_atom(dpy, b"WM_DELETE_WINDOW\0".as_ptr() as _, 0);
        let net_wm_moveresize = x_intern_atom(dpy, b"_NET_WM_MOVERESIZE\0".as_ptr() as _, 0);
        let net_wm_state = x_intern_atom(dpy, b"_NET_WM_STATE\0".as_ptr() as _, 0);
        let net_wm_state_above = x_intern_atom(dpy, b"_NET_WM_STATE_ABOVE\0".as_ptr() as _, 0);

        x_set_wm_protocols(dpy, win, &mut wm_delete, 1);
        x_map_window(dpy, win);
        x_flush(dpy);

        let raw_display = RawDisplayHandle::Xlib(XlibDisplayHandle::new(NonNull::new(dpy), screen));
        let raw_window = RawWindowHandle::Xlib(XlibWindowHandle::new(win));

        let mut renderer = match WgpuMirrorRenderer::new(raw_display, raw_window, init_w, init_h) {
            Ok(r) => r,
            Err(err) => {
                warn!("Failed to initialize wgpu renderer for mirror window: {err}");
                x_destroy_window(dpy, win);
                x_close_display(dpy);
                let _ = ready_tx.send(false);
                return;
            }
        };
        renderer.source_ip = source_ip.clone();
        renderer.context = context.clone();
        renderer.video_aspect = initial_aspect;
        context.register_window_open(&source_ip, stop_flag.clone());
        let _ = ready_tx.send(true);
        renderer.render_frame();

        let mut input = MirrorInputHandler::new(source_ip.clone(), context.clone());
        let mut last_seq = 0u64;
        let mut win_w = init_w as f32;
        let mut win_h = init_h as f32;
        let mut is_zoomed = false;
        let mut last_window_aspect = initial_aspect;
        while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
            let mut needs_redraw = false;

            while x_pending(dpy) > 0 {
                let mut ev: XEvent = std::mem::zeroed();
                x_next_event(dpy, &mut ev);
                match ev.type_ {
                    12 => {
                        needs_redraw = true;
                    }
                    22 => {
                        let nw = ev.configure.width.max(1) as u32;
                        let nh = ev.configure.height.max(1) as u32;
                        if (nw as f32 - win_w).abs() > 0.5 || (nh as f32 - win_h).abs() > 0.5 {
                            win_w = nw as f32;
                            win_h = nh as f32;
                            // 外部圆角由 32 位 ARGB 着色器透明度渲染。
                            renderer.resize(nw, nh);
                            needs_redraw = true;
                        }
                    }
                    4 => {
                        let x = ev.button.x as f32;
                        let y = ev.button.y as f32;
                        let rect = renderer.compute_video_rect();
                        match ev.button.button {
                            1 => match input.on_left_down(x, y, win_w, win_h, rect) {
                                ChromeAction::StartWindowDrag => {
                                    x_ungrab_pointer(dpy, 0);
                                    if net_wm_moveresize != 0 {
                                        let mut move_ev: XEvent = std::mem::zeroed();
                                        move_ev.client.type_ = 33; // ClientMessage
                                        move_ev.client.window = win;
                                        move_ev.client.message_type = net_wm_moveresize;
                                        move_ev.client.format = 32;
                                        move_ev.client.data_l[0] = ev.button.x_root as libc::c_long;
                                        move_ev.client.data_l[1] = ev.button.y_root as libc::c_long;
                                        move_ev.client.data_l[2] = 8; // _NET_WM_MOVERESIZE_MOVE
                                        move_ev.client.data_l[3] = 1; // Button1
                                        move_ev.client.data_l[4] = 1;
                                        // 发送至窗口管理器的事件掩码。
                                        x_send_event(
                                            dpy,
                                            root,
                                            0,
                                            (1 << 20) | (1 << 19),
                                            &mut move_ev,
                                        );
                                        x_flush(dpy);
                                    }
                                }
                                ChromeAction::Redraw => {
                                    renderer.pressed_id = input.pressed_id;
                                    needs_redraw = true;
                                }
                                _ => {}
                            },
                            2 => input.control.send_android_command(command_type::HOME),
                            3 => input.control.send_android_command(command_type::BACK),
                            4 => input.control.send_scroll_swipe(x, y, true, rect),
                            5 => input.control.send_scroll_swipe(x, y, false, rect),
                            _ => {}
                        }
                    }
                    5 => {
                        let x = ev.button.x as f32;
                        let y = ev.button.y as f32;
                        let rect = renderer.compute_video_rect();
                        if ev.button.button == 1 {
                            let act = input.on_left_up(x, y, win_w, win_h, rect);
                            renderer.pressed_id = input.pressed_id;
                            match act {
                                ChromeAction::CloseWindow => {
                                    alive.store(false, Ordering::Release);
                                    stop_flag.store(true, Ordering::Release);
                                    break;
                                }
                                ChromeAction::MinimizeWindow => {
                                    x_iconify_window(dpy, win, screen);
                                    x_flush(dpy);
                                    needs_redraw = true;
                                }
                                ChromeAction::ToggleZoom => {
                                    is_zoomed = !is_zoomed;
                                    let scale = if is_zoomed { 1.15f32 } else { 1.0f32 };
                                    let (nw, nh) = compute_window_size_for_aspect(
                                        screen_w,
                                        screen_h,
                                        renderer.video_aspect,
                                        scale,
                                    );
                                    x_resize_window(dpy, win, nw, nh);
                                    x_flush(dpy);
                                    win_w = nw as f32;
                                    win_h = nh as f32;
                                    renderer.resize(nw, nh);
                                    needs_redraw = true;
                                }
                                ChromeAction::TogglePin => {
                                    renderer.is_pinned = !renderer.is_pinned;
                                    if net_wm_state != 0 && net_wm_state_above != 0 {
                                        let mut state_ev: XEvent = std::mem::zeroed();
                                        state_ev.client.type_ = 33;
                                        state_ev.client.window = win;
                                        state_ev.client.message_type = net_wm_state;
                                        state_ev.client.format = 32;
                                        state_ev.client.data_l[0] =
                                            if renderer.is_pinned { 1 } else { 0 };
                                        state_ev.client.data_l[1] =
                                            net_wm_state_above as libc::c_long;
                                        state_ev.client.data_l[2] = 0;
                                        state_ev.client.data_l[3] = 1;
                                        x_send_event(
                                            dpy,
                                            root,
                                            0,
                                            (1 << 20) | (1 << 19),
                                            &mut state_ev,
                                        );
                                        x_flush(dpy);
                                    }
                                    needs_redraw = true;
                                }
                                ChromeAction::Redraw => {
                                    needs_redraw = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    6 => {
                        let x = ev.motion.x as f32;
                        let y = ev.motion.y as f32;
                        let rect = renderer.compute_video_rect();
                        if input.on_pointer_move(x, y, win_w, win_h, rect) {
                            renderer.hover_id = input.hover_id;
                            needs_redraw = true;
                        }
                    }
                    8 => {
                        if input.on_pointer_leave() {
                            renderer.hover_id = input.hover_id;
                            needs_redraw = true;
                        }
                    }
                    33 => {
                        if (ev.client.data_l[0] as libc::c_ulong) == wm_delete {
                            alive.store(false, Ordering::Release);
                            stop_flag.store(true, Ordering::Release);
                            break;
                        }
                    }
                    _ => {}
                }
            }

            let anim_active = input.tick_animation();
            if anim_active {
                renderer.chrome_anim = input.chrome_anim;
                needs_redraw = true;
            }

            let _got_video_frame = if let Some(frame) = mailbox.take_if_newer(&mut last_seq) {
                renderer.stage_frame(frame);
                needs_redraw = true;
                true
            } else {
                if let Some(proto_aspect) = query_protocol_video_aspect(&context, &source_ip) {
                    if !renderer.has_video || (proto_aspect > 1.0) != (renderer.video_aspect > 1.0)
                    {
                        renderer.video_aspect = proto_aspect;
                    }
                }
                if renderer.poll_corner_radii_changed() {
                    needs_redraw = true;
                }
                false
            };

            if (renderer.video_aspect - last_window_aspect).abs() > 0.06 {
                last_window_aspect = renderer.video_aspect;
                let scale = if is_zoomed { 1.15f32 } else { 1.0f32 };
                let (nw, nh) = compute_window_size_for_aspect(
                    screen_w,
                    screen_h,
                    renderer.video_aspect,
                    scale,
                );
                x_resize_window(dpy, win, nw, nh);
                x_flush(dpy);
                win_w = nw as f32;
                win_h = nh as f32;
                renderer.resize(nw, nh);
                needs_redraw = true;
            }
            if needs_redraw {
                renderer.render_frame();
            } else if x_pending(dpy) == 0 && !mailbox.has_newer(last_seq) {
                // 使用 `poll(2)` 同时监听 X11 套接字与 `LatestFrameMailbox` 的 `eventfd`，
                // 使新视频帧或指针点击/移动可在微秒级唤醒渲染循环，消除固定 sleep 轮询延迟。
                let timeout_ms: libc::c_int = if anim_active { 4 } else { 8 };
                let wake_fd = mailbox.wake_fd();
                let mut pfds = [
                    libc::pollfd {
                        fd: x11_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                if x11_fd >= 0 && wake_fd >= 0 {
                    let _ = libc::poll(pfds.as_mut_ptr(), 2, timeout_ms);
                    if (pfds[1].revents & libc::POLLIN) != 0 {
                        mailbox.drain_wake_fd();
                    }
                } else if wake_fd >= 0 {
                    let _ = libc::poll(&mut pfds[1], 1, timeout_ms.min(2));
                    if (pfds[1].revents & libc::POLLIN) != 0 {
                        mailbox.drain_wake_fd();
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        alive.store(false, Ordering::Release);
        stop_flag.store(true, Ordering::Release);
        notify_mirror_window_closed_backend(&context, &source_ip, &stop_flag);
        drop(renderer);
        x_destroy_window(dpy, win);
        x_close_display(dpy);
    }
}
