// GUI 应用：Windows 下不创建控制台窗口（测试二进制保留控制台以便看输出）。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

//! 小米互联互通（Xiaomi Interconnect）——多角色单二进制桌面客户端。
//!
//! 根据启动参数在 `main()` 最早阶段分流角色，确保常驻后台守护进程（`--daemon`/`--hidden`/默认启动）
//! 永不触碰 GPUI 或 GPU 图形上下文，主界面（`--ui`）与弹窗按需作为独立子进程拉起并在关窗时彻底退出。

localnx::define_locales! {
    default: "en-US",
    supported: ["zh-CN", "en-US"],
}
catalog! { path: "src/i18n/locales" }

#[macro_use]
pub(crate) mod i18n;
mod application_api;
pub(crate) mod application_events;
mod bootstrap;
mod continuity;
mod daemon;
mod gpui_app;
mod host;
mod ipc;
mod note_document;
mod paths;
mod platform;
mod runtime;
mod service_api;
mod services;

use std::path::PathBuf;

/// 单二进制可执行文件支持的进程角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessRole {
    /// 默认启动：探测/唤醒已有后台，或成为后台守护进程并拉起 `--ui`。
    LaunchOrActivate,
    /// 静默后台守护进程（`--daemon` / `--hidden`），不自动弹出主窗口。
    DaemonOnly,
    /// 独立 GPUI 主界面子进程（`--ui`）。
    Ui,
    /// 独立互传接收确认弹窗子进程（`--mishare-confirm`）。
    MishareConfirm,
    /// 独立投屏渲染窗口子进程（`--mirror-window`）。
    MirrorWindow,
    /// 一次性配置当前可执行文件的 Windows 防火墙入站规则后立即退出（`--configure-firewall`）。
    ConfigureFirewall,
    /// 从外部入口（如 Windows 右键菜单或 SendTo）发起互传发送（`--mishare-send [--] <path>...`）。
    MiShareSend,
}

impl ProcessRole {
    /// 返回该进程角色在 macOS 上是否允许注册 Dock 图标。
    ///
    /// 单二进制多进程共享同一 `.app` Bundle：全系统仅独立 `--ui` 主界面子进程在窗口打开期间
    /// 切为 `Regular` 显示唯一 Dock 图标，后台守护进程与辅助窗口子进程均保持 `Accessory`。
    #[cfg(any(target_os = "macos", test))]
    #[allow(dead_code)]
    const fn shows_macos_dock_icon(self) -> bool {
        matches!(self, Self::Ui)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedArgs {
    role: ProcessRole,
    custom_data_dir: Option<PathBuf>,
    mirror_endpoint: Option<String>,
    dev_attach: bool,
    after_update: bool,
    compat_render: bool,
    mishare_send_paths: Vec<PathBuf>,
}

/// 解析进程启动参数，提取可选 `--data-dir <path>`、`--endpoint <value>`、`--dev-attach`、`--after-update`、`--compat-render`、`--mishare-send [--] <path>...` 与进程角色。
///
/// 一旦识别到 `--mishare-confirm`，后续互传选项值或位置参数（如文件名、发送方名称）即使与
/// 角色标志重名（如 `--ui`、`--hidden`、`--dev-attach`、`--after-update`、`--compat-render`、`--mishare-send`），
/// 也不会覆盖已锁定的 `MishareConfirm` 角色或误开调试挂载；
/// 同样地，一旦识别到 `--mishare-send`，可选跳过紧随其后的单个 `--` 后，剩余非空参数均原样作为待发送文件路径收集。
fn parse_launch_args(args: &[String]) -> ParsedArgs {
    let mut role = ProcessRole::LaunchOrActivate;
    let mut custom_data_dir = None;
    let mut mirror_endpoint = None;
    let mut dev_attach = false;
    let mut after_update = false;
    let mut compat_render = false;
    let mut mishare_send_paths = Vec::new();

    let mut idx = 1usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--data-dir" => {
                if let Some(value) = args.get(idx + 1) {
                    if !value.is_empty() {
                        custom_data_dir = Some(PathBuf::from(value));
                    }
                    idx += 2;
                    continue;
                }
            }
            "--endpoint" => {
                if let Some(value) = args.get(idx + 1) {
                    if !value.is_empty() {
                        mirror_endpoint = Some(value.clone());
                    }
                    idx += 2;
                    continue;
                }
            }
            "--prompt-id" | "--file-name" | "--file-size" | "--sender" => {
                if args.get(idx + 1).is_some() {
                    idx += 2;
                    continue;
                }
            }
            "--auto-accept" | "--network-switch" => {
                idx += 1;
                continue;
            }
            "--mishare-confirm" => {
                role = ProcessRole::MishareConfirm;
                dev_attach = false;
                after_update = false;
            }
            "--mishare-send" if role != ProcessRole::MishareConfirm => {
                role = ProcessRole::MiShareSend;
                dev_attach = false;
                after_update = false;
                idx += 1;
                if args.get(idx).map(String::as_str) == Some("--") {
                    idx += 1;
                }
                let mut seen = std::collections::HashSet::new();
                while idx < args.len() {
                    if !args[idx].is_empty() {
                        let path = PathBuf::from(&args[idx]);
                        if seen.insert(path.clone()) {
                            mishare_send_paths.push(path);
                        }
                    }
                    idx += 1;
                }
                break;
            }
            "--ui" if role != ProcessRole::MishareConfirm => role = ProcessRole::Ui,
            "--dev-attach" if role != ProcessRole::MishareConfirm => dev_attach = true,
            "--after-update" if role != ProcessRole::MishareConfirm => after_update = true,
            "--compat-render" if role != ProcessRole::MishareConfirm => compat_render = true,
            "--daemon" | "--hidden" if role != ProcessRole::MishareConfirm => {
                role = ProcessRole::DaemonOnly;
            }
            "--mirror-window" if role != ProcessRole::MishareConfirm => {
                role = ProcessRole::MirrorWindow;
            }
            "--configure-firewall" if role != ProcessRole::MishareConfirm => {
                role = ProcessRole::ConfigureFirewall;
            }
            _ => {}
        }
        idx += 1;
    }

    ParsedArgs {
        role,
        custom_data_dir,
        mirror_endpoint,
        dev_attach,
        after_update,
        compat_render,
        mishare_send_paths,
    }
}

/// 将外部命令行传入的待发送文件路径规范化为绝对路径并保序去重。
fn normalize_cli_send_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let cwd = std::env::current_dir().ok();
    let mut seen = std::collections::HashSet::new();
    let mut normalized = Vec::with_capacity(paths.len());
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        let abs = if path.is_absolute() {
            path
        } else if let Some(ref base) = cwd {
            base.join(path)
        } else {
            path
        };
        if seen.insert(abs.clone()) {
            normalized.push(abs);
        }
    }
    normalized
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let parsed = parse_launch_args(&args);
    let data_dir = parsed
        .custom_data_dir
        .clone()
        .unwrap_or_else(paths::default_data_directory);

    // 必须在派生日志线程、Tokio 运行时或初始化 GPUI 前的单线程阶段处理 `--compat-render`。
    if parsed.compat_render
        && matches!(
            parsed.role,
            ProcessRole::LaunchOrActivate | ProcessRole::DaemonOnly | ProcessRole::MiShareSend
        )
    {
        let _ = host::ui_prefs::set_compat_render(&data_dir, true);
    }
    if matches!(parsed.role, ProcessRole::Ui | ProcessRole::MishareConfirm) {
        #[cfg(target_os = "windows")]
        let _ = host::ui_prefs::apply_windows_compat_render_env(parsed.compat_render, &data_dir);
    }

    match parsed.role {
        ProcessRole::Ui => gpui_app::run_ui_process(data_dir, parsed.dev_attach),
        ProcessRole::DaemonOnly => {
            daemon::run_daemon_only(data_dir, parsed.custom_data_dir, parsed.after_update)
        }
        ProcessRole::MishareConfirm => gpui_app::run_mishare_confirm_from_args(&args, data_dir),
        ProcessRole::MirrorWindow => {
            if let Some(endpoint) = parsed.mirror_endpoint.as_deref() {
                services::mirror::wgpu_window::run_mirror_window_process(endpoint, &data_dir);
            } else {
                eprintln!("--mirror-window 缺少必需参数 --endpoint <path_or_pipe>");
            }
        }
        ProcessRole::ConfigureFirewall => {
            if let Err(err) = platform::firewall::configure_current_exe_firewall() {
                eprintln!("配置 Windows 防火墙规则失败：{err}");
                std::process::exit(1);
            }
        }
        ProcessRole::MiShareSend => {
            let paths = normalize_cli_send_paths(parsed.mishare_send_paths);
            if paths.is_empty() {
                daemon::launch_or_activate(data_dir, parsed.custom_data_dir, parsed.after_update);
            } else {
                daemon::launch_or_send_mishare(data_dir, parsed.custom_data_dir, paths);
            }
        }
        ProcessRole::LaunchOrActivate => {
            daemon::launch_or_activate(data_dir, parsed.custom_data_dir, parsed.after_update);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ParsedArgs, ProcessRole, parse_launch_args};
    use std::path::PathBuf;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_launch_args_handles_all_roles_and_custom_data_dir() {
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect"])),
            ParsedArgs {
                role: ProcessRole::LaunchOrActivate,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--daemon"])),
            ParsedArgs {
                role: ProcessRole::DaemonOnly,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--hidden"])),
            ParsedArgs {
                role: ProcessRole::DaemonOnly,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--ui",
                "--data-dir",
                "/tmp/xi-test"
            ])),
            ParsedArgs {
                role: ProcessRole::Ui,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-test")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--data-dir",
                "/tmp/xi-confirm",
                "--mishare-confirm",
                "demo.txt",
                "42",
                "Phone",
                "/tmp/out.txt"
            ])),
            ParsedArgs {
                role: ProcessRole::MishareConfirm,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-confirm")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--mirror-window",
                "--endpoint",
                "/tmp/m-12345678.sock",
                "--data-dir",
                "/tmp/xi-mirror"
            ])),
            ParsedArgs {
                role: ProcessRole::MirrorWindow,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-mirror")),
                mirror_endpoint: Some("/tmp/m-12345678.sock".to_string()),
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--configure-firewall"])),
            ParsedArgs {
                role: ProcessRole::ConfigureFirewall,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_launch_args_supports_dev_attach_for_ui_regardless_of_order() {
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--ui", "--dev-attach"])),
            ParsedArgs {
                role: ProcessRole::Ui,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: true,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--dev-attach", "--ui"])),
            ParsedArgs {
                role: ProcessRole::Ui,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: true,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--after-update"])),
            ParsedArgs {
                role: ProcessRole::LaunchOrActivate,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: true,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_launch_args_supports_compat_render_flag() {
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--compat-render"])),
            ParsedArgs {
                role: ProcessRole::LaunchOrActivate,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: true,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--ui", "--compat-render"])),
            ParsedArgs {
                role: ProcessRole::Ui,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: true,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--compat-render", "--ui"])),
            ParsedArgs {
                role: ProcessRole::Ui,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: true,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&["xiaomi_interconnect", "--compat-render", "--daemon"])),
            ParsedArgs {
                role: ProcessRole::DaemonOnly,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: true,
                mishare_send_paths: Vec::new(),
            }
        );
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--compat-render",
                "--mishare-confirm",
                "--prompt-id",
                "prompt-compat"
            ])),
            ParsedArgs {
                role: ProcessRole::MishareConfirm,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: true,
                mishare_send_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_launch_args_preserves_mishare_confirm_when_values_match_role_flags() {
        // 标志式传参：文件名、发送方字面值为 `--ui` / `--hidden`，且含 `--auto-accept` 与 `--data-dir`。
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--mishare-confirm",
                "--prompt-id",
                "prompt-1",
                "--file-name",
                "--ui",
                "--file-size",
                "1024",
                "--sender",
                "--hidden",
                "--auto-accept",
                "--data-dir",
                "/tmp/xi-confirm-flags",
            ])),
            ParsedArgs {
                role: ProcessRole::MishareConfirm,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-confirm-flags")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );

        // 标志式传参：文件名与发送方字面值为 `--dev-attach` / `--mishare-send` / `--compat-render` 时也不得覆盖角色或开启兼容模式。
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--mishare-confirm",
                "--file-name",
                "--compat-render",
                "--sender",
                "--dev-attach",
                "--data-dir",
                "/tmp/xi-confirm-dev-flag",
            ])),
            ParsedArgs {
                role: ProcessRole::MishareConfirm,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-confirm-dev-flag")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );

        // 位置式传参：文件名/发送方字面值为 `--ui` / `--hidden` / `--daemon` / `--mirror-window` / `--dev-attach` / `--compat-render` / `--mishare-send`。
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--mishare-confirm",
                "--ui",
                "2048",
                "--hidden",
                "--daemon",
                "--mirror-window",
                "--dev-attach",
                "--compat-render",
                "--mishare-send",
                "--data-dir",
                "/tmp/xi-confirm-pos",
            ])),
            ParsedArgs {
                role: ProcessRole::MishareConfirm,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-confirm-pos")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_launch_args_collects_mishare_send_paths_safely() {
        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--data-dir",
                "/tmp/xi-send",
                "--mishare-send",
                "--",
                "/tmp/a.png",
                "--ui",
                "--data-dir",
                "/tmp/a.png",
                "",
                "/tmp/b.pdf",
            ])),
            ParsedArgs {
                role: ProcessRole::MiShareSend,
                custom_data_dir: Some(PathBuf::from("/tmp/xi-send")),
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: vec![
                    PathBuf::from("/tmp/a.png"),
                    PathBuf::from("--ui"),
                    PathBuf::from("--data-dir"),
                    PathBuf::from("/tmp/b.pdf"),
                ],
            }
        );

        assert_eq!(
            parse_launch_args(&argv(&[
                "xiaomi_interconnect",
                "--mishare-send",
                "/tmp/single.txt",
            ])),
            ParsedArgs {
                role: ProcessRole::MiShareSend,
                custom_data_dir: None,
                mirror_endpoint: None,
                dev_attach: false,
                after_update: false,
                compat_render: false,
                mishare_send_paths: vec![PathBuf::from("/tmp/single.txt")],
            }
        );
    }

    #[test]
    fn macos_dock_icon_is_exclusive_to_ui_process_role() {
        assert!(!ProcessRole::LaunchOrActivate.shows_macos_dock_icon());
        assert!(!ProcessRole::DaemonOnly.shows_macos_dock_icon());
        assert!(ProcessRole::Ui.shows_macos_dock_icon());
        assert!(!ProcessRole::MishareConfirm.shows_macos_dock_icon());
        assert!(!ProcessRole::MirrorWindow.shows_macos_dock_icon());
        assert!(!ProcessRole::ConfigureFirewall.shows_macos_dock_icon());
        assert!(!ProcessRole::MiShareSend.shows_macos_dock_icon());
    }
}
