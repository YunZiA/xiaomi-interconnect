//! `--ui` 子进程生命周期事件监听：响应后台激活、优雅退出与 IPC 断连防孤儿退出。

use std::path::PathBuf;

use super::ACTIVE_WORKSPACE_WINDOW;
use crate::application_api::AppClient;
use gpui::App;

/// 在 GPUI 前台任务中监听守护进程推送的激活、访达互传请求、退出与断连信号。
pub(super) fn start_ui_events(client: AppClient, cx: &mut App) {
    let Some(ipc) = client.ipc_client().cloned() else {
        return;
    };
    let task = cx.spawn(async move |cx| {
        loop {
            tokio::select! {
                _ = ipc.wait_activate_window() => {
                    let _ = cx.update(activate_workspace);
                }
                paths = ipc.wait_open_mishare_send() => {
                    let _ = cx.update(|cx| open_mishare_send(paths, cx));
                }
                _ = ipc.wait_shutdown() => {
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }
                _ = ipc.wait_disconnected() => {
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }
            }
        }
    });
    let mut tasks = vec![task];
    cx.on_app_quit(move |_cx| {
        tasks.clear();
        std::future::ready(())
    })
    .detach();
}

/// 置前激活当前主工作台窗口。
pub(super) fn activate_workspace(cx: &mut App) {
    super::activate_gpui_window_role(super::MacosGpuiWindowRole::MainWorkspace, cx);
    let handle = ACTIVE_WORKSPACE_WINDOW.lock().ok().and_then(|slot| *slot);
    if let Some(handle) = handle {
        let _ = handle.update(cx, |workspace, window, cx| {
            window.activate_window();
            workspace.on_window_shown(cx);
        });
    }
}

/// 置前激活主工作台并进入互传页暂存访达传入的待发送文件。
pub(super) fn open_mishare_send(paths: Vec<PathBuf>, cx: &mut App) {
    super::activate_gpui_window_role(super::MacosGpuiWindowRole::MainWorkspace, cx);
    let handle = ACTIVE_WORKSPACE_WINDOW.lock().ok().and_then(|slot| *slot);
    if let Some(handle) = handle {
        let _ = handle.update(cx, |workspace, window, cx| {
            window.activate_window();
            workspace.on_window_shown(cx);
            workspace.open_mishare_send(paths, cx);
        });
    }
}
