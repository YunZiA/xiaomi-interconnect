//! GPUI 原生桌面界面子进程（`--ui` / `--mishare-confirm`）入口与窗口管理。
//! 界面状态机、模态路由与视觉极简规范见 `docs/ui_architecture_and_modal_invariants.md`。

pub mod assets;
pub mod components;
mod desktop_events;
mod store;
pub mod theme;
pub mod views;
pub mod workspace;

pub use self::components::text_input;
pub use self::views::mishare_window;

use std::fs;
use std::path::PathBuf;

use gpui::{
    App, Bounds, Focusable, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowOptions, prelude::*, px, size,
};

use crate::application_api::{AppClient, ConfirmationReply};
use self::mishare_window::MiShareConfirmWindow;
use self::workspace::InterconnectWorkspace;

fn optimize_gui_process_memory_and_gpu() {
    crate::host::memory::configure_process_allocator();
}

fn local_build_id() -> &'static str {
    option_env!("CLIPBOARD_SYNC_BUILD_ID").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// 当前 `--ui` 进程是否处于仅 Debug 构建允许的开发挂载模式（`--dev-attach`）。
static UI_DEV_ATTACH_MODE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 解析实际生效的开发挂载模式：Release 构建强制关闭，防止跳过版本一致性校验。
const fn resolve_dev_attach_mode(requested: bool) -> bool {
    cfg!(debug_assertions) && requested
}

/// 查询当前 `--ui` 进程是否处于已生效的开发挂载模式。
pub(crate) fn is_dev_attach_mode() -> bool {
    cfg!(debug_assertions) && UI_DEV_ATTACH_MODE.load(std::sync::atomic::Ordering::Acquire)
}

/// 判断界面子进程是否接受当前后台返回的构建标识。
fn should_accept_server_build_id(
    server_build_id: &str,
    local_build_id: &str,
    dev_attach: bool,
) -> bool {
    dev_attach || server_build_id == local_build_id
}

/// 判断界面主动退出（`Cmd+Q` / `Ctrl+Q` / macOS 菜单退出）时是否应一并停止后台守护进程。
///
/// 开发挂载模式下只关闭调试界面，避免误杀正在运行的正式常驻后台。
pub(crate) const fn should_shutdown_daemon_on_ui_quit(dev_attach: bool) -> bool {
    !dev_attach
}

/// 返回主工作台窗口标题（供冷启动与登录态重建窗口共享）。
pub(crate) fn workspace_window_title() -> &'static str {
    if is_dev_attach_mode() {
        crate::i18n::common::app_name_dev()
    } else {
        crate::i18n::common::app_name()
    }
}

/// GPUI 子进程在 macOS 上的激活策略角色。
///
/// 全系统仅 `--ui` 主工作台允许以 `Regular` 注册 Dock 图标与顶部应用菜单；
/// 互传确认等独立辅助弹窗保持 `Accessory`，置前获焦但不产生第二个重复 Dock 图标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MacosGpuiWindowRole {
    /// 独立 `--ui` 主工作台进程。
    MainWorkspace,
    /// 独立辅助弹窗进程（如 `--mishare-confirm`）。
    AuxiliaryDialog,
}

impl MacosGpuiWindowRole {
    /// 返回该窗口角色对应的 GPUI macOS `ActivationPolicy` 单一事实源。
    pub(super) const fn activation_policy(self) -> gpui::ActivationPolicy {
        match self {
            Self::MainWorkspace => gpui::ActivationPolicy::Regular,
            Self::AuxiliaryDialog => gpui::ActivationPolicy::Accessory,
        }
    }
}

/// 构造 GPUI 应用实例；在 macOS 上按窗口角色预设初始激活策略，避免辅助弹窗启动期闪现 Dock 图标。
fn build_gpui_application(role: MacosGpuiWindowRole) -> gpui::Application {
    let app = gpui_platform::application().with_assets(assets::EmbeddedImages);
    #[cfg(target_os = "macos")]
    let app = if role.activation_policy() == gpui::ActivationPolicy::Accessory {
        // macOS 下 `WindowingRequest::Headless` 仅将初始激活策略设为 `Accessory` 并保持 `headless = false`，
        // 既可正常打开并渲染 Metal 窗口，又避免 `did_finish_launching` 误切为 `Regular` 注册 Dock 图标。
        app.with_windowing(gpui::WindowingRequest::Headless)
    } else {
        app
    };
    #[cfg(not(target_os = "macos"))]
    let _ = role;
    app
}

/// 按窗口角色收敛 macOS 激活策略并置前激活当前 GPUI 进程。
pub(super) fn activate_gpui_window_role(role: MacosGpuiWindowRole, cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.set_activation_policy(role.activation_policy());
    #[cfg(not(target_os = "macos"))]
    let _ = role;
    cx.activate(true);
}

#[cfg(target_os = "macos")]
gpui::actions!(
    xiaomi_interconnect_app,
    [MacHideApp, MacHideOthers, MacShowAll, MacQuitApp]
);

/// 构造支持 `secondary-*` 跨平台修饰符的快捷键绑定（macOS 解析为 `cmd-*`，其余平台为 `ctrl-*`）。
///
/// `gpui` 中 `KeyBinding::new` 不带宿主平台上下文，遇到 `secondary-` 会直接 panic；
/// 统一经 `KeyBinding::load` 结合当前宿主平台信息解析。
pub(crate) fn platform_key_binding<A: gpui::Action>(
    keystrokes: &str,
    action: A,
    context: Option<&str>,
    cx: &App,
) -> gpui::KeyBinding {
    let predicate = context.map(|ctx| {
        std::rc::Rc::new(
            gpui::KeyBindingContextPredicate::parse(ctx)
                .expect("invalid keybinding context predicate"),
        )
    });
    gpui::KeyBinding::load(keystrokes, Box::new(action), predicate, false, None, cx)
        .expect("invalid keybinding keystrokes")
}

/// macOS 使用原生窗口装饰以启用系统圆角、阴影与左上角红绿灯；Linux/Windows 保持客户端自绘边框。
fn platform_window_decorations() -> Option<WindowDecorations> {
    #[cfg(target_os = "macos")]
    {
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(WindowDecorations::Client)
    }
}

/// 主工作台窗口左上角原生红绿灯坐标（仅 macOS 生效），按目标窗口顶栏高度居中。
fn main_window_traffic_light_position(logged_in: bool) -> Option<gpui::Point<gpui::Pixels>> {
    #[cfg(target_os = "macos")]
    {
        use components::{HEADER_HEIGHT_PX, PAGE_HEADER_HEIGHT_PX, SIDEBAR_PADDING_X_PX};
        const MACOS_TRAFFIC_LIGHT_HEIGHT_PX: f32 = 14.0;
        const WINDOW_BORDER_PX: f32 = 1.0;

        let (x, y) = if logged_in {
            (
                WINDOW_BORDER_PX + SIDEBAR_PADDING_X_PX * 2.0,
                WINDOW_BORDER_PX + (PAGE_HEADER_HEIGHT_PX - MACOS_TRAFFIC_LIGHT_HEIGHT_PX) / 2.0,
            )
        } else {
            let inset = WINDOW_BORDER_PX + (HEADER_HEIGHT_PX - MACOS_TRAFFIC_LIGHT_HEIGHT_PX) / 2.0;
            (inset, inset)
        };
        Some(gpui::point(px(x), px(y)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = logged_in;
        None
    }
}

/// 小米互传接收确认弹窗左上角原生红绿灯坐标（仅 macOS 生效）。
fn confirm_window_traffic_light_position() -> Option<gpui::Point<gpui::Pixels>> {
    #[cfg(target_os = "macos")]
    {
        Some(gpui::point(px(12.0), px(12.0)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 仅重建 macOS 顶部原生应用菜单文案（供冷启动与运行时切换语言共用）。
#[cfg(target_os = "macos")]
pub(crate) fn refresh_macos_app_menus(cx: &mut App) {
    let dev_attach = is_dev_attach_mode();
    let quit_label = if dev_attach {
        crate::i18n::tr("关闭调试界面", "Close Debug UI")
    } else {
        crate::i18n::tr("退出小米互联", "Quit Xiaomi Interconnect")
    };
    cx.set_menus(vec![gpui::Menu {
        name: crate::i18n::common::app_name().into(),
        items: vec![
            gpui::MenuItem::os_submenu(
                crate::i18n::tr("服务", "Services"),
                gpui::SystemMenuType::Services,
            ),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action(
                crate::i18n::tr("隐藏小米互联", "Hide Xiaomi Interconnect"),
                MacHideApp,
            ),
            gpui::MenuItem::action(crate::i18n::tr("隐藏其他", "Hide Others"), MacHideOthers),
            gpui::MenuItem::action(crate::i18n::tr("全部显示", "Show All"), MacShowAll),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action(quit_label, MacQuitApp),
        ],
        disabled: false,
    }]);
}

/// 配置 macOS 顶部原生应用菜单（「小米互联」隐藏与退出项）及对应全局动作。
#[cfg(target_os = "macos")]
fn configure_macos_app_menus(client: AppClient, cx: &mut App) {
    let dev_attach = is_dev_attach_mode();
    cx.on_action(|_: &MacHideApp, cx| cx.hide());
    cx.on_action(|_: &MacHideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &MacShowAll, cx| cx.unhide_other_apps());
    cx.on_action(move |_: &MacQuitApp, cx| {
        if should_shutdown_daemon_on_ui_quit(dev_attach) {
            client.system().shutdown();
        }
        cx.quit();
    });
    cx.bind_keys([
        gpui::KeyBinding::new("cmd-h", MacHideApp, None),
        gpui::KeyBinding::new("cmd-alt-h", MacHideOthers, None),
        gpui::KeyBinding::new("cmd-q", MacQuitApp, None),
    ]);
    refresh_macos_app_menus(cx);
}

#[allow(clippy::too_many_arguments)]
fn open_mishare_confirm_window_in_app(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: Option<PathBuf>,
    reply: Option<ConfirmationReply>,
    prompt_id: Option<String>,
    in_process: bool,
    auto_accept: bool,
    network_switch: bool,
    client: Option<AppClient>,
    cx: &mut App,
) {
    let out_close = out_path.clone();
    let reply_close = reply.clone();
    let prompt_id_close = prompt_id.clone();
    let client_close = client.clone();
    let decision_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(auto_accept));
    let decision_sent_close = std::sync::Arc::clone(&decision_sent);
    let init_title = if network_switch {
        crate::i18n::tr("异网互传", "Cross-Network Transfer")
    } else if auto_accept {
        crate::i18n::tr("正在接收", "Receiving")
    } else {
        crate::i18n::tr("接收文件", "Receive File")
    };
    let bounds = Bounds::centered(None, size(px(360.0), px(156.0)), cx);
    let open_task = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(init_title.into()),
                appears_transparent: true,
                traffic_light_position: confirm_window_traffic_light_position(),
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_decorations: platform_window_decorations(),
            window_min_size: Some(size(px(340.0), px(148.0))),
            app_id: Some("com.xiaomi.interconnect".into()),
            ..Default::default()
        },
        move |window, cx| {
            window.on_window_should_close(cx, move |_window, cx| {
                if !decision_sent_close.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    if let Some(reply) = &reply_close {
                        reply.decide(false);
                    }
                    if let Some(ref p) = out_close {
                        if !p.exists() {
                            let _ = fs::write(p, "reject");
                        }
                    }
                    if let (Some(prompt_id), Some(client)) = (&prompt_id_close, &client_close) {
                        if let Some(ipc) = client.ipc_client() {
                            let _ = ipc.request_blocking(
                                crate::ipc::protocol::RpcRequest::TransferReplyReceivePrompt {
                                    prompt_id: prompt_id.clone(),
                                    accepted: false,
                                },
                            );
                        }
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
                    prompt_id,
                    decision_sent,
                    win_handle,
                    in_process,
                    auto_accept,
                    network_switch,
                    client,
                    cx,
                )
            });
            let focus_handle = view.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            view
        },
    );
    cx.spawn(async move |cx| {
        if let Ok(handle) = open_task.await {
            let _ = handle.update(cx, |_, window, _| {
                window.activate_window();
            });
        }
    })
    .detach();
}

pub fn run_mishare_confirm_window(
    file_name: String,
    file_size: u64,
    sender_name: String,
    out_path: PathBuf,
) {
    optimize_gui_process_memory_and_gpu();
    build_gpui_application(MacosGpuiWindowRole::AuxiliaryDialog).run(move |cx: &mut App| {
        cx.set_quit_mode(gpui::QuitMode::LastWindowClosed);
        components::focus::bind_keys(cx);
        mishare_window::bind_mishare_window_keys(cx);
        open_mishare_confirm_window_in_app(
            file_name,
            file_size,
            sender_name,
            Some(out_path),
            None,
            None,
            false,
            false,
            false,
            None,
            cx,
        );
        activate_gpui_window_role(MacosGpuiWindowRole::AuxiliaryDialog, cx);
    });
}

fn run_mishare_confirm_ipc_window(
    data_dir: PathBuf,
    prompt_id: String,
    file_name: String,
    file_size: u64,
    sender_name: String,
    auto_accept: bool,
    network_switch: bool,
) {
    let ipc = match crate::ipc::IpcClient::connect_blocking(
        &data_dir,
        crate::ipc::protocol::ClientRole::ConfirmWindow,
    ) {
        Ok(ipc) => ipc,
        Err(error) => {
            tracing::warn!(%error, "互传确认弹窗无法连接本地 IPC 后台，直接退出");
            return;
        }
    };
    if ipc.server_build_id() != local_build_id() {
        tracing::warn!(
            server_build_id = %ipc.server_build_id(),
            local_build_id = %local_build_id(),
            "互传确认弹窗与后台构建标识不一致，直接退出"
        );
        return;
    }

    let client = AppClient::from_ipc(std::sync::Arc::clone(&ipc));
    optimize_gui_process_memory_and_gpu();
    build_gpui_application(MacosGpuiWindowRole::AuxiliaryDialog).run(move |cx: &mut App| {
            cx.set_quit_mode(gpui::QuitMode::LastWindowClosed);
            components::focus::bind_keys(cx);
            mishare_window::bind_mishare_window_keys(cx);
            open_mishare_confirm_window_in_app(
                file_name,
                file_size,
                sender_name,
                None,
                None,
                Some(prompt_id),
                false,
                auto_accept && !network_switch,
                network_switch,
                Some(client),
                cx,
            );
            let lifecycle_ipc = std::sync::Arc::clone(&ipc);
            let task = cx.spawn(async move |cx| {
                tokio::select! {
                    _ = lifecycle_ipc.wait_shutdown() => {}
                    _ = lifecycle_ipc.wait_disconnected() => {}
                }
                let _ = cx.update(|cx| cx.quit());
            });
            let mut tasks = vec![task];
            cx.on_app_quit(move |_cx| {
                tasks.clear();
                std::future::ready(())
            })
            .detach();
            activate_gpui_window_role(MacosGpuiWindowRole::AuxiliaryDialog, cx);
        });
}

/// 解析 `--mishare-confirm` 参数并启动独立接收确认弹窗。
///
/// 同时支持新 IPC 具名参数（`--prompt-id` / `--file-name` / `--file-size` / `--sender` / `--auto-accept`）
/// 与旧位置参数（`--mishare-confirm <file> <size> <sender> <out_path>`）。
pub(crate) fn run_mishare_confirm_from_args(args: &[String], data_dir: PathBuf) {
    let _ = fs::create_dir_all(&data_dir);
    let _logging = crate::host::logging::init_logging(&data_dir, crate::host::logging::Role::Confirm);
    theme::initialize_theme_preferences(&data_dir);
    crate::i18n::set_language_preference(crate::host::config::AppConfig::load_readonly(&data_dir).language);

    let mut prompt_id: Option<String> = None;
    let mut file_name: Option<String> = None;
    let mut file_size: Option<u64> = None;
    let mut sender: Option<String> = None;
    let mut auto_accept = false;
    let mut network_switch = false;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--prompt-id" => prompt_id = iter.next().cloned(),
            "--file-name" => file_name = iter.next().cloned(),
            "--file-size" => file_size = iter.next().and_then(|s| s.parse::<u64>().ok()),
            "--sender" => sender = iter.next().cloned(),
            "--auto-accept" => auto_accept = true,
            "--network-switch" => network_switch = true,
            "--data-dir" => {
                let _ = iter.next();
            }
            _ => {}
        }
    }

    if let Some(prompt_id) = prompt_id {
        run_mishare_confirm_ipc_window(
            data_dir,
            prompt_id,
            file_name.unwrap_or_else(|| "received_file".to_string()),
            file_size.unwrap_or(0),
            sender.unwrap_or_else(|| crate::i18n::device::default_device_name().to_string()),
            auto_accept,
            network_switch,
        );
        return;
    }

    let mut iter = args.iter();
    let mut parsed: Option<(String, u64, String, PathBuf)> = None;
    while let Some(arg) = iter.next() {
        if arg == "--mishare-confirm" {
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
                .unwrap_or_else(|| crate::i18n::device::default_device_name().to_string());
            let out_path = iter
                .next()
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("mishare_confirm_out.txt"));
            parsed = Some((fname, fsize, sender, out_path));
            break;
        }
    }

    let (file_name, file_size, sender, out_path) = parsed.unwrap_or_else(|| {
        (
            "received_file".to_string(),
            0,
            crate::i18n::device::default_device_name().to_string(),
            std::env::temp_dir().join("mishare_confirm_out.txt"),
        )
    });
    run_mishare_confirm_window(file_name, file_size, sender, out_path);
}

/// 启动独立的 `--ui` 桌面主界面子进程，经本地 IPC 连接常驻后台。
///
/// 当 `dev_attach` 为 `true` 且当前为 Debug 构建时，允许直连不同构建标识的常驻后台，
/// 并在主动退出时保留后台进程继续运行。
pub(crate) fn run_ui_process(data_dir: PathBuf, dev_attach: bool) {
    let dev_attach_enabled = resolve_dev_attach_mode(dev_attach);
    UI_DEV_ATTACH_MODE.store(dev_attach_enabled, std::sync::atomic::Ordering::Release);

    let _ = fs::create_dir_all(&data_dir);
    let logging = crate::host::logging::init_logging(&data_dir, crate::host::logging::Role::Ui);
    theme::initialize_theme_preferences(&data_dir);
    crate::i18n::set_language_preference(crate::host::config::AppConfig::load_readonly(&data_dir).language);

    if dev_attach && !dev_attach_enabled {
        tracing::warn!("Release 构建不支持 --dev-attach，已忽略并保持严格构建标识校验");
        eprintln!("提示：Release 构建不支持 --dev-attach，已忽略并保持严格构建标识校验。");
    }

    let ipc = match crate::ipc::IpcClient::connect_blocking(
        &data_dir,
        crate::ipc::protocol::ClientRole::Ui,
    ) {
        Ok(ipc) => ipc,
        Err(error) => {
            tracing::warn!(%error, "无法连接本地 IPC 后台，退出界面子进程");
            if dev_attach_enabled {
                eprintln!(
                    "错误：无法连接本地 IPC 后台（数据目录：{}）：{error}",
                    data_dir.display()
                );
                drop(logging);
                std::process::exit(1);
            }
            return;
        }
    };

    if !should_accept_server_build_id(ipc.server_build_id(), local_build_id(), dev_attach_enabled) {
        tracing::warn!(
            server_build_id = %ipc.server_build_id(),
            local_build_id = %local_build_id(),
            "后台守护进程与界面子进程构建标识不一致，退出界面子进程"
        );
        eprintln!(
            "错误：后台守护进程（{}）与当前界面（{}）构建标识不一致；调试样式请改用 scripts/dev_ui.sh 或传入 --dev-attach。",
            ipc.server_build_id(),
            local_build_id()
        );
        return;
    }

    if dev_attach_enabled && ipc.server_build_id() != local_build_id() {
        tracing::info!(
            server_build_id = %ipc.server_build_id(),
            local_build_id = %local_build_id(),
            "开发挂载模式已直连当前常驻后台（退出调试界面不会停止后台）"
        );
    }

    let client = AppClient::from_ipc(ipc);
    let initial_logged_in = client.account().snapshot().logged_in;

    optimize_gui_process_memory_and_gpu();
    let app = build_gpui_application(MacosGpuiWindowRole::MainWorkspace);
    #[cfg(target_os = "macos")]
    {
        app.on_reopen(|cx| {
            desktop_events::activate_workspace(cx);
        });
        let open_url_ipc = client.ipc_client().cloned();
        app.on_open_urls(move |urls| {
            if let Some(paths) = crate::host::finder_send::consume_urls(&urls) {
                if let Some(ipc) = open_url_ipc.as_ref() {
                    ipc.send_unawaited(crate::ipc::protocol::RpcRequest::OpenMiShareSend { paths });
                }
            }
        });
    }
    app.run(move |cx: &mut App| {
        cx.set_quit_mode(gpui::QuitMode::LastWindowClosed);
        text_input::bind_text_input_keys(cx);
        components::focus::bind_keys(cx);
        workspace::bind_workspace_keys(cx);
        mishare_window::bind_mishare_window_keys(cx);
        #[cfg(target_os = "macos")]
        configure_macos_app_menus(client.clone(), cx);
        let (init_size, min_size) = workspace_window_sizes(initial_logged_in);
        let bounds = Bounds::centered(None, init_size, cx);
        let client_for_window = client.clone();
        let open_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(workspace_window_title().into()),
                    appears_transparent: true,
                    traffic_light_position: main_window_traffic_light_position(
                        initial_logged_in,
                    ),
                }),
                window_background: WindowBackgroundAppearance::Opaque,
                window_decorations: platform_window_decorations(),
                window_min_size: Some(min_size),
                app_id: Some("com.xiaomi.interconnect".into()),
                ..Default::default()
            },
            move |window, cx| {
                window.on_window_should_close(cx, |window, _cx| {
                    handle_main_window_close(window)
                });
                let view = cx.new(|cx| {
                    cx.observe_window_appearance(window, |_, window, _| {
                        window.refresh();
                    })
                    .detach();
                    InterconnectWorkspace::new(client_for_window.clone(), cx)
                });
                let focus_handle = view.read(cx).focus_handle(cx);
                window.focus(&focus_handle, cx);
                view
            },
        );
        cx.spawn(async move |cx| {
            let window_handle = open_task.await.expect("open GPUI window");
            if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
                *slot = Some(window_handle);
            }
            cx.update(|cx| {
                desktop_events::start_ui_events(client, cx);
                activate_gpui_window_role(MacosGpuiWindowRole::MainWorkspace, cx);
            });
        })
        .detach();
    });
    // 关闭窗口仅退出 `--ui` 子进程以释放 GPUI 与 GPU 内存，严禁在此停止后台守护进程。
}

static ACTIVE_WORKSPACE_WINDOW: std::sync::Mutex<Option<gpui::WindowHandle<InterconnectWorkspace>>> =
    std::sync::Mutex::new(None);

/// 关闭当前主窗口并退出 `--ui` 子进程（后台服务继续常驻）。
pub(crate) fn hide_active_workspace_window(window: &mut Window) {
    window.remove_window();
}

/// 处理主窗口的系统关闭请求：全平台允许直接关闭窗口以退出 `--ui`。
fn handle_main_window_close(_window: &mut Window) -> bool {
    true
}

/// 冷启动和切换登录态共用初始尺寸、最小尺寸（逻辑像素）。
fn workspace_window_sizes(logged_in: bool) -> (gpui::Size<gpui::Pixels>, gpui::Size<gpui::Pixels>) {
    if logged_in {
        (size(px(900.0), px(560.0)), size(px(820.0), px(560.0)))
    } else {
        (size(px(344.0), px(388.0)), size(px(324.0), px(380.0)))
    }
}

/// 按目标登录态尺寸在原窗口中心位置异步打开新主窗口，并在新窗口挂载后通过 `cx.defer` 安全销毁旧窗口。
pub fn reopen_centered_workspace_window(
    view: gpui::Entity<InterconnectWorkspace>,
    old_window: gpui::AnyWindowHandle,
    logged_in: bool,
    old_bounds: Bounds<gpui::Pixels>,
    cx: &mut App,
) -> gpui::Task<bool> {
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
    let open_task = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(workspace_window_title().into()),
                appears_transparent: true,
                traffic_light_position: main_window_traffic_light_position(logged_in),
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_decorations: platform_window_decorations(),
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
            // 在 `open_window_sync` 将新窗口登记入 `cx.windows` 后、同一轮 `flush_effects` 重绘前移除旧窗口，
            // 既避免 `QuitMode::LastWindowClosed` 在 0 窗口瞬间误退，也防止新旧双窗共享视图在测试模式下交替重绘。
            cx.defer(move |cx| {
                let _ = old_window.update(cx, |_, window, _| window.remove_window());
            });
            view
        },
    );
    cx.spawn(async move |_cx| {
        if let Ok(handle) = open_task.await {
            if let Ok(mut slot) = ACTIVE_WORKSPACE_WINDOW.lock() {
                *slot = Some(handle);
            }
            true
        } else {
            false
        }
    })
}

#[cfg(test)]
mod activation_policy_tests {
    use super::MacosGpuiWindowRole;

    #[test]
    fn only_main_workspace_uses_regular_activation_policy() {
        assert_eq!(
            MacosGpuiWindowRole::MainWorkspace.activation_policy(),
            gpui::ActivationPolicy::Regular
        );
        assert_eq!(
            MacosGpuiWindowRole::AuxiliaryDialog.activation_policy(),
            gpui::ActivationPolicy::Accessory
        );
    }
}

#[cfg(test)]
mod dev_attach_policy_tests {
    use super::{
        resolve_dev_attach_mode, should_accept_server_build_id, should_shutdown_daemon_on_ui_quit,
    };

    #[test]
    fn dev_attach_mode_only_enables_in_debug_builds() {
        assert!(!resolve_dev_attach_mode(false));
        assert_eq!(resolve_dev_attach_mode(true), cfg!(debug_assertions));
    }

    #[test]
    fn server_build_id_check_relaxes_only_when_dev_attach_is_enabled() {
        assert!(should_accept_server_build_id("0.1.10+a", "0.1.10+a", false));
        assert!(!should_accept_server_build_id("0.1.10+a", "0.1.10+b", false));
        assert!(should_accept_server_build_id("0.1.10+a", "0.1.10+a", true));
        assert!(should_accept_server_build_id("0.1.10+a", "0.1.10+b", true));
    }

    #[test]
    fn ui_quit_only_shuts_down_daemon_outside_dev_attach_mode() {
        assert!(should_shutdown_daemon_on_ui_quit(false));
        assert!(!should_shutdown_daemon_on_ui_quit(true));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use components::{HEADER_HEIGHT_PX, PAGE_HEADER_HEIGHT_PX, SIDEBAR_PADDING_X_PX};

    #[test]
    fn macos_traffic_lights_center_in_workspace_and_login_headers() {
        const MACOS_TRAFFIC_LIGHT_HEIGHT_PX: f32 = 14.0;
        const WINDOW_BORDER_PX: f32 = 1.0;

        let main = main_window_traffic_light_position(true).expect("macOS 主窗口应返回红绿灯坐标");
        assert_eq!(main.x, px(WINDOW_BORDER_PX + SIDEBAR_PADDING_X_PX * 2.0));
        assert_eq!(
            main.y + px(MACOS_TRAFFIC_LIGHT_HEIGHT_PX / 2.0),
            px(WINDOW_BORDER_PX + PAGE_HEADER_HEIGHT_PX / 2.0)
        );

        let login = main_window_traffic_light_position(false).expect("macOS 登录窗应返回红绿灯坐标");
        assert_eq!(login.x, login.y);
        assert_eq!(
            login.y + px(MACOS_TRAFFIC_LIGHT_HEIGHT_PX / 2.0),
            px(WINDOW_BORDER_PX + HEADER_HEIGHT_PX / 2.0)
        );
    }
}

