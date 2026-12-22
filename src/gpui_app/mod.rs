//! GPUI 原生桌面客户端入口、窗口管理与系统托盘宿主。
//! 界面状态机、模态路由与视觉极简规范见 `docs/ui_architecture_and_modal_invariants.md`。

pub mod assets;
pub mod components;
mod desktop_events;
mod logging;
mod single_instance;
mod store;
pub mod theme;
pub mod tray;
pub mod views;
pub mod workspace;

pub use self::components::text_input;
pub use self::views::mishare_window;

use std::env;
use std::fs;
use std::path::PathBuf;

use gpui::{
    App, Bounds, Focusable, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowOptions, prelude::*, px, size,
};

use crate::application_api::AppClient;
use self::logging::init_logging;
use self::mishare_window::MiShareConfirmWindow;
use self::single_instance::acquire_single_ui_instance;
#[cfg(unix)]
use self::single_instance::{UiSocketGuard, ui_single_instance_socket_path};
use self::workspace::InterconnectWorkspace;
fn optimize_gui_process_memory_and_gpu() {
    #[cfg(target_os = "linux")]
    unsafe {
        // 将 glibc 每线程 malloc arena 上限压低至 2（默认为 8 × 核数），防止多线程后台执行器造成内存碎片膨胀。
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

pub(crate) fn trim_process_heap() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}

use crate::application_api::{ConfirmationReply, ReceivePromptHandler};

fn open_mishare_confirm_window_in_app(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: Option<PathBuf>,
    reply: Option<ConfirmationReply>,
    in_process: bool,
    auto_accept: bool,
    client: Option<AppClient>,
    cx: &mut App,
) {
    let out_close = out_path.clone();
    let reply_close = reply.clone();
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
                if let Some(reply) = &reply_close {
                    reply.decide(false);
                }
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
                    reply,
                    win_handle,
                    in_process,
                    auto_accept,
                    client,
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
        components::focus::bind_keys(cx);
        mishare_window::bind_mishare_window_keys(cx);
        open_mishare_confirm_window_in_app(
            file_name,
            file_size,
            sender_name,
            Some(out_path),
            None,
            false,
            false,
            None,
            cx,
        );
        cx.activate(true);
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    /// 开机自启模式：以托盘常驻启动并隐藏主窗口。
    Hidden,
    /// 辅助路径拉起的入站小米互传接收确认弹窗模式。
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

pub(crate) fn run_main(start: fn(&std::path::Path, ReceivePromptHandler) -> anyhow::Result<AppClient>) {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = LaunchMode::from_args(&args);
    let data_dir = crate::paths::default_data_directory();

    if let LaunchMode::MiShareConfirm {
        file_name,
        file_size,
        sender,
        out_path,
    } = mode
    {
        theme::initialize_theme_preferences(&data_dir);
        run_mishare_confirm_window(file_name, file_size, sender, out_path);
        return;
    }
    let start_minimized = matches!(mode, LaunchMode::Hidden);

    // 先占领单实例锁再初始化 Runtime：二次启动只需唤醒现有窗口，绝不能重复打开数据库或绑定端口。
    let Some(ui_listener) = acquire_single_ui_instance() else {
        return;
    };
    #[cfg(unix)]
    let _guard = UiSocketGuard {
        path: ui_single_instance_socket_path(),
    };

    // 单进程架构：由当前进程统一持有 Runtime、系统托盘、服务监管与全部控制面请求，无独立守护进程与控制套接字。
    let _ = fs::create_dir_all(&data_dir);
    theme::initialize_theme_preferences(&data_dir);
    init_logging(&data_dir);
    let (prompt_handler, prompts) = desktop_events::prompt_channel();
    let client = match start(&data_dir, prompt_handler) {
        Ok(client) => client,
        Err(error) => {
            tracing::error!(?error, "Failed to open the interconnect runtime");
            eprintln!("无法启动小米互联运行时：{error:#}");
            return;
        }
    };
    #[cfg(target_os = "linux")]
    let _ = crate::host::desktop_scope::register();

    let initial_logged_in = client.account().snapshot().logged_in;

    #[cfg(not(unix))]
    let _ = &ui_listener;
    #[cfg(unix)]
    let ui_socket = crate::application_api::compat::UiSocketWorker::start(ui_listener, &client);
    #[cfg(target_os = "windows")]
    let _activation = single_instance::ActivationWait::register()
        .inspect_err(|error| tracing::warn!(%error, "无法监听单实例激活事件"));

    optimize_gui_process_memory_and_gpu();
    let shutdown = client.clone();
    gpui_platform::application().with_assets(assets::EmbeddedImages).run(move |cx: &mut App| {
        // 登录态切换（登录页 -> 主工作区）时会替换窗口；若按“最后窗口关闭即退出”会在交接瞬间误退，
        // 因此显式控制退出时机：点标题栏关闭仅隐藏窗口，仅托盘“退出”或显式退出动作才调用 `cx.quit()`。
        cx.set_quit_mode(gpui::QuitMode::Explicit);
        text_input::bind_text_input_keys(cx);
        components::focus::bind_keys(cx);
        workspace::bind_workspace_keys(cx);
        mishare_window::bind_mishare_window_keys(cx);
        let (init_size, min_size) = workspace_window_sizes(initial_logged_in);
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
                        InterconnectWorkspace::new(client.clone(), cx)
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
        trim_process_heap();
        desktop_events::start(
            client,
            prompts,
            start_minimized,
            #[cfg(unix)]
            ui_socket,
            cx,
        );

        cx.activate(true);
    });

    // 退出前由本进程停止运行时及全部网络服务，避免遗留端口占用。
    shutdown.system().shutdown();
}

static ACTIVE_WORKSPACE_WINDOW: std::sync::Mutex<Option<gpui::WindowHandle<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);
static ACTIVE_WORKSPACE_VIEW: std::sync::Mutex<Option<gpui::Entity<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);
static LAST_WORKSPACE_BOUNDS: std::sync::Mutex<Option<Bounds<gpui::Pixels>>> =
    std::sync::Mutex::new(None);

/// 在平台窗口销毁前记住几何位置，便于从托盘重新打开时在原位置恢复。
#[cfg(not(target_os = "windows"))]
fn remember_closed_workspace_window(window: &Window) {
    *crate::host::lock_policy::reset_cache(&LAST_WORKSPACE_BOUNDS, "工作台窗口位置") =
        Some(window.bounds());
    if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
        *slot = None;
    }
}

/// 隐藏主窗口而不退出进程。
///
/// Windows 保留原生 HWND 并执行 `SW_HIDE` 以维持既有 `WindowHandle`；
/// Linux/macOS 则移除 GPUI 窗口，待托盘唤醒时基于 `ACTIVE_WORKSPACE_VIEW` 重建。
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

/// 处理主窗口的系统关闭请求：Windows 隐藏句柄并拦截关闭，其余平台记录坐标后允许移除窗口。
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
    let old_bounds = (*crate::host::lock_policy::reset_cache(
        &LAST_WORKSPACE_BOUNDS, "工作台窗口位置",
    ))
        .unwrap_or_default();
    let logged_in = view.read(cx).snapshot(cx).logged_in;
    reopen_centered_workspace_window(view, logged_in, old_bounds, cx);
}

/// Windows 下 `Window::activate_window` 仅恢复最小化窗口；对 `SW_HIDE` 隐藏的窗口需显式 `SW_SHOW` 并抬升 Z 序。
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

/// 冷启动和切换登录态共用初始尺寸、最小尺寸（逻辑像素）。
fn workspace_window_sizes(logged_in: bool) -> (gpui::Size<gpui::Pixels>, gpui::Size<gpui::Pixels>) {
    if logged_in {
        (size(px(900.0), px(560.0)), size(px(820.0), px(560.0)))
    } else {
        (size(px(360.0), px(490.0)), size(px(340.0), px(460.0)))
    }
}

pub fn reopen_centered_workspace_window(
    view: gpui::Entity<InterconnectWorkspace>,
    logged_in: bool,
    old_bounds: Bounds<gpui::Pixels>,
    cx: &mut App,
) {
    let (target_size, min_size) = workspace_window_sizes(logged_in);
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

