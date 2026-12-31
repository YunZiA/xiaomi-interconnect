//! 常驻后台守护进程宿主模块（零 GPUI / 零 GPU 依赖）。
//!
//! 负责进程单实例仲裁、后台 Runtime 生命周期、本地 IPC 服务端、三端原生系统托盘，
//! 以及按需拉起/唤醒/回收独立 `--ui` 界面进程。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

mod confirm_spawn;
mod event_loop;
mod single_instance;
mod supervisor;
mod tray;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::ipc::IpcServer;

use self::single_instance::ProbeOutcome;
use self::supervisor::ChildSupervisor;

/// 默认入口：已有同版本后台或旧版实例运行则直接退出，否则启动为常驻后台并拉起主界面。
pub(crate) fn launch_or_activate(
    data_dir: PathBuf,
    custom_data_dir: Option<PathBuf>,
    after_update: bool,
) {
    if !after_update
        && matches!(
            single_instance::try_connect_or_upgrade(&data_dir, true),
            ProbeOutcome::HandledByExisting | ProbeOutcome::LegacyInstanceRunning
        )
    {
        return;
    }
    run_daemon(data_dir, custom_data_dir, true, after_update, None);
}

/// 仅后台入口（开机自启 / `--daemon`）：已有同版本后台或旧版实例运行则直接退出，否则静默常驻不自动弹窗。
pub(crate) fn run_daemon_only(
    data_dir: PathBuf,
    custom_data_dir: Option<PathBuf>,
    after_update: bool,
) {
    if !after_update
        && matches!(
            single_instance::try_connect_or_upgrade(&data_dir, false),
            ProbeOutcome::HandledByExisting | ProbeOutcome::LegacyInstanceRunning
        )
    {
        return;
    }
    run_daemon(data_dir, custom_data_dir, false, after_update, None);
}

/// 外部互传入口（`--mishare-send`）：优先将待发送文件转发给已有后台，冷启动时抢锁成为后台并投递首批文件。
pub(crate) fn launch_or_send_mishare(
    data_dir: PathBuf,
    custom_data_dir: Option<PathBuf>,
    paths: Vec<PathBuf>,
) {
    if matches!(
        single_instance::try_forward_mishare_send(&data_dir, &paths),
        ProbeOutcome::HandledByExisting | ProbeOutcome::LegacyInstanceRunning
    ) {
        return;
    }
    run_daemon(data_dir, custom_data_dir, true, false, Some(paths));
}

fn run_daemon(
    data_dir: PathBuf,
    custom_data_dir: Option<PathBuf>,
    spawn_ui_on_start: bool,
    after_update: bool,
    initial_mishare_send: Option<Vec<PathBuf>>,
) {
    crate::host::memory::configure_process_allocator();

    let lock_guard = if after_update {
        // 自动更新重启场景：等待旧守护进程完成退出并释放单实例锁（最多 15 秒），绝不向濒死旧进程转发激活。
        let mut acquired = None;
        for _ in 0..150 {
            match single_instance::try_acquire_daemon_lock(&data_dir) {
                Ok(Some(guard)) => {
                    acquired = Some(guard);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(err) => {
                    eprintln!("更新后获取后台守护进程单实例锁失败: {err}");
                    return;
                }
            }
        }
        let Some(guard) = acquired else {
            eprintln!("等待旧版后台守护进程退出超时，未能接管单实例锁");
            return;
        };
        guard
    } else {
        match single_instance::try_acquire_daemon_lock(&data_dir) {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                // 并发启动竞争锁失败：等待胜出者绑定 IPC 后重试转发，然后退出。
                // Windows 经典右键冷启动多选文件时会并发拉起多个进程，将等待上限放宽至 10 秒确保零丢文件。
                let max_attempts = if initial_mishare_send.is_some() { 200 } else { 20 };
                for _ in 0..max_attempts {
                    std::thread::sleep(Duration::from_millis(50));
                    let outcome = match initial_mishare_send.as_deref() {
                        Some(paths) => single_instance::try_forward_mishare_send(&data_dir, paths),
                        None => single_instance::try_connect_or_upgrade(&data_dir, spawn_ui_on_start),
                    };
                    if matches!(
                        outcome,
                        ProbeOutcome::HandledByExisting | ProbeOutcome::LegacyInstanceRunning
                    ) {
                        return;
                    }
                }
                return;
            }
            Err(err) => {
                eprintln!("获取后台守护进程单实例锁失败: {err}");
                return;
            }
        }
    };

    crate::host::updater::cleanup_after_update(&data_dir, crate::runtime::runtime_build_id());

    let _logging = crate::host::logging::init_logging(&data_dir, crate::host::logging::Role::App);
    crate::host::notify::ensure_platform_notification_identity(&data_dir);

    #[cfg(target_os = "linux")]
    if let Err(err) = crate::host::desktop_scope::register() {
        tracing::debug!(%err, "注册 Linux 桌面 systemd scope 未生效，继续运行");
    }

    let prompt_slot = confirm_spawn::PromptSpawnSlot::new();
    let receive_prompt_handler = prompt_slot.into_handler();

    let runtime = match crate::bootstrap::start_runtime(&data_dir, receive_prompt_handler) {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, data_dir = %data_dir.display(), "启动后台运行时失败");
            return;
        }
    };

    // 必须在 `start_runtime` 加载持久化语言偏好后再自校正右键菜单路径与多语言文案。
    if let Err(err) = crate::host::windows_context_menu::sync_if_enabled() {
        tracing::warn!(%err, "启动时自校正 Windows 右键互传菜单失败，继续运行");
    }

    let open_notify = Arc::new(Notify::new());
    let quit_notify = Arc::new(Notify::new());

    let activate_cb: Arc<dyn Fn() + Send + Sync> = {
        let open = Arc::clone(&open_notify);
        Arc::new(move || open.notify_one())
    };
    let shutdown_cb: Arc<dyn Fn() + Send + Sync> = {
        let quit = Arc::clone(&quit_notify);
        Arc::new(move || quit.notify_one())
    };

    let ipc_server = match IpcServer::start(
        Arc::clone(&runtime),
        Arc::clone(&activate_cb),
        Arc::clone(&shutdown_cb),
    ) {
        Ok(server) => server,
        Err(err) => {
            tracing::error!(%err, data_dir = %data_dir.display(), "启动本地 IPC 服务失败");
            runtime.shutdown_daemon_runtime();
            return;
        }
    };
    {
        let server = Arc::clone(&ipc_server);
        runtime.set_mirror_unlock_guard_sink(Arc::new(move |active| {
            server.broadcast_mirror_unlock_guard(active);
        }));
    }

    #[cfg(unix)]
    let compat_state = single_instance::bind_compat_ui_socket(&data_dir).map(|(listener, guard)| {
        let worker = crate::application_api::compat::UiSocketWorker::start_for_daemon(
            listener,
            Arc::clone(&runtime),
            Arc::clone(&activate_cb),
        );
        (worker, guard)
    });

    let supervisor = ChildSupervisor::new(
        Arc::clone(&ipc_server),
        data_dir.clone(),
        custom_data_dir.clone(),
    );
    prompt_slot.bind(&ipc_server, &supervisor, custom_data_dir);

    crate::host::notify::install_activate_ui_handler(Arc::clone(&activate_cb));

    if spawn_ui_on_start {
        supervisor.activate_or_spawn_ui();
    } else {
        // 静默后台冷启动完成后立即释放初始化阶段的临时堆碎片与 SQLite 页缓存。
        runtime.trim_idle_memory();
        let _ = crate::host::memory::release_free_memory_to_os("daemon_cold_start_idle");
    }

    if let Some(paths) = initial_mishare_send {
        ipc_server.dispatch_open_mishare_send(paths);
    }

    let open_mishare_cb: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync> = {
        let server = Arc::clone(&ipc_server);
        Arc::new(move |paths| server.dispatch_open_mishare_send(paths))
    };

    event_loop::run(
        Arc::clone(&runtime),
        Arc::clone(&supervisor),
        open_notify,
        quit_notify,
        open_mishare_cb,
    );

    tracing::info!("后台守护进程开始收尾退出");
    supervisor.shutdown_all_children();
    ipc_server.stop();
    runtime.shutdown_daemon_runtime();

    #[cfg(unix)]
    drop(compat_state);
    drop(lock_guard);
}
