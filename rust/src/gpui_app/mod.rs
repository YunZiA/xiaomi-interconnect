pub mod assets;
pub mod backend;
pub mod components;
pub mod theme;
pub mod tray;
pub mod views;
pub mod workspace;

pub use self::components::text_input;
pub use self::views::mishare_window;

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, Bounds, Focusable, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowOptions, prelude::*, px, size,
};
use serde_json::json;

use self::backend::DaemonClient;
use self::mishare_window::{MiShareConfirmWindow, MiShareSendWindow};
use self::workspace::InterconnectWorkspace;
fn ui_single_instance_socket_path() -> PathBuf {
    let daemon_sock = crate::daemon::socket_path_from_environment();
    if let Some(parent) = daemon_sock.parent() {
        return parent.join("ui.sock");
    }
    crate::daemon::default_data_directory().join("ui.sock")
}

/// Ensures at most one GPUI window process exists per user session.
/// If an instance is already running, notifies it to activate and returns `None`.
fn acquire_single_ui_instance() -> Option<UnixListener> {
    let sock_path = ui_single_instance_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = stream.write_all(b"activate\n");
        let _ = stream.flush();
        return None;
    }
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).ok()?;
    let _ = listener.set_nonblocking(true);
    Some(listener)
}

struct UiSocketGuard {
    path: PathBuf,
    client: DaemonClient,
}

impl Drop for UiSocketGuard {
    fn drop(&mut self) {
        let _ = self
            .client
            .call("ui.detach", json!({ "pid": std::process::id() }));
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn run_daemon_tray_fallback_loop() {
    let client = DaemonClient::new();
    let mut clipboard = arboard::Clipboard::new().ok();
    loop {
        if let Ok(res) = client.call("tray.poll_file", json!({})) {
            if let Some(text) = res
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                if clipboard.is_none() {
                    clipboard = arboard::Clipboard::new().ok();
                }
                if let Some(ref mut cb) = clipboard {
                    let _ = cb.set_text(text.to_owned());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn optimize_gui_process_memory_and_gpu() {
    #[cfg(target_os = "linux")]
    unsafe {
        // Cap glibc per-thread malloc arenas to 2 (default is 8 * num_cores)
        // to prevent multi-threaded background executor arena fragmentation.
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

pub(crate) fn trim_process_heap() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}
fn parse_file_arg(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = trimmed.strip_prefix("file://") {
        urlencoding::decode(rest)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| rest.to_string())
    } else {
        trimmed.to_string()
    };
    let candidate = PathBuf::from(path_str);
    fs::canonicalize(&candidate)
        .ok()
        .or_else(|| candidate.exists().then_some(candidate))
}

fn mishare_send_single_instance_socket_path() -> PathBuf {
    let daemon_sock = crate::daemon::socket_path_from_environment();
    if let Some(parent) = daemon_sock.parent() {
        return parent.join("mishare_send.sock");
    }
    crate::daemon::default_data_directory().join("mishare_send.sock")
}

fn acquire_single_mishare_send_instance() -> Option<(UnixListener, PathBuf)> {
    let sock_path = mishare_send_single_instance_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
        let _ = stream.write_all(b"activate\n");
        let _ = stream.flush();
        return None;
    }
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).ok()?;
    let _ = listener.set_nonblocking(true);
    Some((listener, sock_path))
}

struct MiShareSocketGuard {
    path: PathBuf,
}

impl Drop for MiShareSocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn run_mishare_send_window(files: Vec<PathBuf>, initial_target: Option<String>) {
    optimize_gui_process_memory_and_gpu();
    let client = DaemonClient::new();
    client.ensure_daemon_running();

    let Some((mishare_listener, sock_path)) = acquire_single_mishare_send_instance() else {
        return;
    };
    let _guard = MiShareSocketGuard { path: sock_path };

    gpui_platform::application().run(move |cx: &mut App| {
        mishare_window::bind_mishare_window_keys(cx);
        let files_for_win = files.clone();
        let target_for_win = initial_target.clone();
        let bounds = Bounds::centered(None, size(px(840.0), px(500.0)), cx);
        let win_handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("小米互传".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    window_background: WindowBackgroundAppearance::Transparent,
                    window_decorations: Some(WindowDecorations::Client),
                    window_min_size: Some(size(px(720.0), px(440.0))),
                    app_id: Some("com.xiaomi.interconnect".into()),
                    ..Default::default()
                },
                move |window, cx| {
                    window.on_window_should_close(cx, |_window, cx| {
                        cx.quit();
                        true
                    });
                    let view = cx.new(|cx| {
                        cx.observe_window_appearance(window, |_, window, _| {
                            window.refresh();
                        })
                        .detach();
                        MiShareSendWindow::new_with_target(files_for_win, target_for_win, cx)
                    });
                    let focus_handle = view.read(cx).focus_handle(cx);
                    window.focus(&focus_handle, cx);
                    view
                },
            )
            .ok();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let mut activated = false;
                while let Ok((_stream, _)) = mishare_listener.accept() {
                    activated = true;
                }
                if activated {
                    let _ = cx.update(|cx| {
                        cx.activate(true);
                        if let Some(handle) = win_handle {
                            let _ = handle.update(cx, |_, window, _| {
                                window.activate_window();
                            });
                        }
                    });
                }
            }
        })
        .detach();
        cx.activate(true);
    });
}

pub fn run_mishare_confirm_window(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: PathBuf,
) {
    optimize_gui_process_memory_and_gpu();
    gpui_platform::application().run(move |cx: &mut App| {
        mishare_window::bind_mishare_window_keys(cx);
        let file_name_win = file_name.clone();
        let sender_win = sender_name.clone();
        let out_win = out_path.clone();
        let out_close = out_path.clone();
        let bounds = Bounds::centered(None, size(px(420.0), px(250.0)), cx);
        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("小米互传 · 接收文件确认".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                window_background: WindowBackgroundAppearance::Transparent,
                window_decorations: Some(WindowDecorations::Client),
                window_min_size: Some(size(px(400.0), px(240.0))),
                app_id: Some("com.xiaomi.interconnect".into()),
                ..Default::default()
            },
            move |window, cx| {
                window.on_window_should_close(cx, move |_window, cx| {
                    if !out_close.exists() {
                        let _ = fs::write(&out_close, "reject");
                    }
                    cx.quit();
                    true
                });
                let view = cx.new(|cx| {
                    cx.observe_window_appearance(window, |_, window, _| {
                        window.refresh();
                    })
                    .detach();
                    MiShareConfirmWindow::new(file_name_win, file_size, sender_win, out_win, cx)
                });
                let focus_handle = view.read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                view
            },
        );
        cx.activate(true);
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    DaemonTray {
        daemon_socket: Option<String>,
    },
    Hidden {
        daemon_socket: Option<String>,
    },
    MiShareConfirm {
        file_name: String,
        file_size: u64,
        sender: String,
        out_path: PathBuf,
        daemon_socket: Option<String>,
    },
    MiShareSend {
        files: Vec<PathBuf>,
        target: Option<String>,
        daemon_socket: Option<String>,
    },
    MainWorkspace {
        daemon_client_mode: bool,
        daemon_socket: Option<String>,
    },
}

impl LaunchMode {
    pub fn from_args(args: &[String]) -> Self {
        let mut daemon_tray = false;
        let mut start_hidden = false;
        let mut daemon_client_mode = false;
        let mut daemon_socket: Option<String> = None;
        let mut mishare_files: Vec<PathBuf> = Vec::new();
        let mut mishare_target: Option<String> = None;
        let mut mishare_confirm: Option<(String, u64, String, PathBuf)> = None;
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--mishare-target" => {
                    mishare_target = iter.next().cloned();
                }
                "--daemon-tray" => daemon_tray = true,
                "--hidden" => start_hidden = true,
                "--daemon-client" => daemon_client_mode = true,
                "--daemon-socket" => {
                    if let Some(sock) = iter.next() {
                        daemon_socket = Some(sock.clone());
                    }
                }
                "--mishare-confirm" => {
                    let fname = iter
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "received_file".to_string());
                    let fsize = iter
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let sender = iter
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "小米设备".to_string());
                    let out_path = iter
                        .next()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| std::env::temp_dir().join("mishare_confirm_out.txt"));
                    mishare_confirm = Some((fname, fsize, sender, out_path));
                }
                "--mishare-send" => {
                    for rest in iter.by_ref() {
                        if let Some(p) = parse_file_arg(rest) {
                            mishare_files.push(p);
                        }
                    }
                }
                other if !other.starts_with('-') => {
                    if let Some(p) = parse_file_arg(other) {
                        mishare_files.push(p);
                    }
                }
                _ => {}
            }
        }

        if let Some((file_name, file_size, sender, out_path)) = mishare_confirm {
            return Self::MiShareConfirm {
                file_name,
                file_size,
                sender,
                out_path,
                daemon_socket,
            };
        }
        if daemon_tray {
            return Self::DaemonTray { daemon_socket };
        }
        if !mishare_files.is_empty() {
            return Self::MiShareSend {
                files: mishare_files,
                target: mishare_target,
                daemon_socket,
            };
        }
        if start_hidden {
            return Self::Hidden { daemon_socket };
        }
        Self::MainWorkspace {
            daemon_client_mode,
            daemon_socket,
        }
    }

    fn daemon_socket(&self) -> Option<&str> {
        match self {
            Self::DaemonTray { daemon_socket }
            | Self::Hidden { daemon_socket }
            | Self::MiShareConfirm { daemon_socket, .. }
            | Self::MiShareSend { daemon_socket, .. }
            | Self::MainWorkspace { daemon_socket, .. } => daemon_socket.as_deref(),
        }
    }
}

pub fn run_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = LaunchMode::from_args(&args);
    if let Some(sock) = mode.daemon_socket() {
        unsafe {
            env::set_var("CLIPBOARD_SYNC_DAEMON_SOCKET", sock);
        }
    }

    match mode {
        LaunchMode::MiShareConfirm {
            file_name,
            file_size,
            sender,
            out_path,
            ..
        } => {
            run_mishare_confirm_window(file_name, file_size, sender, out_path);
            return;
        }
        LaunchMode::DaemonTray { .. } => {
            tray::run_daemon_tray();
            return;
        }
        LaunchMode::MiShareSend { files, target, .. } => {
            run_mishare_send_window(files, target);
            return;
        }
        LaunchMode::Hidden { .. } => {
            let client = DaemonClient::new();
            client.ensure_daemon_running();
            return;
        }
        LaunchMode::MainWorkspace {
            daemon_client_mode, ..
        } => {
            let client = DaemonClient::new();
            client.ensure_daemon_running();
            if !daemon_client_mode {
                for _ in 0..25 {
                    if client.call("daemon.open_ui", json!({})).is_ok() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        }
    }
    let client = DaemonClient::new();
    let _ = crate::host::desktop_scope::register();
    let Some(ui_listener) = acquire_single_ui_instance() else {
        // Another UI window is already open and has been notified to activate.
        return;
    };
    let _ = client.call("ui.attach", json!({ "pid": std::process::id() }));
    let _guard = UiSocketGuard {
        path: ui_single_instance_socket_path(),
        client: client.clone(),
    };

    let mut initial_logged_in = client.fetch_snapshot().logged_in;
    if !initial_logged_in {
        let d2d_path = crate::daemon::default_data_directory()
            .join("xiaomi")
            .join("d2d-keys.json");
        if d2d_path.is_file() {
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(50));
                if client.fetch_snapshot().logged_in {
                    initial_logged_in = true;
                    break;
                }
            }
        }
    }

    optimize_gui_process_memory_and_gpu();
    gpui_platform::application().run(move |cx: &mut App| {
        text_input::bind_text_input_keys(cx);
        workspace::bind_workspace_keys(cx);

        let (init_size, min_size) = if initial_logged_in {
            (size(px(980.0), px(680.0)), size(px(820.0), px(560.0)))
        } else {
            (size(px(360.0), px(490.0)), size(px(340.0), px(460.0)))
        };
        let bounds = Bounds::centered(None, init_size, cx);
        let window_handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("小米互联".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    window_background: WindowBackgroundAppearance::Opaque,
                    window_decorations: Some(WindowDecorations::Client),
                    window_min_size: Some(min_size),
                    app_id: Some("com.xiaomi.interconnect".into()),
                    ..Default::default()
                },
                |window, cx| {
                    window.on_window_should_close(cx, |_window, cx| {
                        cx.quit();
                        true
                    });
                    let view = cx.new(|cx| {
                        cx.observe_window_appearance(window, |_, window, _| {
                            window.refresh();
                        })
                        .detach();
                        InterconnectWorkspace::new(cx)
                    });
                    let focus_handle = view.read(cx).focus_handle(cx);
                    window.focus(&focus_handle, cx);
                    view
                },
            )
            .expect("open GPUI window");
        if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
            *slot = Some(window_handle);
        }

        // Listen for activation requests from subsequent launches or tray clicks
        trim_process_heap();
        cx.spawn(async move |cx| {
            let mut tick_count: u32 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                tick_count = tick_count.wrapping_add(1);
                if tick_count % 60 == 0 {
                    trim_process_heap();
                }
                let mut activated = false;
                while let Ok((_stream, _)) = ui_listener.accept() {
                    activated = true;
                }
                if activated {
                    let _ = cx.update(|cx| {
                        cx.activate(true);
                        if let Ok(slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
                            if let Some(handle) = *slot {
                                let _ = handle.update(cx, |_, window, _| {
                                    window.activate_window();
                                });
                            }
                        }
                    });
                }
            }
        })
        .detach();

        cx.activate(true);
    });
}

static ACTIVE_WORKSPACE_WINDOW: std::sync::Mutex<Option<gpui::WindowHandle<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);

pub fn reopen_centered_workspace_window(
    view: gpui::Entity<InterconnectWorkspace>,
    logged_in: bool,
    old_bounds: Bounds<gpui::Pixels>,
    cx: &mut App,
) {
    let (target_size, min_size) = if logged_in {
        (size(px(980.0), px(680.0)), size(px(820.0), px(560.0)))
    } else {
        (size(px(360.0), px(490.0)), size(px(340.0), px(460.0)))
    };
    let bounds = if old_bounds.origin.x > px(0.0) || old_bounds.origin.y > px(0.0) {
        let cx_pt = old_bounds.origin.x + old_bounds.size.width * 0.5;
        let cy_pt = old_bounds.origin.y + old_bounds.size.height * 0.5;
        let nx = (cx_pt - target_size.width * 0.5).max(px(0.0));
        let ny = (cy_pt - target_size.height * 0.5).max(px(0.0));
        Bounds::new(gpui::point(nx, ny), target_size)
    } else {
        Bounds::centered(None, target_size, cx)
    };
    if let Ok(handle) = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("小米互联".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_decorations: Some(WindowDecorations::Client),
            window_min_size: Some(min_size),
            app_id: Some("com.xiaomi.interconnect".into()),
            ..Default::default()
        },
        move |window, cx| {
            window.on_window_should_close(cx, |_window, cx| {
                cx.quit();
                true
            });
            let focus_handle = view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            view
        },
    ) {
        if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
            *slot = Some(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_mode_parses_daemon_tray_with_socket() {
        let args = vec![
            "--daemon-tray".to_string(),
            "--daemon-socket".to_string(),
            "/run/user/1000/clipboard-sync/daemon.sock".to_string(),
        ];
        assert_eq!(
            LaunchMode::from_args(&args),
            LaunchMode::DaemonTray {
                daemon_socket: Some("/run/user/1000/clipboard-sync/daemon.sock".to_string()),
            }
        );
    }

    #[test]
    fn launch_mode_parses_daemon_client_and_hidden() {
        let client_args = vec![
            "--daemon-client".to_string(),
            "--daemon-socket".to_string(),
            "/tmp/d.sock".to_string(),
        ];
        assert_eq!(
            LaunchMode::from_args(&client_args),
            LaunchMode::MainWorkspace {
                daemon_client_mode: true,
                daemon_socket: Some("/tmp/d.sock".to_string()),
            }
        );

        let hidden_args = vec!["--hidden".to_string()];
        assert_eq!(
            LaunchMode::from_args(&hidden_args),
            LaunchMode::Hidden {
                daemon_socket: None,
            }
        );
    }

    #[test]
    fn launch_mode_parses_mishare_send_with_target() {
        let tmp = std::env::temp_dir().join("launch_mode_test_file.txt");
        let _ = std::fs::write(&tmp, b"ok");
        let canonical = std::fs::canonicalize(&tmp).unwrap();
        let args = vec![
            "--mishare-target".to_string(),
            "Xiaomi 17".to_string(),
            "--mishare-send".to_string(),
            tmp.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            LaunchMode::from_args(&args),
            LaunchMode::MiShareSend {
                files: vec![canonical],
                target: Some("Xiaomi 17".to_string()),
                daemon_socket: None,
            }
        );
        let _ = std::fs::remove_file(&tmp);
    }
}
