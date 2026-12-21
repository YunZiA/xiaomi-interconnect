use std::env;
use std::ffi::{CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::path::PathBuf;
use std::ptr;
use std::sync::Mutex;

use serde_json::json;

use super::backend::DaemonClient;

type GPointer = *mut c_void;
type GBoolean = c_int;

const G_FALSE: GBoolean = 0;
const G_TRUE: GBoolean = 1;

#[repr(C)]
struct GtkTargetEntry {
    target: *const c_char,
    flags: c_uint,
    info: c_uint,
}

type GtkInitCheckFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> GBoolean;
type GtkMainFn = unsafe extern "C" fn();
type GtkMainQuitFn = unsafe extern "C" fn();
type GtkMenuNewFn = unsafe extern "C" fn() -> GPointer;
type GtkMenuItemNewWithLabelFn = unsafe extern "C" fn(*const c_char) -> GPointer;
type GtkMenuShellAppendFn = unsafe extern "C" fn(GPointer, GPointer);
type GtkWidgetShowAllFn = unsafe extern "C" fn(GPointer);
type GtkClipboardGetFn = unsafe extern "C" fn(GPointer) -> GPointer;
type GtkClipboardSetTextFn = unsafe extern "C" fn(GPointer, *const c_char, c_int);
type GtkClipboardSetWithDataFn = unsafe extern "C" fn(
    GPointer,
    *const GtkTargetEntry,
    c_uint,
    unsafe extern "C" fn(GPointer, GPointer, c_uint, GPointer),
    unsafe extern "C" fn(GPointer, GPointer),
    GPointer,
) -> GBoolean;
type GtkSelectionDataSetFn =
    unsafe extern "C" fn(GPointer, GPointer, c_int, *const u8, c_int);
type GtkSelectionDataGetDataFn = unsafe extern "C" fn(GPointer) -> *const u8;
type GtkSelectionDataGetLengthFn = unsafe extern "C" fn(GPointer) -> c_int;
type GtkClipboardRequestContentsFn = unsafe extern "C" fn(
    GPointer,
    GPointer,
    unsafe extern "C" fn(GPointer, GPointer, GPointer),
    GPointer,
);
type GdkAtomInternStaticStringFn = unsafe extern "C" fn(*const c_char) -> GPointer;
type GTimeoutAddFn =
    unsafe extern "C" fn(c_uint, unsafe extern "C" fn(GPointer) -> GBoolean, GPointer) -> c_uint;
type GSourceRemoveFn = unsafe extern "C" fn(c_uint) -> GBoolean;
type GSignalConnectDataFn = unsafe extern "C" fn(
    GPointer,
    *const c_char,
    *const c_void,
    GPointer,
    GPointer,
    c_int,
) -> c_ulong;

type AppIndicatorNewWithPathFn =
    unsafe extern "C" fn(*const c_char, *const c_char, c_int, *const c_char) -> GPointer;
type AppIndicatorSetStatusFn = unsafe extern "C" fn(GPointer, c_int);
type AppIndicatorSetMenuFn = unsafe extern "C" fn(GPointer, GPointer);
type AppIndicatorSetTitleFn = unsafe extern "C" fn(GPointer, *const c_char);
type AppIndicatorSetIconFullFn = unsafe extern "C" fn(GPointer, *const c_char, *const c_char);

struct TrayApis {
    gtk_main_quit: GtkMainQuitFn,
    gtk_clipboard_set_text: GtkClipboardSetTextFn,
    gtk_clipboard_set_with_data: GtkClipboardSetWithDataFn,
    gtk_selection_data_set: GtkSelectionDataSetFn,
    gtk_selection_data_get_data: GtkSelectionDataGetDataFn,
    gtk_selection_data_get_length: GtkSelectionDataGetLengthFn,
    gtk_clipboard_request_contents: GtkClipboardRequestContentsFn,
    gdk_atom_intern: GdkAtomInternStaticStringFn,
    g_timeout_add: GTimeoutAddFn,
    g_source_remove: GSourceRemoveFn,
    indicator_set_status: Option<AppIndicatorSetStatusFn>,
    indicator_set_icon_full: Option<AppIndicatorSetIconFullFn>,
}

unsafe impl Send for TrayApis {}
unsafe impl Sync for TrayApis {}

struct TrayState {
    client: DaemonClient,
    clipboard: GPointer,
    indicator: GPointer,
    flash_timer: c_uint,
    flash_count: u32,
    owns_clipboard: bool,
    gnome_files_payload: CString,
    uri_list_payload: CString,
}

unsafe impl Send for TrayState {}
unsafe impl Sync for TrayState {}

static TRAY_APIS: Mutex<Option<TrayApis>> = Mutex::new(None);
static TRAY_STATE: Mutex<Option<TrayState>> = Mutex::new(None);

unsafe fn load_sym<T: Copy>(lib: *mut c_void, name: &[u8]) -> Option<T> {
    let sym = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
    if sym.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&sym) })
    }
}

fn bundled_icon_dir() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            for rel in [
                "data/assets/images",
                "assets/images",
                "data/images",
                "data/flutter_assets/assets/images",
            ] {
                let p = parent.join(rel);
                if p.join("app_icon.png").is_file() {
                    return Some(p);
                }
            }
            if let Some(grand) = parent.parent() {
                for rel in [
                    "data/assets/images",
                    "assets/images",
                    "data/images",
                    "data/flutter_assets/assets/images",
                ] {
                    let p = grand.join(rel);
                    if p.join("app_icon.png").is_file() {
                        return Some(p);
                    }
                }
                if let Some(great) = grand.parent() {
                    let p = great.join("assets/images");
                    if p.join("app_icon.png").is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        for rel in [
            ".local/opt/xiaomi-interconnect/data/assets/images",
            ".local/opt/xiaomi-interconnect/assets/images",
            ".local/opt/xiaomi-interconnect/data/flutter_assets/assets/images",
        ] {
            let p = home.join(rel);
            if p.join("app_icon.png").is_file() {
                return Some(p);
            }
        }
    }
    None
}

unsafe extern "C" fn on_menu_open(_item: GPointer, _user_data: GPointer) {
    stop_flashing();
    if let Ok(guard) = TRAY_STATE.lock() {
        if let Some(ref state) = *guard {
            let _ = state.client.call("daemon.open_ui", json!({}));
        }
    }
}

unsafe extern "C" fn on_menu_quit(_item: GPointer, _user_data: GPointer) {
    if let Ok(guard) = TRAY_STATE.lock() {
        if let Some(ref state) = *guard {
            let _ = state.client.call("daemon.shutdown", json!({}));
        }
    }
    if let Ok(guard) = TRAY_APIS.lock() {
        if let Some(ref apis) = *guard {
            unsafe { (apis.gtk_main_quit)() };
        }
    }
}

unsafe extern "C" fn clipboard_get_file_cb(
    _clipboard: GPointer,
    selection_data: GPointer,
    info: c_uint,
    _user_data: GPointer,
) {
    let (Some(apis), Some((gnome_bytes, uri_bytes))) = (
        TRAY_APIS.lock().ok().and_then(|g| {
            g.as_ref().map(|a| {
                (
                    a.gtk_selection_data_set,
                    a.gdk_atom_intern,
                )
            })
        }),
        TRAY_STATE.lock().ok().and_then(|g| {
            g.as_ref().map(|s| {
                (
                    s.gnome_files_payload.as_bytes().to_vec(),
                    s.uri_list_payload.as_bytes().to_vec(),
                )
            })
        }),
    ) else {
        return;
    };

    let (set_fn, intern_fn) = apis;
    unsafe {
        if info == 1 {
            let atom = intern_fn(b"x-special/gnome-copied-files\0".as_ptr().cast());
            set_fn(
                selection_data,
                atom,
                8,
                gnome_bytes.as_ptr(),
                gnome_bytes.len() as c_int,
            );
        } else {
            let atom = intern_fn(b"text/uri-list\0".as_ptr().cast());
            set_fn(
                selection_data,
                atom,
                8,
                uri_bytes.as_ptr(),
                uri_bytes.len() as c_int,
            );
        }
    }
}

unsafe extern "C" fn clipboard_clear_file_cb(_clipboard: GPointer, _user_data: GPointer) {
    if let Ok(mut guard) = TRAY_STATE.lock() {
        if let Some(ref mut state) = *guard {
            state.owns_clipboard = false;
            let _ = state
                .client
                .call("clipboard.set_polling_suspended", json!({"suspended": false}));
        }
    }
}

unsafe extern "C" fn clipboard_read_uris_cb(
    _clipboard: GPointer,
    selection_data: GPointer,
    _user_data: GPointer,
) {
    let Some((get_data, get_len)) = TRAY_APIS.lock().ok().and_then(|g| {
        g.as_ref()
            .map(|a| (a.gtk_selection_data_get_data, a.gtk_selection_data_get_length))
    }) else {
        return;
    };

    let mut paths = Vec::new();
    if !selection_data.is_null() {
        let len = unsafe { get_len(selection_data) };
        let ptr = unsafe { get_data(selection_data) };
        if !ptr.is_null() && len > 0 && len <= 256 * 1024 {
            let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            let text = String::from_utf8_lossy(slice);
            for line in text.lines() {
                if let Some(resolved) =
                    crate::runtime::clipboard::resolve_local_clipboard_uri(line)
                {
                    paths.push(resolved.to_string_lossy().into_owned());
                }
            }
        }
    }

    if let Ok(guard) = TRAY_STATE.lock() {
        if let Some(ref state) = *guard {
            if paths.is_empty() {
                let _ = state
                    .client
                    .call("clipboard.set_polling_suspended", json!({"suspended": false}));
                let _ = state.client.call("clipboard.sample", json!({}));
            } else if paths.len() == 1 {
                let _ = state
                    .client
                    .call("clipboard.record_file", json!({"path": paths[0]}));
            } else {
                let _ = state
                    .client
                    .call("clipboard.record_files", json!({"paths": paths}));
            }
        }
    }
}

unsafe extern "C" fn on_clipboard_owner_change(
    clipboard: GPointer,
    _event: GPointer,
    _user_data: GPointer,
) {
    stop_flashing();
    let owns = TRAY_STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.owns_clipboard))
        .unwrap_or(false);
    if owns {
        return;
    }

    let Some((req_contents, intern_fn)) = TRAY_APIS.lock().ok().and_then(|g| {
        g.as_ref()
            .map(|a| (a.gtk_clipboard_request_contents, a.gdk_atom_intern))
    }) else {
        return;
    };

    unsafe {
        let atom = intern_fn(b"text/uri-list\0".as_ptr().cast());
        req_contents(clipboard, atom, clipboard_read_uris_cb, ptr::null_mut());
    }
}

fn stop_flashing() {
    let mut timer_to_remove = 0;
    let mut indicator = ptr::null_mut();
    if let Ok(mut guard) = TRAY_STATE.lock() {
        if let Some(ref mut state) = *guard {
            timer_to_remove = state.flash_timer;
            state.flash_timer = 0;
            state.flash_count = 0;
            indicator = state.indicator;
        }
    }
    if let Ok(guard) = TRAY_APIS.lock() {
        if let Some(ref apis) = *guard {
            if timer_to_remove != 0 {
                unsafe { (apis.g_source_remove)(timer_to_remove) };
            }
            if !indicator.is_null() {
                if let Some(set_icon) = apis.indicator_set_icon_full {
                    unsafe {
                        set_icon(
                            indicator,
                            b"tray_icon\0".as_ptr().cast(),
                            b"\xE5\xB0\x8F\xE7\xB1\xB3\xE4\xBA\x92\xE8\x81\x94\0"
                                .as_ptr()
                                .cast(),
                        );
                    }
                }
                if let Some(set_status) = apis.indicator_set_status {
                    unsafe { set_status(indicator, 1) };
                }
            }
        }
    }
}

unsafe extern "C" fn flash_timer_cb(_user_data: GPointer) -> GBoolean {
    let mut should_stop = false;
    let mut is_blank = false;
    let mut indicator = ptr::null_mut();

    if let Ok(mut guard) = TRAY_STATE.lock() {
        if let Some(ref mut state) = *guard {
            if state.flash_count >= 60 {
                should_stop = true;
            } else {
                is_blank = (state.flash_count % 2) != 0;
                state.flash_count += 1;
                indicator = state.indicator;
            }
        }
    }

    if should_stop {
        stop_flashing();
        return G_FALSE;
    }

    if !indicator.is_null() {
        if let Ok(guard) = TRAY_APIS.lock() {
            if let Some(ref apis) = *guard {
                if let Some(set_icon) = apis.indicator_set_icon_full {
                    let icon_name = if is_blank {
                        b"app_icon_blank\0".as_ptr()
                    } else {
                        b"tray_icon\0".as_ptr()
                    };
                    unsafe {
                        set_icon(
                            indicator,
                            icon_name.cast(),
                            b"\xE5\xB0\x8F\xE7\xB1\xB3\xE4\xBA\x92\xE8\x81\x94\0"
                                .as_ptr()
                                .cast(),
                        );
                    }
                }
            }
        }
    }
    G_TRUE
}

fn start_flashing() {
    stop_flashing();
    let Some(timeout_add) = TRAY_APIS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|a| a.g_timeout_add))
    else {
        return;
    };
    unsafe {
        let _ = flash_timer_cb(ptr::null_mut());
        let id = timeout_add(350, flash_timer_cb, ptr::null_mut());
        if let Ok(mut guard) = TRAY_STATE.lock() {
            if let Some(ref mut state) = *guard {
                state.flash_timer = id;
            }
        }
    }
}

unsafe extern "C" fn poll_daemon_tray_cb(_user_data: GPointer) -> GBoolean {
    let poll_res = TRAY_STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|s| s.client.call("tray.poll_file", json!({})).ok()));

    let Some(res) = poll_res else {
        return G_TRUE;
    };

    let uri = res
        .get("uri")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let text = res
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let flash = res.get("flash").and_then(|v| v.as_bool()).unwrap_or(false);

    if let Some(uri_str) = uri {
        let gnome_payload = CString::new(format!("copy\n{uri_str}")).unwrap_or_default();
        let uri_payload = CString::new(format!("{uri_str}\r\n")).unwrap_or_default();
        let mut clipboard_ptr = ptr::null_mut();
        if let Ok(mut guard) = TRAY_STATE.lock() {
            if let Some(ref mut state) = *guard {
                let _ = state
                    .client
                    .call("clipboard.set_polling_suspended", json!({"suspended": true}));
                state.gnome_files_payload = gnome_payload;
                state.uri_list_payload = uri_payload;
                state.owns_clipboard = true;
                clipboard_ptr = state.clipboard;
            }
        }
        if !clipboard_ptr.is_null() {
            if let Ok(guard) = TRAY_APIS.lock() {
                if let Some(ref apis) = *guard {
                    let targets = [
                        GtkTargetEntry {
                            target: b"x-special/gnome-copied-files\0".as_ptr().cast(),
                            flags: 0,
                            info: 1,
                        },
                        GtkTargetEntry {
                            target: b"text/uri-list\0".as_ptr().cast(),
                            flags: 0,
                            info: 2,
                        },
                    ];
                    unsafe {
                        (apis.gtk_clipboard_set_with_data)(
                            clipboard_ptr,
                            targets.as_ptr(),
                            targets.len() as c_uint,
                            clipboard_get_file_cb,
                            clipboard_clear_file_cb,
                            ptr::null_mut(),
                        );
                    }
                }
            }
        }
    }

    if let Some(text_str) = text {
        if let Ok(c_text) = CString::new(text_str.as_bytes()) {
            let clipboard_ptr = TRAY_STATE
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.clipboard))
                .unwrap_or(ptr::null_mut());
            if !clipboard_ptr.is_null() {
                if let Ok(guard) = TRAY_APIS.lock() {
                    if let Some(ref apis) = *guard {
                        unsafe {
                            (apis.gtk_clipboard_set_text)(
                                clipboard_ptr,
                                c_text.as_ptr(),
                                text_str.len() as c_int,
                            );
                        }
                    }
                }
            }
        }
    }

    if flash {
        start_flashing();
    }

    G_TRUE
}

pub fn run_daemon_tray() {
    // Use X11 backend for the tray-only process so GtkClipboard can claim
    // ownership without a focused Wayland window surface.
    if env::var_os("GDK_BACKEND").is_none()
        && env::var_os("WAYLAND_DISPLAY").is_some()
        && env::var_os("DISPLAY").is_some()
    {
        unsafe {
            env::set_var("GDK_BACKEND", "x11");
        }
    }

    unsafe {
        let gtk_lib = libc::dlopen(
            b"libgtk-3.so.0\0".as_ptr().cast(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
        let gdk_lib = libc::dlopen(
            b"libgdk-3.so.0\0".as_ptr().cast(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
        let glib_lib = libc::dlopen(
            b"libglib-2.0.so.0\0".as_ptr().cast(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
        let gobj_lib = libc::dlopen(
            b"libgobject-2.0.so.0\0".as_ptr().cast(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );

        if gtk_lib.is_null() || gdk_lib.is_null() || glib_lib.is_null() || gobj_lib.is_null() {
            super::run_daemon_tray_fallback_loop();
            return;
        }

        let Some(gtk_init_check) = load_sym::<GtkInitCheckFn>(gtk_lib, b"gtk_init_check\0") else {
            super::run_daemon_tray_fallback_loop();
            return;
        };
        if gtk_init_check(ptr::null_mut(), ptr::null_mut()) == G_FALSE {
            super::run_daemon_tray_fallback_loop();
            return;
        }

        let (
            Some(gtk_main),
            Some(gtk_main_quit),
            Some(gtk_menu_new),
            Some(gtk_menu_item_new_with_label),
            Some(gtk_menu_shell_append),
            Some(gtk_widget_show_all),
            Some(gtk_clipboard_get),
            Some(gtk_clipboard_set_text),
            Some(gtk_clipboard_set_with_data),
            Some(gtk_selection_data_set),
            Some(gtk_selection_data_get_data),
            Some(gtk_selection_data_get_length),
            Some(gtk_clipboard_request_contents),
            Some(gdk_atom_intern),
            Some(g_timeout_add),
            Some(g_source_remove),
            Some(g_signal_connect_data),
        ) = (
            load_sym::<GtkMainFn>(gtk_lib, b"gtk_main\0"),
            load_sym::<GtkMainQuitFn>(gtk_lib, b"gtk_main_quit\0"),
            load_sym::<GtkMenuNewFn>(gtk_lib, b"gtk_menu_new\0"),
            load_sym::<GtkMenuItemNewWithLabelFn>(gtk_lib, b"gtk_menu_item_new_with_label\0"),
            load_sym::<GtkMenuShellAppendFn>(gtk_lib, b"gtk_menu_shell_append\0"),
            load_sym::<GtkWidgetShowAllFn>(gtk_lib, b"gtk_widget_show_all\0"),
            load_sym::<GtkClipboardGetFn>(gtk_lib, b"gtk_clipboard_get\0"),
            load_sym::<GtkClipboardSetTextFn>(gtk_lib, b"gtk_clipboard_set_text\0"),
            load_sym::<GtkClipboardSetWithDataFn>(gtk_lib, b"gtk_clipboard_set_with_data\0"),
            load_sym::<GtkSelectionDataSetFn>(gtk_lib, b"gtk_selection_data_set\0"),
            load_sym::<GtkSelectionDataGetDataFn>(gtk_lib, b"gtk_selection_data_get_data\0"),
            load_sym::<GtkSelectionDataGetLengthFn>(gtk_lib, b"gtk_selection_data_get_length\0"),
            load_sym::<GtkClipboardRequestContentsFn>(
                gtk_lib,
                b"gtk_clipboard_request_contents\0",
            ),
            load_sym::<GdkAtomInternStaticStringFn>(gdk_lib, b"gdk_atom_intern_static_string\0"),
            load_sym::<GTimeoutAddFn>(glib_lib, b"g_timeout_add\0"),
            load_sym::<GSourceRemoveFn>(glib_lib, b"g_source_remove\0"),
            load_sym::<GSignalConnectDataFn>(gobj_lib, b"g_signal_connect_data\0"),
        ) else {
            super::run_daemon_tray_fallback_loop();
            return;
        };

        // Load AppIndicator3
        let indicator_libs = [
            b"libayatana-appindicator3.so.1\0".as_slice(),
            b"libayatana-appindicator3.so\0".as_slice(),
            b"libappindicator3.so.1\0".as_slice(),
            b"libappindicator3.so\0".as_slice(),
        ];
        let mut ind_lib = ptr::null_mut();
        for name in indicator_libs {
            ind_lib = libc::dlopen(name.as_ptr().cast(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !ind_lib.is_null() {
                break;
            }
        }

        let mut indicator = ptr::null_mut();
        let mut indicator_set_status = None;
        let mut indicator_set_icon_full = None;

        if !ind_lib.is_null() {
            if let (Some(new_with_path), Some(set_status), Some(set_menu)) = (
                load_sym::<AppIndicatorNewWithPathFn>(ind_lib, b"app_indicator_new_with_path\0"),
                load_sym::<AppIndicatorSetStatusFn>(ind_lib, b"app_indicator_set_status\0"),
                load_sym::<AppIndicatorSetMenuFn>(ind_lib, b"app_indicator_set_menu\0"),
            ) {
                indicator_set_status = Some(set_status);
                indicator_set_icon_full =
                    load_sym::<AppIndicatorSetIconFullFn>(ind_lib, b"app_indicator_set_icon_full\0");
                let set_title =
                    load_sym::<AppIndicatorSetTitleFn>(ind_lib, b"app_indicator_set_title\0");

                let icon_dir_c = bundled_icon_dir()
                    .and_then(|p| CString::new(p.to_string_lossy().as_bytes()).ok());
                let icon_dir_ptr = icon_dir_c
                    .as_ref()
                    .map(|c| c.as_ptr())
                    .unwrap_or(ptr::null());
                let icon_name = if icon_dir_c.is_some() {
                    b"tray_icon\0".as_ptr().cast()
                } else {
                    b"xiaomi-interconnect\0".as_ptr().cast()
                };

                indicator = new_with_path(
                    b"com.xiaomi.interconnect\0".as_ptr().cast(),
                    icon_name,
                    0, // APPLICATION_STATUS
                    icon_dir_ptr,
                );

                if !indicator.is_null() {
                    let menu = gtk_menu_new();
                    let open_label = CString::new("打开小米互联").unwrap();
                    let quit_label = CString::new("退出").unwrap();
                    let open_item = gtk_menu_item_new_with_label(open_label.as_ptr());
                    let quit_item = gtk_menu_item_new_with_label(quit_label.as_ptr());

                    g_signal_connect_data(
                        open_item,
                        b"activate\0".as_ptr().cast(),
                        on_menu_open as *const c_void,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        0,
                    );
                    g_signal_connect_data(
                        quit_item,
                        b"activate\0".as_ptr().cast(),
                        on_menu_quit as *const c_void,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        0,
                    );
                    gtk_menu_shell_append(menu, open_item);
                    gtk_menu_shell_append(menu, quit_item);
                    gtk_widget_show_all(menu);

                    set_menu(indicator, menu);
                    set_status(indicator, 1); // ACTIVE
                    if let Some(title_fn) = set_title {
                        let title_c = CString::new("小米互联").unwrap();
                        title_fn(indicator, title_c.as_ptr());
                    }
                }
            }
        }

        let clipboard_atom = gdk_atom_intern(b"CLIPBOARD\0".as_ptr().cast());
        let clipboard = gtk_clipboard_get(clipboard_atom);

        *TRAY_APIS.lock().unwrap() = Some(TrayApis {
            gtk_main_quit,
            gtk_clipboard_set_text,
            gtk_clipboard_set_with_data,
            gtk_selection_data_set,
            gtk_selection_data_get_data,
            gtk_selection_data_get_length,
            gtk_clipboard_request_contents,
            gdk_atom_intern,
            g_timeout_add,
            g_source_remove,
            indicator_set_status,
            indicator_set_icon_full,
        });

        *TRAY_STATE.lock().unwrap() = Some(TrayState {
            client: DaemonClient::new(),
            clipboard,
            indicator,
            flash_timer: 0,
            flash_count: 0,
            owns_clipboard: false,
            gnome_files_payload: CString::default(),
            uri_list_payload: CString::default(),
        });

        if !clipboard.is_null() {
            g_signal_connect_data(
                clipboard,
                b"owner-change\0".as_ptr().cast(),
                on_clipboard_owner_change as *const c_void,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            );
        }

        g_timeout_add(250, poll_daemon_tray_cb, ptr::null_mut());
        gtk_main();
    }
}
