//! GPUI 原生桌面客户端入口、窗口管理与系统托盘宿主。
//! 界面状态机、模态路由与视觉极简规范见 `docs/ui_architecture_and_modal_invariants.md`。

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
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, Bounds, Focusable, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowOptions, prelude::*, px, size,
};

use self::backend::DaemonClient;
use self::mishare_window::MiShareConfirmWindow;
use self::workspace::InterconnectWorkspace;
fn ui_single_instance_socket_path() -> PathBuf {
    crate::paths::default_data_directory().join("ui.sock")
}

/// Ensures at most one GPUI window process exists per user session.
/// If an instance is already running, notifies it to activate and returns `None`.
#[cfg(unix)]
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

/// Windows has no Unix-domain socket in `std`, so the single-instance decision
/// uses a session-local named mutex. A second launch restores the existing
/// window by title before exiting.
#[cfg(target_os = "windows")]
fn acquire_single_ui_instance() -> Option<()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    unsafe {
        let name = HSTRING::from("Local\\com.xiaomi.interconnect.ui");
        let Ok(handle) = CreateMutexW(None, true, &name) else {
            // Without a mutex the app must still start; a duplicate instance is
            // preferable to refusing to run.
            return Some(());
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            activate_existing_window();
            return None;
        }
        // The mutex handle is intentionally never closed: it must stay owned
        // for the whole process lifetime, and dropping a `HANDLE` closes nothing.
        let _held = handle;
        Some(())
    }
}

/// Surfaces the window of the already-running instance.
///
/// `ShowWindow(SW_RESTORE)` also shows a window hidden with `SW_HIDE`; toggling
/// `HWND_TOPMOST` raises it above the current z-order, which plain
/// `SetForegroundWindow` cannot do while another process owns the foreground
/// lock. `AttachThreadInput` is the last resort for keyboard focus.
#[cfg(target_os = "windows")]
fn activate_existing_window() {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        AttachThreadInput, EVENT_MODIFY_STATE, GetCurrentThreadId, OpenEventW, SetEvent,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, FindWindowW, GetForegroundWindow,
        GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE,
        SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, ShowWindow, SW_RESTORE,
    };

    unsafe {
        let Ok(window) = FindWindowW(None, &HSTRING::from("小米互联")) else {
            return;
        };
        let _ = ShowWindow(window, SW_RESTORE);
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        if let Ok(event) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            &HSTRING::from(UI_ACTIVATE_EVENT_NAME),
        ) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetWindowPos(
            window,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
        let _ = BringWindowToTop(window);
        let _ = SetForegroundWindow(window);
        if GetForegroundWindow() == window {
            return;
        }
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return;
        }
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let current_thread = GetCurrentThreadId();
        if foreground_thread == 0 || foreground_thread == current_thread {
            return;
        }
        if AttachThreadInput(current_thread, foreground_thread, true).as_bool() {
            let _ = SetForegroundWindow(window);
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
    }
}

/// Named event a second launch signals so the running instance raises its own
/// window; `SW_RESTORE` alone leaves it behind whatever owns the foreground.
#[cfg(target_os = "windows")]
const UI_ACTIVATE_EVENT_NAME: &str = "Local\\com.xiaomi.interconnect.activate";

#[cfg(target_os = "windows")]
fn create_ui_activate_event() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::core::HSTRING;
    use windows::Win32::System::Threading::CreateEventW;

    unsafe { CreateEventW(None, false, false, &HSTRING::from(UI_ACTIVATE_EVENT_NAME)).ok() }
}

#[cfg(not(any(unix, target_os = "windows")))]
fn acquire_single_ui_instance() -> Option<()> {
    Some(())
}

struct UiSocketGuard {
    path: PathBuf,
}

impl Drop for UiSocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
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

pub struct InProcessMiShareConfirmRequest {
    pub file_name: String,
    pub file_size: u64,
    pub sender_name: String,
    pub out_path: Option<PathBuf>,
    pub auto_accept: bool,
}

static GPUI_MAIN_LOOP_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PENDING_MISHARE_CONFIRM_WINDOWS: std::sync::Mutex<Vec<InProcessMiShareConfirmRequest>> =
    std::sync::Mutex::new(Vec::new());

/// 向当前运行中的 GPUI 主事件循环投递非同账号互传接收确认弹窗请求（需用户点击「接受 / 拒绝」）。
pub fn request_in_process_mishare_confirm(
    file_name: &str,
    file_size: u64,
    sender_name: &str,
    out_path: &std::path::Path,
) -> bool {
    if !GPUI_MAIN_LOOP_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let Ok(mut guard) = PENDING_MISHARE_CONFIRM_WINDOWS.lock() else {
        return false;
    };
    guard.push(InProcessMiShareConfirmRequest {
        file_name: file_name.to_owned(),
        file_size,
        sender_name: sender_name.to_owned(),
        out_path: Some(out_path.to_path_buf()),
        auto_accept: false,
    });
    true
}

/// 向当前运行中的 GPUI 主事件循环投递同账号免确认互传接收进度/完成弹窗请求。
pub fn request_in_process_mishare_receiving_window(
    file_name: &str,
    file_size: u64,
    sender_name: &str,
) -> bool {
    if !GPUI_MAIN_LOOP_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let Ok(mut guard) = PENDING_MISHARE_CONFIRM_WINDOWS.lock() else {
        return false;
    };
    guard.push(InProcessMiShareConfirmRequest {
        file_name: file_name.to_owned(),
        file_size,
        sender_name: sender_name.to_owned(),
        out_path: None,
        auto_accept: true,
    });
    true
}

fn open_mishare_confirm_window_in_app(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: Option<PathBuf>,
    in_process: bool,
    auto_accept: bool,
    cx: &mut App,
) {
    let out_close = out_path.clone();
    let init_title = if auto_accept {
        "正在接收"
    } else {
        "接收文件"
    };
    let bounds = Bounds::centered(None, size(px(360.0), px(156.0)), cx);
    if let Ok(handle) = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(init_title.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_decorations: Some(WindowDecorations::Client),
            window_min_size: Some(size(px(340.0), px(148.0))),
            app_id: Some("com.xiaomi.interconnect".into()),
            ..Default::default()
        },
        move |window, cx| {
            window.on_window_should_close(cx, move |_window, cx| {
                if let Some(ref p) = out_close {
                    if !p.exists() {
                        let _ = fs::write(p, "reject");
                    }
                }
                if !in_process {
                    cx.quit();
                }
                true
            });
            let win_handle = window.window_handle();
            let view = cx.new(|cx| {
                cx.observe_window_appearance(window, |_, window, _| {
                    window.refresh();
                })
                .detach();
                MiShareConfirmWindow::new(
                    file_name,
                    file_size,
                    sender_name,
                    out_path,
                    win_handle,
                    in_process,
                    auto_accept,
                    cx,
                )
            });
            let focus_handle = view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            view
        },
    ) {
        let _ = handle.update(cx, |_, window, _| {
            window.activate_window();
        });
    }
}

pub fn run_mishare_confirm_window(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: PathBuf,
) {
    optimize_gui_process_memory_and_gpu();
    gpui_platform::application().with_assets(assets::EmbeddedImages).run(move |cx: &mut App| {
        mishare_window::bind_mishare_window_keys(cx);
        open_mishare_confirm_window_in_app(
            file_name,
            file_size,
            sender_name,
            Some(out_path),
            false,
            false,
            cx,
        );
        cx.activate(true);
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    /// Autostart entry point: run in the tray with the window minimised.
    Hidden,
    /// Inbound MiShare confirmation dialog spawned by the helper process.
    MiShareConfirm {
        file_name: String,
        file_size: u64,
        sender: String,
        out_path: PathBuf,
    },
    MainWorkspace,
}

impl LaunchMode {
    pub fn from_args(args: &[String]) -> Self {
        let mut start_hidden = false;
        let mut mishare_confirm: Option<(String, u64, String, PathBuf)> = None;
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--hidden" => start_hidden = true,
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
                _ => {}
            }
        }

        if let Some((file_name, file_size, sender, out_path)) = mishare_confirm {
            return Self::MiShareConfirm {
                file_name,
                file_size,
                sender,
                out_path,
            };
        }
        if start_hidden {
            return Self::Hidden;
        }
        Self::MainWorkspace
    }
}

/// 非阻塞日志写入器：业务线程只把格式化结果入队，独立线程负责落盘。
///
/// 文件写入被杀软/磁盘阻塞时只积压或丢弃日志（队列满丢新条目），
/// 绝不冻结业务线程——实测一次 2.5 分钟的 `File::write` 阻塞曾让所有
/// 打日志的线程连同各自持有的业务锁一起冻住，整个应用假死后自行恢复。
struct LogWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.tx.try_send(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter {
            tx: self.tx.clone(),
        }
    }
}

/// 日志文件轮转阈值。巨文件会诱发杀软实时扫描反复阻塞追加写（实测 128 MiB 的
/// `app.log` 连续数分钟写停滞），且无界增长占盘；超过阈值即轮转，保留一份 `.1`。
const LOG_ROTATE_BYTES: u64 = 32 * 1024 * 1024;

/// 轮转 `app.log`：先删旧备份再重命名（Windows 上重命名到已存在目标会失败）。
fn rotate_log(data_dir: &std::path::Path, log_path: &std::path::Path) {
    let _ = fs::remove_file(data_dir.join("app.log.1"));
    let _ = fs::rename(log_path, data_dir.join("app.log.1"));
}

/// Single-process logging: one subscriber owns `<data_dir>/app.log`, replacing
/// the per-process stderr pipes the old daemon and helper used.
fn init_logging(data_dir: &std::path::Path) {
    let log_path = data_dir.join("app.log");
    // 启动时超限先轮转：不把新进程继续拴在已经诱发写阻塞的巨文件上。
    if fs::metadata(&log_path)
        .map(|meta| meta.len() >= LOG_ROTATE_BYTES)
        .unwrap_or(false)
    {
        rotate_log(data_dir, &log_path);
    }
    let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return;
    };
    let mut written = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
    // 2048 条 × 平均 ~200 字节 ≈ 400 KiB 缓冲；写盘卡住时超过即丢弃。
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2048);
    let rotate_dir = data_dir.to_path_buf();
    let rotate_path = log_path.clone();
    let writer = std::thread::Builder::new()
        .name("app-log-writer".to_owned())
        .spawn(move || {
            use std::io::Write as _;
            let mut file = Some(file);
            for buf in rx {
                let Some(handle) = file.as_mut() else {
                    break;
                };
                let _ = handle.write_all(&buf);
                written += buf.len() as u64;
                if written >= LOG_ROTATE_BYTES {
                    // Windows 上重命名打开中的文件会失败，先关再转。
                    drop(file.take());
                    rotate_log(&rotate_dir, &rotate_path);
                    file = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&rotate_path)
                        .ok();
                    written = 0;
                }
            }
        });
    if writer.is_err() {
        return;
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(LogWriter { tx })
        .try_init();
}

pub fn run_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = LaunchMode::from_args(&args);

    if let LaunchMode::MiShareConfirm {
        file_name,
        file_size,
        sender,
        out_path,
    } = mode
    {
        run_mishare_confirm_window(file_name, file_size, sender, out_path);
        return;
    }
    let start_minimized = matches!(mode, LaunchMode::Hidden);

    // Claim the single-instance slot before opening the runtime: a second
    // launch only has to surface the running window and must not open the
    // database, rebind service ports or spawn helpers first.
    let Some(ui_listener) = acquire_single_ui_instance() else {
        return;
    };
    let _guard = UiSocketGuard {
        path: ui_single_instance_socket_path(),
    };

    // Single-process architecture: this process owns the runtime, the tray, the
    // inbound helper supervision and every control path. There is no daemon and
    // no control socket; requests are dispatched in-process.
    let data_dir = crate::paths::default_data_directory();
    let _ = fs::create_dir_all(&data_dir);
    init_logging(&data_dir);
    let runtime = match crate::runtime::Runtime::open(&data_dir) {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(?error, "Failed to open the interconnect runtime");
            eprintln!("无法启动小米互联运行时：{error:#}");
            return;
        }
    };
    let _ = runtime.load_credential();
    if runtime.cross_device_flow_enabled() {
        let _ = runtime.start_unified_service();
    }
    // The removed daemon used to own the local clipboard monitor; the GUI
    // process is now the only owner, so capture must start here.
    let _ = runtime.start_clipboard_monitor_worker();
    crate::runtime::set_process_runtime(&runtime);

    let client = DaemonClient::new();
    #[cfg(target_os = "linux")]
    let _ = crate::host::desktop_scope::register();

    let mut initial_logged_in = client.fetch_snapshot().logged_in;
    if !initial_logged_in {
        let d2d_path = crate::paths::default_data_directory()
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

    #[cfg(not(unix))]
    let _ = &ui_listener;

    optimize_gui_process_memory_and_gpu();
    gpui_platform::application().with_assets(assets::EmbeddedImages).run(move |cx: &mut App| {
        // The workspace replaces its window when the logged-in state flips
        // (login -> workspace metrics). Quitting on the "last window closed"
        // would terminate the app during that hand-over, so lifetime is
        // explicit: titlebar close hides the window; tray quit and the
        // explicit shutdown actions call `cx.quit()` themselves.
        cx.set_quit_mode(gpui::QuitMode::Explicit);
        text_input::bind_text_input_keys(cx);
        components::focus::bind_keys(cx);
        workspace::bind_workspace_keys(cx);
        mishare_window::bind_mishare_window_keys(cx);
        GPUI_MAIN_LOOP_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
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
                    window.on_window_should_close(cx, |window, _cx| {
                        handle_main_window_close(window)
                    });
                    let view = cx.new(|cx| {
                        cx.observe_window_appearance(window, |_, window, _| {
                            window.refresh();
                        })
                        .detach();
                        InterconnectWorkspace::new(cx)
                    });
                    if let Ok(mut slot) = ACTIVE_WORKSPACE_VIEW.lock() {
                        *slot = Some(view.clone());
                    }
                    let focus_handle = view.read(cx).focus_handle(cx);
                    window.focus(&focus_handle, cx);
                    view
                },
            )
            .expect("open GPUI window");
        if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
            *slot = Some(window_handle);
        }
        // Tray, activation listener and periodic heap trimming share one
        // foreground task: the app process is the only owner of the tray now.
        trim_process_heap();
        let tray = tray::AppTrayManager::init().ok();
        #[cfg(target_os = "windows")]
        let activate_event = create_ui_activate_event();
        let mut pending_hidden = start_minimized;
        cx.spawn(async move |cx| {
            let mut tick_count: u32 = 0;
            let mut raise_ticks: u8 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                tick_count = tick_count.wrapping_add(1);
                if tick_count % 180 == 0 {
                    trim_process_heap();
                }
                let pending_confirms: Vec<InProcessMiShareConfirmRequest> =
                    PENDING_MISHARE_CONFIRM_WINDOWS
                        .lock()
                        .map(|mut q| std::mem::take(&mut *q))
                        .unwrap_or_default();
                if !pending_confirms.is_empty() {
                    let _ = cx.update(|cx| {
                        for req in pending_confirms {
                            open_mishare_confirm_window_in_app(
                                req.file_name,
                                req.file_size,
                                req.sender_name,
                                req.out_path,
                                true,
                                req.auto_accept,
                                cx,
                            );
                        }
                    });
                }
                // mapped; minimising during creation is silently undone when
                // the platform shows the window for the first frame.
                if pending_hidden {
                    pending_hidden = false;
                    let _ = cx.update(|cx| {
                        let handle = ACTIVE_WORKSPACE_WINDOW
                            .lock()
                            .ok()
                            .and_then(|slot| *slot);
                        if let Some(handle) = handle {
                            let _ = handle.update(cx, |_, window, _| {
                                hide_active_workspace_window(window)
                            });
                        }
                    });
                }
                let mut activated = false;
                #[cfg(unix)]
                while let Ok((mut stream, _)) = ui_listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                    let line = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                    if line.starts_with('{') {
                        if let Some(rt) = crate::runtime::process_runtime() {
                            let resp = rt.dispatch_daemon_request(line);
                            if let Ok(mut out) = serde_json::to_vec(&resp) {
                                out.push(b'\n');
                                let _ = stream.write_all(&out);
                                let _ = stream.flush();
                            }
                        }
                    } else {
                        activated = true;
                    }
                }
                #[cfg(target_os = "windows")]
                if let Some(event) = activate_event.as_ref() {
                    use windows::Win32::Foundation::WAIT_OBJECT_0;
                    use windows::Win32::System::Threading::WaitForSingleObject;
                    if unsafe { WaitForSingleObject(*event, 0) } == WAIT_OBJECT_0 {
                        activated = true;
                    }
                }
                if let Some(tray) = tray.as_ref() {
                    tray.poll_events(
                        || TRAY_OPEN_REQUESTED.store(true, std::sync::atomic::Ordering::Release),
                        || TRAY_QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::Release),
                    );
                }
                let mut quit = false;
                if TRAY_OPEN_REQUESTED.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    activated = true;
                }
                if TRAY_QUIT_REQUESTED.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    quit = true;
                }
                if quit {
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }
                if activated {
                    raise_ticks = 6;
                }
                if raise_ticks > 0 {
                    raise_ticks -= 1;
                    show_hidden_workspace_window();
                }
                if activated {
                    let _ = cx.update(|cx| {
                        cx.activate(true);
                        show_hidden_workspace_window();
                        let handle = ACTIVE_WORKSPACE_WINDOW
                            .lock()
                            .ok()
                            .and_then(|slot| *slot);
                        let restored = handle
                            .map(|handle| {
                                handle
                                    .update(cx, |_, window, _| window.activate_window())
                                    .is_ok()
                            })
                            .unwrap_or(false);
                        if !restored {
                            reopen_active_workspace_window(cx);
                        }
                    });
                }
            }
        })
        .detach();

        cx.activate(true);
    });

    GPUI_MAIN_LOOP_ACTIVE.store(false, std::sync::atomic::Ordering::Release);
    // The GUI owns the runtime, so it also owns the helper child process: stop
    // the service before exiting so no orphan keeps the UDP port bound.
    runtime.shutdown_daemon_runtime();
}

static TRAY_OPEN_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TRAY_QUIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static ACTIVE_WORKSPACE_WINDOW: std::sync::Mutex<Option<gpui::WindowHandle<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);
static ACTIVE_WORKSPACE_VIEW: std::sync::Mutex<Option<gpui::Entity<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);
static LAST_WORKSPACE_BOUNDS: std::sync::Mutex<Option<Bounds<gpui::Pixels>>> =
    std::sync::Mutex::new(None);

/// Remembers the window geometry before the platform window is removed so the
/// tray can recreate it at the same position.
#[cfg(not(target_os = "windows"))]
fn remember_closed_workspace_window(window: &Window) {
    if let Ok(mut slot) = LAST_WORKSPACE_BOUNDS.lock() {
        *slot = Some(window.bounds());
    }
    if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
        *slot = None;
    }
}

/// Hides the main window without ending the process.
///
/// Windows keeps the native HWND alive and hides it, which preserves the
/// existing `WindowHandle`; Linux/macOS remove the GPUI window and recreate it
/// from `ACTIVE_WORKSPACE_VIEW` when the tray asks for it.
pub(crate) fn hide_active_workspace_window(window: &mut Window) {
    #[cfg(target_os = "windows")]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, ShowWindow, SW_HIDE};

        if let Ok(hwnd) = unsafe { FindWindowW(None, &HSTRING::from("小米互联")) } {
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        } else {
            window.minimize_window();
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        remember_closed_workspace_window(window);
        window.remove_window();
    }
}

/// Handles a platform close request for the main window.
fn handle_main_window_close(window: &mut Window) -> bool {
    #[cfg(target_os = "windows")]
    {
        hide_active_workspace_window(window);
        false
    }

    #[cfg(not(target_os = "windows"))]
    {
        remember_closed_workspace_window(window);
        true
    }
}

fn reopen_active_workspace_window(cx: &mut App) {
    let view = ACTIVE_WORKSPACE_VIEW
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    let Some(view) = view else {
        return;
    };
    let old_bounds = LAST_WORKSPACE_BOUNDS
        .lock()
        .ok()
        .and_then(|slot| *slot)
        .unwrap_or_default();
    let logged_in = view.read(cx).snapshot.logged_in;
    reopen_centered_workspace_window(view, logged_in, old_bounds, cx);
}

/// Windows `Window::activate_window` only restores minimized windows; a window
/// hidden with `SW_HIDE` must be shown explicitly, and raising it above the
/// current z-order keeps a background activation visible.
fn show_hidden_workspace_window() {
    #[cfg(target_os = "windows")]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, FindWindowW, IsWindowVisible, SW_SHOW, SetForegroundWindow,
            ShowWindow,
        };

        if let Ok(hwnd) = unsafe { FindWindowW(None, &HSTRING::from("小米互联")) } {
            if !unsafe { IsWindowVisible(hwnd).as_bool() } {
                let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
            }
            let _ = unsafe { BringWindowToTop(hwnd) };
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
    }
}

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
    if let Ok(mut slot) = ACTIVE_WORKSPACE_VIEW.lock() {
        *slot = Some(view.clone());
    }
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
            window.on_window_should_close(cx, |window, _cx| {
                handle_main_window_close(window)
            });
            view.update(cx, |_, cx| {
                cx.observe_window_appearance(window, |_, window, _| {
                    window.refresh();
                })
                .detach();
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

