use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, BoxShadow, ClipboardItem, Context, CursorStyle, Div, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyBinding, MouseButton, ParentElement, PathPromptOptions,
    Render, ResizeEdge, Stateful, Styled, Window, actions, div, point, prelude::*, px, rgba,
};

pub(crate) use super::assets::{
    avatar_image_sized, bundled_app_icon_path, device_model_image_element,
    device_model_image_sized, file_type_icon_path, resolve_clipboard_item_icon, sidebar_icon_path,
};
use super::backend::{
    AppSnapshot, ClipboardItemView, DaemonClient, HistoryFilter, LoginStepOutcome,
    PassportLoginSession, VerifyChannel, load_saved_login_credentials, save_login_credentials,
};
pub(crate) use super::components::{scroll_to_item, scroll_view};
use super::text_input::{TextInput, TextInputEvent};
use super::theme::{ThemeMode, ThemePalette};
actions!(
    interconnect_workspace,
    [
        FocusSearch,
        RefreshState,
        CancelOrBack,
        SwitchClipboard,
        SwitchMiShare,
        SwitchSettings,
        SwitchDiagnostics,
        SelectPrevItem,
        SelectNextItem,
        CopySelectedItem,
        DeleteSelectedItem,
        QuitWindow,
    ]
);

pub fn bind_workspace_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-f", FocusSearch, None),
        KeyBinding::new("ctrl-r", RefreshState, None),
        KeyBinding::new("escape", CancelOrBack, None),
        KeyBinding::new("ctrl-1", SwitchClipboard, None),
        KeyBinding::new("ctrl-2", SwitchMiShare, None),
        KeyBinding::new("ctrl-3", SwitchSettings, None),
        KeyBinding::new("ctrl-4", SwitchDiagnostics, None),
        KeyBinding::new("up", SelectPrevItem, None),
        KeyBinding::new("down", SelectNextItem, None),
        KeyBinding::new("enter", CopySelectedItem, None),
        KeyBinding::new("delete", DeleteSelectedItem, None),
        KeyBinding::new("ctrl-q", QuitWindow, None),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarNavItem {
    Interconnect,
    Clipboard,
    MiShare,
    Notifications,
}

impl SidebarNavItem {
    pub fn label(self) -> &'static str {
        match self {
            Self::Interconnect => "设备互联",
            Self::Clipboard => "剪贴板",
            Self::MiShare => "小米互传",
            Self::Notifications => "通知流转",
        }
    }

    pub fn icon_filename(self, selected: bool, is_dark: bool) -> &'static str {
        match (self, selected, is_dark) {
            (Self::Interconnect, true, false) => "interconnect.png",
            (Self::Interconnect, true, true) => "interconnect_dark.png",
            (Self::Interconnect, false, false) => "interconnect_muted.png",
            (Self::Interconnect, false, true) => "interconnect_muted_dark.png",
            (Self::Clipboard, true, false) => "clipboard.png",
            (Self::Clipboard, true, true) => "clipboard_dark.png",
            (Self::Clipboard, false, false) => "clipboard_muted.png",
            (Self::Clipboard, false, true) => "clipboard_muted_dark.png",
            (Self::MiShare, true, false) => "mishare.png",
            (Self::MiShare, true, true) => "mishare_dark.png",
            (Self::MiShare, false, false) => "mishare_muted.png",
            (Self::MiShare, false, true) => "mishare_muted_dark.png",
            (Self::Notifications, true, false) => "notifications.png",
            (Self::Notifications, true, true) => "notifications_dark.png",
            (Self::Notifications, false, false) => "notifications_muted.png",
            (Self::Notifications, false, true) => "notifications_muted_dark.png",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainViewMode {
    Clipboard,
    MiShare,
    FindDevice,
    Notifications,
    Settings,
    Diagnostics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlTab {
    Account,
    General,
    Interconnect,
    Notifications,
    About,
}

impl ControlTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::Account => "我的账号",
            Self::General => "通用",
            Self::Interconnect => "设备互联",
            Self::Notifications => "通知",
            Self::About => "关于",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginStage {
    Credentials,
    VerifyPrompt(VerifyChannel),
    EnterCode(VerifyChannel),
}

#[derive(Clone, Debug)]
pub enum InlineSubpage {
    DeviceDetail(String),
    ItemDetail(ClipboardItemView),
    Login,
}


pub struct InterconnectWorkspace {
    pub(super) focus_handle: FocusHandle,
    pub(super) client: DaemonClient,
    pub(super) icon_path: PathBuf,
    pub snapshot: AppSnapshot,
    pub sidebar_nav: SidebarNavItem,
    pub view_mode: MainViewMode,
    pub control_tab: ControlTab,
    pub subpage: Option<InlineSubpage>,
    pub filter: HistoryFilter,
    pub search_open: bool,
    pub search_query: String,
    pub selected_clip_id: Option<i64>,
    pub selected_mishare_device_id: Option<String>,
    pub mishare_sending_target: Option<String>,
    pub ringing_device_id: Option<String>,
    pub theme_mode: ThemeMode,
    pub theme_dropdown_open: bool,
    pub ttl_dropdown_open: bool,
    pub toast_message: Option<String>,
    pub busy_message: Option<String>,
    pub window_scale_factor: f32,
    pub last_window_logged_in: Option<bool>,
    pub remember_password: bool,
    pub resend_cooldown_secs: u32,
    pub login_stage: LoginStage,
    pub login_error: Option<String>,
    pub login_session: Arc<std::sync::Mutex<PassportLoginSession>>,
    pub search_input: Entity<TextInput>,
    pub account_input: Entity<TextInput>,
    pub password_input: Entity<TextInput>,
    pub code_input: Entity<TextInput>,
}

impl InterconnectWorkspace {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let client = DaemonClient::new();
        client.ensure_daemon_running();
        let initial_snapshot = client.fetch_snapshot();
        let selected_mishare_device_id = initial_snapshot.devices.first().map(|d| d.id.clone());
        let selected_clip_id = initial_snapshot.history.first().map(|i| i.id);

        let (saved_acc, saved_pwd, saved_rem) = load_saved_login_credentials();
        let search_input = cx.new(|cx| TextInput::new(cx, "搜索剪贴板内容或来源设备…", false));
        let account_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "手机号 / 邮箱 / 小米 ID", false);
            if !saved_acc.is_empty() {
                input.set_text(saved_acc, cx);
            }
            input
        });
        let password_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "请输入小米账号密码", true);
            if saved_rem && !saved_pwd.is_empty() {
                input.set_text(saved_pwd, cx);
            }
            input
        });
        let code_input = cx.new(|cx| TextInput::new(cx, "请输入 6 位验证码", false));
        cx.subscribe(&search_input, |this, _, event: &TextInputEvent, cx| {
            match event {
                TextInputEvent::Changed(text) | TextInputEvent::Submitted(text) => {
                    this.search_query = text.clone();
                    cx.notify();
                }
            }
        })
        .detach();

        cx.subscribe(&password_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_login_step(cx);
            }
        })
        .detach();

        cx.subscribe(&code_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_login_step(cx);
            }
        })
        .detach();

        let poll_client = client.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(800))
                    .await;
                let client_clone = poll_client.clone();
                let snap = cx
                    .background_executor()
                    .spawn(async move { client_clone.fetch_snapshot() })
                    .await;
                let alive = this
                    .update(cx, |this, cx| {
                        let mut changed = false;
                        if this.selected_mishare_device_id.is_none() {
                            if let Some(first) = snap.devices.first() {
                                this.selected_mishare_device_id = Some(first.id.clone());
                                changed = true;
                            }
                        }
                        if this.selected_clip_id.is_none() {
                            let next_id = snap.history.first().map(|i| i.id);
                            if next_id.is_some() {
                                this.selected_clip_id = next_id;
                                changed = true;
                            }
                        }
                        if !snap.ringfind_active && this.ringing_device_id.is_some() {
                            this.ringing_device_id = None;
                            changed = true;
                        }
                        if this.snapshot != snap {
                            this.snapshot = snap;
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        Self {
            focus_handle: cx.focus_handle(),
            client,
            icon_path: bundled_app_icon_path(),
            snapshot: initial_snapshot,
            sidebar_nav: SidebarNavItem::Clipboard,
            view_mode: MainViewMode::Clipboard,
            control_tab: ControlTab::General,
            subpage: None,
            filter: HistoryFilter::All,
            search_open: false,
            search_query: String::new(),
            selected_clip_id,
            selected_mishare_device_id,
            mishare_sending_target: None,
            ringing_device_id: None,
            theme_mode: ThemeMode::System,
            theme_dropdown_open: false,
            ttl_dropdown_open: false,
            toast_message: None,
            busy_message: None,
            window_scale_factor: 1.3333334,
            last_window_logged_in: None,
            remember_password: saved_rem,
            resend_cooldown_secs: 0,
            login_stage: LoginStage::Credentials,
            login_error: None,
            login_session: Arc::new(std::sync::Mutex::new(PassportLoginSession::new())),
            search_input,
            account_input,
            password_input,
            code_input,
        }
    }

    pub(crate) fn show_toast(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        let text = msg.into();
        self.toast_message = Some(text.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2400))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_message.as_deref() == Some(text.as_str()) {
                    this.toast_message = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_device_ring(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let is_ringing_this = self.snapshot.ringfind_active
            && self.ringing_device_id.as_deref() == Some(device_id.as_str());
        let next_ring = !is_ringing_this;
        self.snapshot.ringfind_active = next_ring;
        self.ringing_device_id = if next_ring {
            Some(device_id.clone())
        } else {
            None
        };
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    if next_ring {
                        let _ = client.start_ringfind(&device_id, &device_name);
                    } else {
                        let _ = client.stop_ringfind(&device_id);
                    }
                    client.fetch_snapshot()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                if !this.snapshot.ringfind_active {
                    this.ringing_device_id = None;
                }
                this.show_toast(
                    if next_ring {
                        format!("已向「{dev_name_toast}」发起响铃查找（再按一次停止）")
                    } else {
                        format!("已停止「{dev_name_toast}」响铃查找")
                    },
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_now(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move { client.fetch_snapshot() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn pick_mishare_save_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择小米互传接收文件保存位置".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(dir) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        let client = this.client.clone();
                        match client.set_mishare_save_dir(&dir) {
                            Ok(()) => {
                                this.snapshot.mishare_save_dir =
                                    dir.to_string_lossy().into_owned();
                                this.show_toast("已更新小米互传保存位置", cx);
                            }
                            Err(e) => {
                                this.show_toast(format!("设置保存目录失败：{e}"), cx);
                            }
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn copy_record(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        self.selected_clip_id = Some(item.id);
        let is_plain_text = !item.is_file() && !item.is_image();
        let text_for_wayland = item.content.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.copy_item(&item) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        if is_plain_text {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                text_for_wayland.clone(),
                            ));
                        }
                        this.show_toast("已复制到本机剪贴板", cx);
                    }
                    Err(e) => this.show_toast(format!("复制失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_favorite(&mut self, id: i64, cx: &mut Context<Self>) {
        for item in &mut self.snapshot.history {
            if item.id == id {
                item.is_favorite = !item.is_favorite;
            }
        }
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    let _ = client.toggle_favorite(id);
                    client.fetch_snapshot()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn delete_record(&mut self, id: i64, cx: &mut Context<Self>) {
        self.snapshot.history.retain(|item| item.id != id);
        if self.selected_clip_id == Some(id) {
            self.selected_clip_id = self.snapshot.history.first().map(|i| i.id);
        }
        if matches!(self.subpage, Some(InlineSubpage::ItemDetail(ref item)) if item.id == id) {
            self.subpage = None;
        }
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    let _ = client.delete_record(id);
                    client.fetch_snapshot()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                this.show_toast("已删除记录", cx);
                cx.notify();
            });
        })
        .detach();
    }
    pub(crate) fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.snapshot.history.retain(|item| item.is_favorite);
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    let _ = client.clear_history();
                    client.fetch_snapshot()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                this.show_toast("已清空非收藏剪贴板历史", cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn pick_and_send_files(&mut self, target_override: Option<String>, cx: &mut Context<Self>) {
        if self.mishare_sending_target.is_some() {
            self.show_toast("当前已有隔空互传任务正在进行，请稍候", cx);
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        let target = target_override.or_else(|| self.selected_mishare_device_id.clone());
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if !paths.is_empty() {
                    let _ = this.update(cx, |this, cx| {
                        this.send_files_to_target(paths, target, cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn send_files_to_target(
        &mut self,
        paths: Vec<PathBuf>,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        if self.mishare_sending_target.is_some() {
            self.show_toast("当前已有隔空互传任务正在进行，请稍候", cx);
            return;
        }
        let target_effective = target
            .or_else(|| self.selected_mishare_device_id.clone())
            .or_else(|| self.snapshot.devices.first().map(|d| d.id.clone()));
        self.mishare_sending_target = target_effective.clone();
        self.busy_message = Some(format!("正在发起 {} 个文件的隔空互传…", paths.len()));
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (sent_res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.send_mishare_files(&paths, target_effective.as_deref());
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.mishare_sending_target = None;
                this.busy_message = None;
                this.snapshot = snap;
                match sent_res {
                    Ok(count) if count > 0 => {
                        this.show_toast(format!("已发起 {count} 个文件的隔空互传"), cx);
                    }
                    _ => {
                        this.show_toast("互传启动失败，请确认目标设备已点亮屏幕并开启小米互传", cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_login_view(&mut self, cx: &mut Context<Self>) {
        self.login_stage = LoginStage::Credentials;
        self.login_error = None;
        let (saved_acc, saved_pwd, saved_rem) = load_saved_login_credentials();
        self.remember_password = saved_rem;
        if !saved_acc.is_empty() {
            self.account_input.update(cx, |i, cx| i.set_text(saved_acc, cx));
        }
        if saved_rem && !saved_pwd.is_empty() {
            self.password_input.update(cx, |i, cx| i.set_text(saved_pwd, cx));
        } else {
            self.password_input.update(cx, |input, cx| input.clear(cx));
        }
        self.code_input.update(cx, |input, cx| input.clear(cx));
        if let Ok(mut session) = self.login_session.lock() {
            *session = PassportLoginSession::new();
        }
        self.subpage = Some(InlineSubpage::Login);
        cx.notify();
    }

    pub(crate) fn submit_login_step(&mut self, cx: &mut Context<Self>) {
        if self.busy_message.is_some() {
            return;
        }
        let stage = self.login_stage.clone();
        let account = self.account_input.read(cx).text();
        let password = self.password_input.read(cx).text();
        let code = self.code_input.read(cx).text();

        if matches!(stage, LoginStage::Credentials)
            && (account.trim().is_empty() || password.is_empty())
        {
            self.login_error = Some("请输入小米账号和密码".to_owned());
            cx.notify();
            return;
        }
        if matches!(stage, LoginStage::EnterCode(_)) && code.trim().is_empty() {
            self.login_error = Some("请输入收到的验证码".to_owned());
            cx.notify();
            return;
        }
        if matches!(stage, LoginStage::Credentials) {
            save_login_credentials(account.trim(), &password, self.remember_password);
        }

        self.login_error = None;
        self.busy_message = Some("正在连接小米账号服务…".to_owned());
        cx.notify();
        let session_arc = self.login_session.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let mut guard = session_arc
                        .lock()
                        .map_err(|_| anyhow::anyhow!("会话锁繁忙"))?;
                    let step = match stage {
                        LoginStage::Credentials => guard.login_blocking(&account, &password)?,
                        LoginStage::VerifyPrompt(_) => guard.send_code_blocking()?,
                        LoginStage::EnterCode(_) => guard.verify_code_blocking(&code)?,
                    };
                    if let LoginStepOutcome::Authenticated(ref cred) = step {
                        client.store_credential(cred)?;
                    }
                    let snap = client.fetch_snapshot();
                    Ok::<(LoginStepOutcome, AppSnapshot, Option<VerifyChannel>), anyhow::Error>((
                        step,
                        snap,
                        guard.channel,
                    ))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy_message = None;
                match outcome {
                    Ok((LoginStepOutcome::Authenticated(_), snap, _)) => {
                        this.snapshot = snap;
                        if !this.remember_password {
                            this.password_input.update(cx, |i, cx| i.clear(cx));
                        }
                        this.code_input.update(cx, |i, cx| i.clear(cx));
                        this.subpage = None;
                        this.show_toast("小米账号已连接并开启同步", cx);
                    }
                    Ok((LoginStepOutcome::NeedsVerification(ch), snap, _)) => {
                        this.snapshot = snap;
                        this.login_stage = LoginStage::EnterCode(ch);
                    }
                    Ok((
                        LoginStepOutcome::CodeSent {
                            cooldown_secs,
                            rate_limited,
                        },
                        snap,
                        ch,
                    )) => {
                        this.snapshot = snap;
                        this.login_stage =
                            LoginStage::EnterCode(ch.unwrap_or(VerifyChannel::Sms));
                        this.start_resend_countdown(cooldown_secs, cx);
                        if rate_limited {
                            this.login_error = Some(format!(
                                "验证码刚已发送，请直接输入手机收到的验证码；或等待 {cooldown_secs} 秒后点击「重新发送」"
                            ));
                        } else {
                            this.show_toast("验证码已发送，请查收", cx);
                        }
                    }
                    Err(err) => {
                        this.login_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_resend_countdown(&mut self, secs: u32, cx: &mut Context<Self>) {
        let already_ticking = self.resend_cooldown_secs > 0;
        self.resend_cooldown_secs = secs.max(1);
        cx.notify();
        if already_ticking {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.resend_cooldown_secs > 0 {
                            this.resend_cooldown_secs -= 1;
                            cx.notify();
                            this.resend_cooldown_secs > 0
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn resend_verification_code(&mut self, cx: &mut Context<Self>) {
        if self.busy_message.is_some() || self.resend_cooldown_secs > 0 {
            return;
        }
        let account = self.account_input.read(cx).text();
        let password = self.password_input.read(cx).text();
        self.login_error = None;
        self.busy_message = Some("正在重新发送验证码…".to_owned());
        cx.notify();

        let session_arc = self.login_session.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let mut guard = session_arc
                        .lock()
                        .map_err(|_| anyhow::anyhow!("会话锁繁忙"))?;
                    match guard.send_code_blocking() {
                        Ok(step) => Ok::<LoginStepOutcome, anyhow::Error>(step),
                        Err(first_err) => {
                            if !account.trim().is_empty() && !password.is_empty() {
                                guard.login_blocking(&account, &password)
                            } else {
                                Err(first_err)
                            }
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy_message = None;
                match res {
                    Ok(LoginStepOutcome::CodeSent {
                        cooldown_secs,
                        rate_limited,
                    }) => {
                        this.start_resend_countdown(cooldown_secs, cx);
                        if rate_limited {
                            this.login_error = Some(format!(
                                "发送过于频繁，请直接输入已收到的验证码，或等待 {cooldown_secs} 秒后再试"
                            ));
                        } else {
                            this.code_input.update(cx, |i, cx| i.clear(cx));
                            this.show_toast("验证码已重新发送，请查收", cx);
                        }
                    }
                    Ok(_) => {
                        this.start_resend_countdown(60, cx);
                        this.show_toast("验证码已重新发送，请查收", cx);
                    }
                    Err(e) => {
                        this.login_error = Some(format!("重新发送失败：{e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(crate) fn filtered_history(&self) -> Vec<ClipboardItemView> {
        self.snapshot
            .history
            .iter()
            .filter(|item| item.matches_filter(self.filter, &self.search_query))
            .cloned()
            .collect()
    }

    pub(crate) fn current_view_title(&self) -> String {
        if let Some(ref sub) = self.subpage {
            return match sub {
                InlineSubpage::DeviceDetail(id) => self
                    .snapshot
                    .devices
                    .iter()
                    .find(|d| &d.id == id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "设备信息".to_owned()),
                InlineSubpage::ItemDetail(_) => "记录详情".to_owned(),
                InlineSubpage::Login => "连接小米账号".to_owned(),
            };
        }
        self.sidebar_nav.label().to_owned()
    }
    pub(crate) fn close_control_modal(&mut self, cx: &mut Context<Self>) {
        self.view_mode = match self.sidebar_nav {
            SidebarNavItem::Interconnect => MainViewMode::FindDevice,
            SidebarNavItem::Clipboard => MainViewMode::Clipboard,
            SidebarNavItem::MiShare => MainViewMode::MiShare,
            SidebarNavItem::Notifications => MainViewMode::Notifications,
        };
        cx.notify();
    }
    pub(crate) fn select_sidebar_item(&mut self, item: SidebarNavItem, cx: &mut Context<Self>) {
        self.subpage = None;
        self.sidebar_nav = item;
        match item {
            SidebarNavItem::Interconnect => {
                self.view_mode = MainViewMode::FindDevice;
            }
            SidebarNavItem::Clipboard => {
                self.filter = HistoryFilter::All;
                self.view_mode = MainViewMode::Clipboard;
            }
            SidebarNavItem::MiShare => {
                self.view_mode = MainViewMode::MiShare;
            }
            SidebarNavItem::Notifications => {
                self.view_mode = MainViewMode::Notifications;
            }
        }
        cx.notify();
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.subpage = None;
        self.sidebar_nav = SidebarNavItem::Clipboard;
        self.view_mode = MainViewMode::Clipboard;
        self.search_open = true;
        let handle = self.search_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn on_refresh_state(&mut self, _: &RefreshState, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh_now(cx);
        self.show_toast("已刷新状态", cx);
    }

    fn on_cancel_or_back(&mut self, _: &CancelOrBack, window: &mut Window, cx: &mut Context<Self>) {
        if self.subpage.is_some() {
            self.subpage = None;
            cx.notify();
            return;
        }
        if matches!(
            self.view_mode,
            MainViewMode::Settings | MainViewMode::Diagnostics
        ) {
            self.view_mode = match self.sidebar_nav {
                SidebarNavItem::Interconnect => MainViewMode::FindDevice,
                SidebarNavItem::Clipboard => MainViewMode::Clipboard,
                SidebarNavItem::MiShare => MainViewMode::MiShare,
                SidebarNavItem::Notifications => MainViewMode::Notifications,
            };
            cx.notify();
            return;
        }
        if !self.search_query.is_empty() || self.search_open {
            self.search_query.clear();
            self.search_open = false;
            self.search_input.update(cx, |input, cx| input.clear(cx));
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn on_switch_clipboard(&mut self, _: &SwitchClipboard, _: &mut Window, cx: &mut Context<Self>) {
        self.select_sidebar_item(SidebarNavItem::Clipboard, cx);
    }

    fn on_switch_mishare(&mut self, _: &SwitchMiShare, _: &mut Window, cx: &mut Context<Self>) {
        self.select_sidebar_item(SidebarNavItem::MiShare, cx);
    }

    fn on_switch_settings(&mut self, _: &SwitchSettings, _: &mut Window, cx: &mut Context<Self>) {
        self.subpage = None;
        self.control_tab = ControlTab::General;
        self.view_mode = MainViewMode::Settings;
        cx.notify();
    }

    fn on_switch_diagnostics(
        &mut self,
        _: &SwitchDiagnostics,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.subpage = None;
        self.control_tab = ControlTab::About;
        self.view_mode = MainViewMode::Settings;
        cx.notify();
    }

    fn on_quit_window(&mut self, _: &QuitWindow, window: &mut Window, cx: &mut Context<Self>) {
        window.remove_window();
        cx.quit();
    }
    fn on_select_prev_item(&mut self, _: &SelectPrevItem, _: &mut Window, cx: &mut Context<Self>) {
        if self.subpage.is_some() || self.view_mode != MainViewMode::Clipboard {
            return;
        }
        let items = self.filtered_history();
        if items.is_empty() {
            return;
        }
        let cur_idx = items
            .iter()
            .position(|i| Some(i.id) == self.selected_clip_id)
            .unwrap_or(0);
        let next_idx = cur_idx.saturating_sub(1);
        self.selected_clip_id = Some(items[next_idx].id);
        scroll_to_item("clipboard-resources-list", next_idx);
        cx.notify();
    }

    fn on_select_next_item(&mut self, _: &SelectNextItem, _: &mut Window, cx: &mut Context<Self>) {
        if self.subpage.is_some() || self.view_mode != MainViewMode::Clipboard {
            return;
        }
        let items = self.filtered_history();
        if items.is_empty() {
            return;
        }
        let cur_idx = items
            .iter()
            .position(|i| Some(i.id) == self.selected_clip_id)
            .unwrap_or(0);
        let next_idx = (cur_idx + 1).min(items.len() - 1);
        self.selected_clip_id = Some(items[next_idx].id);
        scroll_to_item("clipboard-resources-list", next_idx);
        cx.notify();
    }

    fn on_copy_selected_item(
        &mut self,
        _: &CopySelectedItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.subpage.is_some() || self.view_mode != MainViewMode::Clipboard {
            return;
        }
        if self.search_input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let items = self.filtered_history();
        if let Some(sel) = items
            .iter()
            .find(|i| Some(i.id) == self.selected_clip_id)
            .or_else(|| items.first())
            .cloned()
        {
            self.copy_record(sel, cx);
        }
    }

    fn on_delete_selected_item(
        &mut self,
        _: &DeleteSelectedItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.subpage.is_some() || self.view_mode != MainViewMode::Clipboard {
            return;
        }
        if self.search_input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let items = self.filtered_history();
        if let Some(sel) = items
            .iter()
            .find(|i| Some(i.id) == self.selected_clip_id)
            .cloned()
        {
            self.delete_record(sel.id, cx);
        }
    }
}


impl Focusable for InterconnectWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl InterconnectWorkspace {

    /// 8-direction invisible edge & corner resize handles for CSD (`WindowDecorations::Client`).
    fn render_window_resize_handles() -> [Stateful<Div>; 8] {
        let edge_strip = |id: &'static str,
                          edge: ResizeEdge,
                          cursor: CursorStyle,
                          builder: fn(Stateful<Div>) -> Stateful<Div>| {
            builder(
                div()
                    .id(id)
                    .absolute()
                    .cursor(cursor)
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(edge);
                    }),
            )
        };
        [
            edge_strip(
                "resize-edge-top",
                ResizeEdge::Top,
                CursorStyle::ResizeUpDown,
                |d| d.top_0().left(px(10.0)).right(px(10.0)).h(px(5.0)),
            ),
            edge_strip(
                "resize-edge-bottom",
                ResizeEdge::Bottom,
                CursorStyle::ResizeUpDown,
                |d| d.bottom_0().left(px(10.0)).right(px(10.0)).h(px(5.0)),
            ),
            edge_strip(
                "resize-edge-left",
                ResizeEdge::Left,
                CursorStyle::ResizeLeftRight,
                |d| d.left_0().top(px(10.0)).bottom(px(10.0)).w(px(5.0)),
            ),
            edge_strip(
                "resize-edge-right",
                ResizeEdge::Right,
                CursorStyle::ResizeLeftRight,
                |d| d.right_0().top(px(10.0)).bottom(px(10.0)).w(px(5.0)),
            ),
            edge_strip(
                "resize-corner-tl",
                ResizeEdge::TopLeft,
                CursorStyle::ResizeUpLeftDownRight,
                |d| d.top_0().left_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-tr",
                ResizeEdge::TopRight,
                CursorStyle::ResizeUpRightDownLeft,
                |d| d.top_0().right_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-bl",
                ResizeEdge::BottomLeft,
                CursorStyle::ResizeUpRightDownLeft,
                |d| d.bottom_0().left_0().w(px(10.0)).h(px(10.0)),
            ),
            edge_strip(
                "resize-corner-br",
                ResizeEdge::BottomRight,
                CursorStyle::ResizeUpLeftDownRight,
                |d| d.bottom_0().right_0().w(px(10.0)).h(px(10.0)),
            ),
        ]
    }
}
impl Render for InterconnectWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_scale_factor = window.scale_factor();
        let palette = ThemePalette::resolve(self.theme_mode, window.appearance());

        let cur_bounds = window.bounds();
        let undersized_logged_in =
            self.snapshot.logged_in && cur_bounds.size.width < px(600.0);
        if self.last_window_logged_in != Some(self.snapshot.logged_in) || undersized_logged_in {
            let prev = self.last_window_logged_in.replace(self.snapshot.logged_in);
            if prev.is_some() || undersized_logged_in {
                let logged_in = self.snapshot.logged_in;
                self.subpage = None;
                if !logged_in {
                    self.view_mode = MainViewMode::Clipboard;
                }
                let entity = cx.entity().clone();
                window.remove_window();
                cx.defer(move |cx| {
                    super::reopen_centered_workspace_window(entity, logged_in, cur_bounds, cx);
                });
            }
        }

        if !self.snapshot.logged_in {
            return div()
                .id("window-root")
                .track_focus(&self.focus_handle(cx))
                .on_action(cx.listener(Self::on_quit_window))
                .cursor(CursorStyle::Arrow)
                .relative()
                .size_full()
                .bg(palette.bg_canvas)
                .border_1()
                .border_color(palette.border)
                .overflow_hidden()
                .child(self.render_login_subpage(palette, cx));
        }

        let control_open = matches!(
            self.view_mode,
            MainViewMode::Settings | MainViewMode::Diagnostics
        );

        let active_body = if let Some(ref sub) = self.subpage {
            match sub {
                InlineSubpage::DeviceDetail(dev_id) => self
                    .render_device_detail_subpage(dev_id, palette, cx)
                    .into_any_element(),
                InlineSubpage::ItemDetail(item) => self
                    .render_item_detail_subpage(item, palette, cx)
                    .into_any_element(),
                InlineSubpage::Login => self.render_login_subpage(palette, cx).into_any_element(),
            }
        } else {
            match self.view_mode {
                MainViewMode::MiShare => self
                    .render_mishare_view(palette, cx)
                    .into_any_element(),
                MainViewMode::FindDevice => self
                    .render_find_device_view(palette, cx)
                    .into_any_element(),
                MainViewMode::Notifications => self
                    .render_notifications_view(palette, cx)
                    .into_any_element(),
                _ => self
                    .render_clipboard_view(palette, cx)
                    .into_any_element(),
            }
        };
        div()
            .id("window-root")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_refresh_state))
            .on_action(cx.listener(Self::on_cancel_or_back))
            .on_action(cx.listener(Self::on_switch_clipboard))
            .on_action(cx.listener(Self::on_switch_mishare))
            .on_action(cx.listener(Self::on_switch_settings))
            .on_action(cx.listener(Self::on_switch_diagnostics))
            .on_action(cx.listener(Self::on_select_prev_item))
            .on_action(cx.listener(Self::on_select_next_item))
            .on_action(cx.listener(Self::on_copy_selected_item))
            .on_action(cx.listener(Self::on_delete_selected_item))
            .on_action(cx.listener(Self::on_quit_window))
            .cursor(CursorStyle::Arrow)
            .relative()
            .size_full()
            .bg(palette.bg_canvas)
            .border_1()
            .border_color(palette.border)
            .overflow_hidden()
            .flex()
            .flex_row()
            // Left Full-Height Sidebar Pane (with its own top header bar)
            .child(self.render_sidebar_pane(palette, cx))
            // Right Full-Height Main View Pane (with its own top header bar + table/content + bottom action bar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .flex()
                    .flex_col()
                    .child(self.render_right_header_bar(palette, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(active_body),
                    ),
            )
            // Xiaomi HyperOS Control Center Sheet (`[Image #1]`) when Settings / Control is open
            .when(control_open && self.subpage.is_none(), |el| {
                el.child(self.render_control_center_overlay(palette, cx))
            })
            // Global Floating Toast Capsule
            .when_some(
                self.toast_message
                    .clone()
                    .or_else(|| self.busy_message.clone()),
                |el, msg| {
                    el.child(
                        div()
                            .absolute()
                            .bottom(px(22.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .px_4()
                                    .py_2()
                                    .rounded_full()
                                    .bg(rgba(0x1D1D20E6))
                                    .shadow(vec![BoxShadow {
                                        color: rgba(0x00000033).into(),
                                        blur_radius: px(14.0),
                                        spread_radius: px(0.0),
                                        offset: point(px(0.0), px(4.0)),
                                        inset: false,
                                    }])
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white())
                                    .child(msg),
                            ),
                    )
                },
            )
            // 8-direction CSD Window Resize Handles
            .children(Self::render_window_resize_handles())
    }
}
