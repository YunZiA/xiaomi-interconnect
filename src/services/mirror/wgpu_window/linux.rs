//! X11 原生窗口及事件循环。

use super::super::window_ipc::MirrorInitStage;
use super::geometry::{compute_initial_window_geometry, compute_window_size_for_aspect};
use super::init_telemetry::{self, MirrorInitFailure};
use super::input::{ChromeAction, MirrorInputHandler};
use super::renderer::WgpuMirrorRenderer;
use super::session_control::{query_protocol_video_aspect, MirrorWindowBackend};
use super::{notify_mirror_window_closed_backend, LatestFrameMailbox, WgpuReadyResult};
use crate::services::mirror::protocol::command_type;
use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_LAZY};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle, XlibDisplayHandle, XlibWindowHandle};
use std::ffi::CString;
use std::ptr::NonNull;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;
use tracing::warn;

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
struct XKeyEvent {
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
    keycode: libc::c_uint,
    same_screen: libc::c_int,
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
    key: XKeyEvent,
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
type XStoreNameFn =
    unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *const libc::c_char) -> libc::c_int;
type XInternAtomFn =
    unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, libc::c_int) -> libc::c_ulong;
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
type XUngrabPointerFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
type XSendEventFn = unsafe extern "C" fn(
    *mut libc::c_void,
    libc::c_ulong,
    libc::c_int,
    libc::c_long,
    *mut XEvent,
) -> libc::c_int;
type XDestroyWindowFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
type XFlushFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
type XPendingFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
type XNextEventFn = unsafe extern "C" fn(*mut libc::c_void, *mut XEvent) -> libc::c_int;
type XLookupKeysymFn = unsafe extern "C" fn(*mut XKeyEvent, libc::c_int) -> libc::c_ulong;
type XConnectionNumberFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
type XOpenIMFn = unsafe extern "C" fn(
    *mut libc::c_void,
    *mut libc::c_void,
    *mut libc::c_char,
    *mut libc::c_char,
) -> *mut libc::c_void;
type XCloseIMFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
type XCreateICFn = unsafe extern "C" fn(*mut libc::c_void, ...) -> *mut libc::c_void;
type XDestroyICFn = unsafe extern "C" fn(*mut libc::c_void);
type XFilterEventFn = unsafe extern "C" fn(*mut XEvent, libc::c_ulong) -> libc::c_int;
type Xutf8LookupStringFn = unsafe extern "C" fn(
    *mut libc::c_void,
    *mut XKeyEvent,
    *mut libc::c_char,
    libc::c_int,
    *mut libc::c_ulong,
    *mut libc::c_int,
) -> libc::c_int;
type XSetICFocusFn = unsafe extern "C" fn(*mut libc::c_void);

struct X11InputMethod {
    im: *mut libc::c_void,
    ic: *mut libc::c_void,
    close_im: XCloseIMFn,
    destroy_ic: XDestroyICFn,
    filter_event: XFilterEventFn,
    utf8_lookup_string: Xutf8LookupStringFn,
    set_ic_focus: XSetICFocusFn,
    unset_ic_focus: XSetICFocusFn,
}

impl X11InputMethod {
    fn open(library: &Library, display: *mut libc::c_void, window: libc::c_ulong) -> Option<Self> {
        // SAFETY: 所有符号来自已加载的 Xlib，输入上下文与窗口在同一 X11 display 生命周期内。
        unsafe {
            let open_im = *library.get::<XOpenIMFn>(b"XOpenIM\0").ok()?;
            let close_im = *library.get::<XCloseIMFn>(b"XCloseIM\0").ok()?;
            let create_ic = *library.get::<XCreateICFn>(b"XCreateIC\0").ok()?;
            let destroy_ic = *library.get::<XDestroyICFn>(b"XDestroyIC\0").ok()?;
            let filter_event = *library.get::<XFilterEventFn>(b"XFilterEvent\0").ok()?;
            let utf8_lookup_string = *library
                .get::<Xutf8LookupStringFn>(b"Xutf8LookupString\0")
                .ok()?;
            let set_ic_focus = *library.get::<XSetICFocusFn>(b"XSetICFocus\0").ok()?;
            let unset_ic_focus = *library.get::<XSetICFocusFn>(b"XUnsetICFocus\0").ok()?;
            let set_locale_modifiers = library
                .get::<unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_char>(
                    b"XSetLocaleModifiers\0",
                )
                .ok();

            static LOCALE_READY: OnceLock<()> = OnceLock::new();
            LOCALE_READY.get_or_init(|| {
                libc::setlocale(libc::LC_CTYPE, b"\0".as_ptr().cast());
                if let Some(set_locale_modifiers) = set_locale_modifiers {
                    let _ = set_locale_modifiers(b"\0".as_ptr().cast());
                }
            });
            let im = open_im(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if im.is_null() {
                return None;
            }
            let style: libc::c_ulong = (1 << 3) | (1 << 10);
            let ic = create_ic(
                im,
                b"inputStyle\0".as_ptr().cast::<libc::c_char>(),
                style,
                b"clientWindow\0".as_ptr().cast::<libc::c_char>(),
                window,
                b"focusWindow\0".as_ptr().cast::<libc::c_char>(),
                window,
                std::ptr::null::<libc::c_char>(),
            );
            if ic.is_null() {
                close_im(im);
                return None;
            }
            Some(Self {
                im,
                ic,
                close_im,
                destroy_ic,
                filter_event,
                utf8_lookup_string,
                set_ic_focus,
                unset_ic_focus,
            })
        }
    }

    fn filter_event(&self, event: *mut XEvent, window: libc::c_ulong) -> bool {
        // SAFETY: `event` 指向 `XNextEvent` 提供的有效事件缓冲区。
        unsafe { (self.filter_event)(event, window) != 0 }
    }

    fn set_focus(&self) {
        // SAFETY: `ic` 在所属 X11 窗口会话关闭输入上下文前保持有效。
        unsafe { (self.set_ic_focus)(self.ic) }
    }

    fn unset_focus(&self) {
        // SAFETY: `ic` 在所属 X11 窗口会话关闭输入上下文前保持有效。
        unsafe { (self.unset_ic_focus)(self.ic) }
    }

    fn lookup(&self, event: &mut XKeyEvent) -> (libc::c_ulong, Option<String>) {
        let mut keysym = 0;
        let mut status = 0;
        let mut buffer = vec![0_i8; 128];
        // SAFETY: `event` 是有效按键事件，`buffer` 可按声明长度写入。
        let mut length = unsafe {
            (self.utf8_lookup_string)(
                self.ic,
                event,
                buffer.as_mut_ptr(),
                buffer.len() as libc::c_int,
                &mut keysym,
                &mut status,
            )
        };
        if status == -1 && length > 0 && length <= 1_048_576 {
            buffer.resize(length as usize + 1, 0);
            // SAFETY: 扩容后的缓冲区可容纳 `Xutf8LookupString` 返回的所需长度。
            length = unsafe {
                (self.utf8_lookup_string)(
                    self.ic,
                    event,
                    buffer.as_mut_ptr(),
                    buffer.len() as libc::c_int,
                    &mut keysym,
                    &mut status,
                )
            };
        }
        let text = if matches!(status, 2 | 4) && length > 0 {
            let bytes = buffer[..(length as usize).min(buffer.len())]
                .iter()
                .map(|byte| *byte as u8)
                .collect::<Vec<_>>();
            Some(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            None
        };
        (keysym, text)
    }

    fn close(&mut self) {
        if !self.ic.is_null() {
            self.unset_focus();
            // SAFETY: 输入上下文在输入法和 display 之前且仅销毁一次。
            unsafe { (self.destroy_ic)(self.ic) };
            self.ic = std::ptr::null_mut();
        }
        if !self.im.is_null() {
            // SAFETY: 输入上下文销毁后，输入法仍保持有效。
            unsafe { (self.close_im)(self.im) };
            self.im = std::ptr::null_mut();
        }
    }
}

/// 已解码的安全 X11 事件视图，隔离底层 `XEvent` 联合体字段读取。
enum DecodedX11Event {
    Expose,
    Configure {
        width: u32,
        height: u32,
    },
    KeyPress {
        keysym: libc::c_ulong,
        state: libc::c_uint,
        text: Option<String>,
    },
    ButtonPress {
        button: u32,
        x: f32,
        y: f32,
        x_root: libc::c_int,
        y_root: libc::c_int,
    },
    ButtonRelease {
        button: u32,
        x: f32,
        y: f32,
    },
    Motion {
        x: f32,
        y: f32,
    },
    Leave,
    DeleteWindow,
    Other,
}

fn text_from_keysym(keysym: libc::c_ulong) -> Option<String> {
    let scalar = if (0x20..=0xFF).contains(&keysym) {
        u32::try_from(keysym).ok()?
    } else if (keysym & 0xFF00_0000) == 0x0100_0000 {
        u32::try_from(keysym & 0x00FF_FFFF).ok()?
    } else {
        return None;
    };
    char::from_u32(scalar).map(|character| character.to_string())
}

/// X11 动态符号表与单窗口生命周期封装；释放前调用方须先释放依赖其句柄的 `WgpuMirrorRenderer`。
struct X11WindowSession {
    _lib: Library,
    dpy: *mut libc::c_void,
    win: libc::c_ulong,
    root: libc::c_ulong,
    screen: libc::c_int,
    screen_w: u32,
    screen_h: u32,
    init_w: u32,
    init_h: u32,
    x11_fd: libc::c_int,
    wm_delete: libc::c_ulong,
    net_wm_moveresize: libc::c_ulong,
    net_wm_state: libc::c_ulong,
    net_wm_state_above: libc::c_ulong,
    x_close_display: XCloseDisplayFn,
    x_iconify_window: XIconifyWindowFn,
    x_resize_window: XResizeWindowFn,
    x_ungrab_pointer: XUngrabPointerFn,
    x_send_event: XSendEventFn,
    x_destroy_window: XDestroyWindowFn,
    x_flush: XFlushFn,
    x_pending: XPendingFn,
    x_next_event: XNextEventFn,
    x_lookup_keysym: XLookupKeysymFn,
    input_method: Option<X11InputMethod>,
}

impl X11WindowSession {
    fn open(title: &str, initial_aspect: f32) -> Option<Self> {
        // SAFETY: 按已知系统库名加载 `libX11.so.6` 并通过 `Option<Fn>` 校验全部必需符号非空；
        // 所有 X11 句柄均在当前渲染线程创建并由 `X11WindowSession` 独占，失败时即刻清理。
        unsafe {
            let x11 = Library::open(Some("libX11.so.6"), RTLD_LAZY | RTLD_GLOBAL).ok()?;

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
                            return None;
                        }
                    }
                };
            }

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
            let x_create_simple_window =
                required_symbol!(XCreateSimpleWindowFn, "XCreateSimpleWindow");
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
            let x_lookup_keysym = required_symbol!(XLookupKeysymFn, "XLookupKeysym");
            let x_connection_number = x11
                .get::<Option<XConnectionNumberFn>>(b"XConnectionNumber\0")
                .ok()
                .and_then(|symbol| *symbol);

            if let Some(x_init_threads) = x_init_threads {
                x_init_threads();
            }
            let dpy = x_open_display(std::ptr::null());
            if dpy.is_null() {
                return None;
            }
            let x11_fd = x_connection_number.map_or(-1, |f| f(dpy));

            let screen = x_default_screen(dpy);
            let screen_w = x_display_width(dpy, screen).max(0) as u32;
            let screen_h = x_display_height(dpy, screen).max(0) as u32;
            let (init_w, init_h, init_x, init_y) =
                compute_initial_window_geometry(screen_w, screen_h, initial_aspect);
            let root = x_root_window(dpy, screen);
            let black = x_black_pixel(dpy, screen);

            // 事件掩码：窗口曝光、按键、指针移动、指针离开与结构变化。
            const EVENT_MASK: libc::c_long = (1 << 0)
                | (1 << 2)
                | (1 << 3)
                | (1 << 5)
                | (1 << 6)
                | (1 << 15)
                | (1 << 17)
                | (1 << 21);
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
                let w = x_create_simple_window(
                    dpy, root, init_x, init_y, init_w, init_h, 0, black, black,
                );
                if w != 0 {
                    x_select_input(dpy, w, EVENT_MASK);
                }
                w
            };
            if win == 0 {
                x_close_display(dpy);
                return None;
            }
            let input_method = X11InputMethod::open(&x11, dpy, win);
            if input_method.is_none() {
                warn!("X11 输入法上下文不可用，投屏窗口将无法接收桌面输入法组词文本");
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
            if let Ok(c_title) = CString::new(title) {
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

            Some(Self {
                _lib: x11,
                dpy,
                win,
                root,
                screen,
                screen_w,
                screen_h,
                init_w,
                init_h,
                x11_fd,
                wm_delete,
                net_wm_moveresize,
                net_wm_state,
                net_wm_state_above,
                x_close_display,
                x_iconify_window,
                x_resize_window,
                x_ungrab_pointer,
                x_send_event,
                x_destroy_window,
                x_flush,
                x_pending,
                x_next_event,
                x_lookup_keysym,
                input_method,
            })
        }
    }

    fn raw_handles(&self) -> (RawDisplayHandle, RawWindowHandle) {
        let raw_display =
            RawDisplayHandle::Xlib(XlibDisplayHandle::new(NonNull::new(self.dpy), self.screen));
        let raw_window = RawWindowHandle::Xlib(XlibWindowHandle::new(self.win));
        (raw_display, raw_window)
    }

    fn pending(&self) -> libc::c_int {
        // SAFETY: `self.dpy` 在构造期非空有效且仅在当前渲染线程访问。
        unsafe { (self.x_pending)(self.dpy) }
    }

    fn next_event(&self) -> DecodedX11Event {
        // SAFETY: `self.dpy` 有效且 `XNextEvent` 填充完整 `XEvent` 联合体，按 `ev.type_` 分支读取对应活跃成员。
        unsafe {
            let mut ev: XEvent = std::mem::zeroed();
            (self.x_next_event)(self.dpy, &mut ev);
            if self
                .input_method
                .as_ref()
                .is_some_and(|input_method| input_method.filter_event(&mut ev, self.win))
            {
                return DecodedX11Event::Other;
            }
            match ev.type_ {
                2 => {
                    let (keysym, text) = if let Some(input_method) = &self.input_method {
                        input_method.lookup(&mut ev.key)
                    } else {
                        let index = if ev.key.state & 1 != 0 { 1 } else { 0 };
                        let keysym = (self.x_lookup_keysym)(&mut ev.key, index);
                        (keysym, text_from_keysym(keysym))
                    };
                    DecodedX11Event::KeyPress {
                        keysym,
                        state: ev.key.state,
                        text,
                    }
                }
                9 => {
                    if let Some(input_method) = &self.input_method {
                        input_method.set_focus();
                    }
                    DecodedX11Event::Other
                }
                10 => {
                    if let Some(input_method) = &self.input_method {
                        input_method.unset_focus();
                    }
                    DecodedX11Event::Other
                }
                12 => DecodedX11Event::Expose,
                22 => DecodedX11Event::Configure {
                    width: ev.configure.width.max(1) as u32,
                    height: ev.configure.height.max(1) as u32,
                },
                4 => DecodedX11Event::ButtonPress {
                    button: ev.button.button,
                    x: ev.button.x as f32,
                    y: ev.button.y as f32,
                    x_root: ev.button.x_root,
                    y_root: ev.button.y_root,
                },
                5 => DecodedX11Event::ButtonRelease {
                    button: ev.button.button,
                    x: ev.button.x as f32,
                    y: ev.button.y as f32,
                },
                6 => DecodedX11Event::Motion {
                    x: ev.motion.x as f32,
                    y: ev.motion.y as f32,
                },
                8 => DecodedX11Event::Leave,
                33 if (ev.client.data_l[0] as libc::c_ulong) == self.wm_delete => {
                    DecodedX11Event::DeleteWindow
                }
                _ => DecodedX11Event::Other,
            }
        }
    }

    fn start_wm_drag(&self, x_root: libc::c_int, y_root: libc::c_int) {
        // SAFETY: `self.dpy` 与 `self.win`/`self.root` 均在当前线程有效，`move_ev` 为初始化完整的 `XClientMessageEvent`。
        unsafe {
            (self.x_ungrab_pointer)(self.dpy, 0);
            if self.net_wm_moveresize != 0 {
                let mut move_ev: XEvent = std::mem::zeroed();
                move_ev.client.type_ = 33; // ClientMessage
                move_ev.client.window = self.win;
                move_ev.client.message_type = self.net_wm_moveresize;
                move_ev.client.format = 32;
                move_ev.client.data_l[0] = x_root as libc::c_long;
                move_ev.client.data_l[1] = y_root as libc::c_long;
                move_ev.client.data_l[2] = 8; // _NET_WM_MOVERESIZE_MOVE
                move_ev.client.data_l[3] = 1; // Button1
                move_ev.client.data_l[4] = 1;
                // 发送至窗口管理器的事件掩码。
                (self.x_send_event)(self.dpy, self.root, 0, (1 << 20) | (1 << 19), &mut move_ev);
                (self.x_flush)(self.dpy);
            }
        }
    }

    fn iconify(&self) {
        // SAFETY: `self.dpy` 与 `self.win` 有效且在当前线程访问。
        unsafe {
            (self.x_iconify_window)(self.dpy, self.win, self.screen);
            (self.x_flush)(self.dpy);
        }
    }

    fn resize(&self, width: u32, height: u32) {
        // SAFETY: `self.dpy` 与 `self.win` 有效且在当前线程访问。
        unsafe {
            (self.x_resize_window)(self.dpy, self.win, width, height);
            (self.x_flush)(self.dpy);
        }
    }

    fn set_above(&self, above: bool) {
        if self.net_wm_state == 0 || self.net_wm_state_above == 0 {
            return;
        }
        // SAFETY: `self.dpy`、`self.win`、`self.root` 均有效，`state_ev` 为完整的 EWMH `ClientMessage`。
        unsafe {
            let mut state_ev: XEvent = std::mem::zeroed();
            state_ev.client.type_ = 33;
            state_ev.client.window = self.win;
            state_ev.client.message_type = self.net_wm_state;
            state_ev.client.format = 32;
            state_ev.client.data_l[0] = if above { 1 } else { 0 };
            state_ev.client.data_l[1] = self.net_wm_state_above as libc::c_long;
            state_ev.client.data_l[2] = 0;
            state_ev.client.data_l[3] = 1;
            (self.x_send_event)(self.dpy, self.root, 0, (1 << 20) | (1 << 19), &mut state_ev);
            (self.x_flush)(self.dpy);
        }
    }

    /// 使用 `poll(2)` 同时监听 X11 套接字与 `LatestFrameMailbox` 的 `eventfd`，
    /// 返回是否检测到 `wake_fd` 就绪。
    fn wait_events(&self, wake_fd: libc::c_int, timeout_ms: libc::c_int) -> bool {
        let mut pfds = [
            libc::pollfd {
                fd: self.x11_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if self.x11_fd >= 0 && wake_fd >= 0 {
            // SAFETY: `pfds` 长度 2，两个描述符在当前会话生命周期内均未关闭。
            unsafe {
                let _ = libc::poll(pfds.as_mut_ptr(), 2, timeout_ms);
            }
            (pfds[1].revents & libc::POLLIN) != 0
        } else if wake_fd >= 0 {
            // SAFETY: `&mut pfds[1]` 指向单个有效 `pollfd`。
            unsafe {
                let _ = libc::poll(&mut pfds[1], 1, timeout_ms.min(2));
            }
            (pfds[1].revents & libc::POLLIN) != 0
        } else {
            std::thread::sleep(Duration::from_millis(1));
            false
        }
    }
}

impl Drop for X11WindowSession {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            if let Some(input_method) = &mut self.input_method {
                input_method.close();
            }
            // SAFETY: 销毁独占 X11 窗口并关闭 Display 连接，随后结构体字段按声明顺序释放 `_lib`。
            unsafe {
                if self.win != 0 {
                    (self.x_destroy_window)(self.dpy, self.win);
                }
                (self.x_close_display)(self.dpy);
            }
            self.win = 0;
            self.dpy = std::ptr::null_mut();
        }
    }
}

pub(super) fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<WgpuReadyResult>,
    context: MirrorWindowBackend,
) {
    let initial_aspect = query_protocol_video_aspect(&context, &source_ip).unwrap_or(9.0 / 20.0);
    let t_win = std::time::Instant::now();
    let Some(x11_win) = X11WindowSession::open(&title, initial_aspect) else {
        let reason = "打开 X11 投屏窗口失败";
        init_telemetry::log_stage_failed(
            MirrorInitStage::NativeWindow,
            t_win.elapsed(),
            "service_unavailable",
            &reason,
        );
        let _ = ready_tx.send(Err(MirrorInitFailure::new(
            MirrorInitStage::NativeWindow,
            reason,
        )));
        return;
    };
    init_telemetry::log_stage_ok(MirrorInitStage::NativeWindow, t_win.elapsed());

    let (raw_display, raw_window) = x11_win.raw_handles();
    // SAFETY: `x11_win` 在 `renderer` 释放之后才析构，保证 X11 Display 与 Window 句柄在渲染器整个生命周期内有效。
    let mut renderer = match unsafe {
        WgpuMirrorRenderer::new(raw_display, raw_window, x11_win.init_w, x11_win.init_h)
    } {
        Ok(r) => r,
        Err(err) => {
            warn!(%err, "初始化 Linux WGPU 投屏渲染器失败");
            let _ = ready_tx.send(Err(err.into_failure("初始化 Linux WGPU 投屏渲染器失败")));
            return;
        }
    };
    renderer.source_ip = source_ip.clone();
    renderer.context = context.clone();
    renderer.video_aspect = initial_aspect;
    context.register_window_open(&source_ip, stop_flag.clone());
    let t_first = std::time::Instant::now();
    let first_outcome = renderer.render_frame();
    init_telemetry::log_first_frame(t_first.elapsed(), Some(first_outcome));
    let _ = ready_tx.send(Ok(()));

    let mut input = MirrorInputHandler::new(source_ip.clone(), context.clone());
    let mut last_seq = 0u64;
    let mut win_w = x11_win.init_w as f32;
    let mut win_h = x11_win.init_h as f32;
    let mut is_zoomed = false;
    let mut last_window_aspect = initial_aspect;

    while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
        let mut needs_redraw = false;

        while x11_win.pending() > 0 {
            match x11_win.next_event() {
                DecodedX11Event::Expose => {
                    needs_redraw = true;
                }
                DecodedX11Event::Configure { width, height } => {
                    if (width as f32 - win_w).abs() > 0.5 || (height as f32 - win_h).abs() > 0.5 {
                        win_w = width as f32;
                        win_h = height as f32;
                        // 外部圆角由 32 位 ARGB 着色器透明度渲染。
                        renderer.resize(width, height);
                        needs_redraw = true;
                    }
                }
                DecodedX11Event::ButtonPress {
                    button,
                    x,
                    y,
                    x_root,
                    y_root,
                } => {
                    let rect = renderer.compute_video_rect();
                    match button {
                        1 => match input.on_left_down(x, y, win_w, win_h, rect) {
                            ChromeAction::StartWindowDrag => {
                                x11_win.start_wm_drag(x_root, y_root);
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
                DecodedX11Event::ButtonRelease { button, x, y } => {
                    let rect = renderer.compute_video_rect();
                    if button == 1 {
                        let act = input.on_left_up(x, y, win_w, win_h, rect);
                        renderer.pressed_id = input.pressed_id;
                        match act {
                            ChromeAction::CloseWindow => {
                                alive.store(false, Ordering::Release);
                                stop_flag.store(true, Ordering::Release);
                                break;
                            }
                            ChromeAction::MinimizeWindow => {
                                x11_win.iconify();
                                needs_redraw = true;
                            }
                            ChromeAction::ToggleZoom => {
                                is_zoomed = !is_zoomed;
                                let scale = if is_zoomed { 1.15f32 } else { 1.0f32 };
                                let (nw, nh) = compute_window_size_for_aspect(
                                    x11_win.screen_w,
                                    x11_win.screen_h,
                                    renderer.video_aspect,
                                    scale,
                                );
                                x11_win.resize(nw, nh);
                                win_w = nw as f32;
                                win_h = nh as f32;
                                renderer.resize(nw, nh);
                                needs_redraw = true;
                            }
                            ChromeAction::TogglePin => {
                                renderer.is_pinned = !renderer.is_pinned;
                                x11_win.set_above(renderer.is_pinned);
                                needs_redraw = true;
                            }
                            ChromeAction::Redraw => {
                                needs_redraw = true;
                            }
                            _ => {}
                        }
                    }
                }
                DecodedX11Event::KeyPress {
                    keysym,
                    state,
                    text,
                } => {
                    let meta_info = (if state & (1 << 0) != 0 { 1 } else { 0 })
                        | (if state & (1 << 3) != 0 { 2 } else { 0 })
                        | (if state & (1 << 2) != 0 { 0x1000 } else { 0 })
                        | (if state & (1 << 6) != 0 { 0x10000 } else { 0 });
                    if let Some(code) = linux_android_keycode(keysym) {
                        input.on_android_key(code, meta_info);
                    } else if let Some(text) = text {
                        input.on_text_input(&text);
                    }
                }
                DecodedX11Event::Motion { x, y } => {
                    let rect = renderer.compute_video_rect();
                    if input.on_pointer_move(x, y, win_w, win_h, rect) {
                        renderer.hover_id = input.hover_id;
                        needs_redraw = true;
                    }
                }
                DecodedX11Event::Leave => {
                    if input.on_pointer_leave() {
                        renderer.hover_id = input.hover_id;
                        needs_redraw = true;
                    }
                }
                DecodedX11Event::DeleteWindow => {
                    alive.store(false, Ordering::Release);
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                DecodedX11Event::Other => {}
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
                if !renderer.has_video || (proto_aspect > 1.0) != (renderer.video_aspect > 1.0) {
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
                x11_win.screen_w,
                x11_win.screen_h,
                renderer.video_aspect,
                scale,
            );
            x11_win.resize(nw, nh);
            win_w = nw as f32;
            win_h = nh as f32;
            renderer.resize(nw, nh);
            needs_redraw = true;
        }
        if needs_redraw {
            renderer.render_frame();
        } else if x11_win.pending() == 0 && !mailbox.has_newer(last_seq) {
            // 使用 `poll(2)` 同时监听 X11 套接字与 `LatestFrameMailbox` 的 `eventfd`，
            // 使新视频帧或指针点击/移动可在微秒级唤醒渲染循环，消除固定 sleep 轮询延迟。
            let timeout_ms: libc::c_int = if anim_active { 4 } else { 8 };
            if x11_win.wait_events(mailbox.wake_fd(), timeout_ms) {
                mailbox.drain_wake_fd();
            }
        }
    }

    alive.store(false, Ordering::Release);
    stop_flag.store(true, Ordering::Release);
    notify_mirror_window_closed_backend(&context, &source_ip, &stop_flag);
    // 必须先释放 wgpu Surface/Renderer，再析构 `x11_win` 销毁 X11 Window 与 Display。
    drop(renderer);
    drop(x11_win);
}

fn linux_android_keycode(keysym: libc::c_ulong) -> Option<u32> {
    match keysym {
        0xFF08 => Some(67),  // 退格键
        0xFF09 => Some(61),  // Tab 键
        0xFF0D => Some(66),  // 回车键
        0xFF1B => Some(111), // Esc 键
        0xFF50 => Some(122), // 行首
        0xFF51 => Some(21),  // 左方向键
        0xFF52 => Some(19),  // 上方向键
        0xFF53 => Some(22),  // 右方向键
        0xFF54 => Some(20),  // 下方向键
        0xFF55 => Some(92),  // 向上翻页
        0xFF56 => Some(93),  // 向下翻页
        0xFF57 => Some(123), // 行尾
        0xFFFF => Some(112), // 向前删除
        _ => None,
    }
}

#[cfg(test)]
mod input_tests {
    use super::{linux_android_keycode, text_from_keysym};

    #[test]
    fn edit_keysyms_map_to_android_keycodes() {
        assert_eq!(linux_android_keycode(0xFF08), Some(67));
        assert_eq!(linux_android_keycode(0xFF0D), Some(66));
        assert_eq!(linux_android_keycode(0xFF51), Some(21));
        assert_eq!(linux_android_keycode(0xFF53), Some(22));
        assert_eq!(linux_android_keycode(0xFE20), None);
    }

    #[test]
    fn fallback_keysym_text_supports_ascii_and_unicode_plane_one() {
        assert_eq!(
            text_from_keysym(u32::from(b'a') as libc::c_ulong).as_deref(),
            Some("a")
        );
        assert_eq!(text_from_keysym(0x0101_F642).as_deref(), Some("🙂"));
        assert_eq!(text_from_keysym(0xFF08), None);
    }
}
