//! 原生回调只发信号，窗口和托盘图标都由唯一的 GPUI 前台任务操作。

use super::{
    hide_active_workspace_window, open_mishare_confirm_window_in_app,
    reopen_active_workspace_window, show_hidden_workspace_window, tray::AppTrayManager,
    ACTIVE_WORKSPACE_WINDOW,
};
use crate::application_api::{AppClient, ReceivePrompt, ReceivePromptHandler};
use gpui::App;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};

pub(super) static OPEN: Notify = Notify::const_new();
pub(super) static QUIT: Notify = Notify::const_new();

/// 提示不能合并。窗口初始化期间到达的请求按序排队，退出时关闭接收端并释放待决应答。
pub(super) fn prompt_channel() -> (ReceivePromptHandler, mpsc::UnboundedReceiver<ReceivePrompt>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let handler = std::sync::Arc::new(move |request| {
        let _ = sender.send(request);
    });
    (handler, receiver)
}

const WINDOW_DELAY: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowAction {
    Hide,
    Raise(u8),
}

#[derive(Default)]
struct WindowTimer(Option<(Instant, WindowAction)>);

impl WindowTimer {
    fn new(hidden: bool, now: Instant) -> Self {
        // 在首帧映射之前隐藏可能被平台撤销。
        Self(hidden.then_some((now + WINDOW_DELAY, WindowAction::Hide)))
    }

    fn activate(&mut self, now: Instant, retry: bool) {
        // 显式激活优先于启动隐藏。Windows 首次抬窗后再尝试五次。
        self.0 = retry.then_some((now + WINDOW_DELAY, WindowAction::Raise(5)));
    }

    fn next_deadline(&self, flash: Option<Instant>) -> Option<Instant> {
        self.0.map(|(due, _)| due).into_iter().chain(flash).min()
    }

    fn due(&mut self, now: Instant) -> Option<WindowAction> {
        let (deadline, action) = self.0?;
        if now < deadline {
            return None;
        }
        self.0 = match action {
            WindowAction::Raise(n) if n > 1 => {
                Some((now + WINDOW_DELAY, WindowAction::Raise(n - 1)))
            }
            _ => None,
        };
        Some(action)
    }
}

pub(super) fn start(
    client: AppClient,
    mut prompts: mpsc::UnboundedReceiver<ReceivePrompt>,
    hidden: bool,
    #[cfg(unix)] ui_socket: crate::application_api::compat::UiSocketWorker,
    cx: &mut App,
) {
    let mut tasks: Vec<gpui::Task<()>> = Vec::new();
    #[cfg(target_os = "linux")]
    tasks.push(cx.spawn(async move |cx| loop {
        cx.background_executor()
            .timer(Duration::from_secs(15))
            .await;
        super::trim_process_heap();
    }));

    let mut tray = AppTrayManager::init()
        .inspect_err(|error| tracing::warn!(%error, "无法创建系统托盘"))
        .ok();
    let mut window = WindowTimer::new(hidden, Instant::now());
    tasks.push(cx.spawn(async move |cx| {
        let system = client.system();
        loop {
            let deadline = window.next_deadline(tray.as_ref().and_then(AppTrayManager::next_change));
            let activated = tokio::select! {
                _ = QUIT.notified() => {
                    cx.update(|cx| cx.quit());
                    return;
                }
                _ = OPEN.notified() => true,
                _ = async {
                    #[cfg(unix)]
                    ui_socket.activation().await;
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => true,
                Some(req) = prompts.recv() => {
                    cx.update(|cx| open_prompt(req, &client, cx));
                    false
                }
                change = system.next_tray_flash(), if tray.is_some() => {
                    if let Some(tray) = tray.as_mut() {
                        match change {
                            Some(true) => tray.trigger_flash(),
                            None => tray.cancel_flash(),
                            Some(false) => {}
                        }
                    }
                    false
                }
                _ = async {
                    if let Some(due) = deadline {
                        cx.background_executor().timer(due.saturating_duration_since(Instant::now())).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => false,
            };
            let now = Instant::now();
            if activated {
                window.activate(now, cfg!(target_os = "windows"));
                cx.update(activate_workspace);
            }
            match window.due(now) {
                Some(WindowAction::Hide) => {
                    cx.update(|cx| {
                        let handle = ACTIVE_WORKSPACE_WINDOW.lock().ok().and_then(|slot| *slot);
                        if let Some(handle) = handle {
                            let _ = handle.update(cx, |_, window, _| hide_active_workspace_window(window));
                        }
                    });
                }
                Some(WindowAction::Raise(_)) => show_hidden_workspace_window(),
                None => {}
            }
            if let Some(tray) = tray.as_mut() {
                tray.tick_flash(now);
            }
        }
    }));
    // 设置页和快捷键也能退出。取消常驻等待，避免静态通知继续持有前台任务。
    cx.on_app_quit(move |_| {
        tasks.clear();
        std::future::ready(())
    })
    .detach();
}

fn activate_workspace(cx: &mut App) {
    cx.activate(true);
    show_hidden_workspace_window();
    let handle = ACTIVE_WORKSPACE_WINDOW.lock().ok().and_then(|slot| *slot);
    let restored = handle.is_some_and(|handle| {
        handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    });
    if !restored {
        reopen_active_workspace_window(cx);
    }
}

fn open_prompt(req: ReceivePrompt, client: &AppClient, cx: &mut App) {
    let auto_accept = req.reply.is_none();
    open_mishare_confirm_window_in_app(
        req.file_name,
        req.file_size,
        req.sender_name,
        None,
        req.reply,
        true,
        auto_accept,
        Some(client.clone()),
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_prompts_are_delivered_in_order_and_isolated_by_instance() {
        let (enqueue, mut prompts) = prompt_channel();
        let request = |name: &str| ReceivePrompt {
            file_name: name.into(),
            file_size: 1,
            sender_name: "示例设备".into(),
            reply: None,
        };
        enqueue(request("a.txt"));
        enqueue(request("b.txt"));
        assert_eq!(prompts.try_recv().unwrap().file_name, "a.txt");
        assert_eq!(prompts.try_recv().unwrap().file_name, "b.txt");
        drop(prompts);
        let (next, mut current) = prompt_channel();
        enqueue(request("old.txt"));
        next(request("new.txt"));
        drop(next);
        assert_eq!(current.recv().await.unwrap().file_name, "new.txt");
        assert!(current.recv().await.is_none());
    }

    #[test]
    fn idle_desktop_has_no_tray_deadline_and_window_retries_are_bounded() {
        let start = Instant::now();
        let mut timer = WindowTimer::new(false, start);
        assert_eq!(timer.next_deadline(None), None);
        let flash = start + Duration::from_millis(240);
        assert_eq!(timer.next_deadline(Some(flash)), Some(flash));
        timer.activate(start, true);
        for attempt in 1..=5 {
            let deadline = start + WINDOW_DELAY * attempt;
            assert_eq!(timer.next_deadline(Some(flash)), Some(deadline.min(flash)));
            assert_eq!(timer.due(deadline - Duration::from_millis(1)), None);
            assert_eq!(
                timer.due(deadline),
                Some(WindowAction::Raise(6 - attempt as u8))
            );
        }
        assert_eq!(timer.next_deadline(None), None);
    }

    #[test]
    fn activating_during_startup_cancels_pending_hide() {
        let start = Instant::now();
        let mut timer = WindowTimer::new(true, start);
        assert_eq!(timer.due(start), None);
        assert_eq!(timer.due(start + WINDOW_DELAY), Some(WindowAction::Hide));
        assert_eq!(timer.next_deadline(None), None);
        for retry in [true, false] {
            let mut timer = WindowTimer::new(true, start);
            timer.activate(start, retry);
            assert_ne!(timer.due(start + WINDOW_DELAY), Some(WindowAction::Hide));
        }
    }
}
