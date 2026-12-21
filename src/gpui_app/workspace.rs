//! 主工作台视图状态机、导航路由与模态弹窗调度。
//! 修改视图路由、弹窗或列表卡片布局前须遵守 `docs/ui_architecture_and_modal_invariants.md`。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, BoxShadow, ClipboardItem, Context, CursorStyle, Div, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyBinding, MouseButton, ParentElement, PathPromptOptions,
    Render, ResizeEdge, SharedString, Stateful, Styled, Window, actions, div, point, prelude::*,
    px, rgba,
};

pub(crate) use super::assets::{
    app_icon, avatar_image_sized, device_model_image_element, device_model_image_sized,
    resolve_clipboard_item_icon, sidebar_icon,
};
use super::backend::{
    AppSnapshot, ClipboardItemView, CloudSnapshot, DaemonClient, HistoryFilter, LoginStepOutcome,
    PassportLoginSession, VerifyChannel, load_cached_cloud_snapshot, load_saved_login_credentials,
    save_login_credentials,
};
use super::components::{FocusScopeExt, reset_scroll};
pub(crate) use super::components::{scroll_view, virtual_scroll_list};
use super::text_input::{TextInput, TextInputEvent};
use super::theme::{ThemeMode, ThemePalette};

actions!(
    interconnect_workspace,
    [
        FocusSearch,
        RefreshState,
        CancelOrBack,
        SaveNote,
        HideWindow,
        LightboxPrev,
        LightboxNext,
        SwitchNav1,
        SwitchNav2,
        SwitchNav3,
        SwitchNav4,
        SwitchNav5,
        SwitchNav6,
        SwitchNav7,
        SwitchNav8,
        SwitchNav9,
        SwitchSettings,
        SwitchDiagnostics,
        QuitWindow,
    ]
);

pub fn bind_workspace_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-f", FocusSearch, None),
        KeyBinding::new("ctrl-r", RefreshState, None),
        KeyBinding::new("escape", CancelOrBack, None),
        KeyBinding::new("ctrl-s", SaveNote, None),
        KeyBinding::new("ctrl-w", HideWindow, None),
        KeyBinding::new("left", LightboxPrev, Some("GalleryLightbox")),
        KeyBinding::new("right", LightboxNext, Some("GalleryLightbox")),
        KeyBinding::new("ctrl-1", SwitchNav1, None),
        KeyBinding::new("ctrl-2", SwitchNav2, None),
        KeyBinding::new("ctrl-3", SwitchNav3, None),
        KeyBinding::new("ctrl-4", SwitchNav4, None),
        KeyBinding::new("ctrl-5", SwitchNav5, None),
        KeyBinding::new("ctrl-6", SwitchNav6, None),
        KeyBinding::new("ctrl-7", SwitchNav7, None),
        KeyBinding::new("ctrl-8", SwitchNav8, None),
        KeyBinding::new("ctrl-9", SwitchNav9, None),
        KeyBinding::new("ctrl-,", SwitchSettings, None),
        KeyBinding::new("ctrl-shift-d", SwitchDiagnostics, None),
        KeyBinding::new("ctrl-q", QuitWindow, None),
    ]);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudGalleryTab {
    #[default]
    Photos,
    Albums,
    Videos,
    Trash,
    Transfers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarNavItem {
    FindDevice,
    Clipboard,
    MiShare,
    Notifications,
    RemoteFiles,
    CloudNotes,
    CloudTodos,
    CloudGallery,
    CloudFind,
}

impl SidebarNavItem {
    pub fn label(self) -> &'static str {
        match self {
            Self::FindDevice => "设备互联",
            Self::Clipboard => "剪贴板",
            Self::MiShare => "小米互传",
            Self::Notifications => "通知流转",
            Self::RemoteFiles => "文件管理",
            Self::CloudNotes => "笔记",
            Self::CloudTodos => "待办",
            Self::CloudGallery => "相册",
            Self::CloudFind => "查找设备",
        }
    }

    pub fn is_cloud(self) -> bool {
        matches!(
            self,
            Self::CloudNotes | Self::CloudTodos | Self::CloudGallery | Self::CloudFind
        )
    }

    /// 对缺少深色态 PNG 资源的「文件管理」导航项返回随主题着色的单色矢量 SVG；云服务等其余导航项保留原有 PNG 图标。
    pub fn svg_icon_path(self) -> Option<&'static str> {
        match self {
            Self::RemoteFiles => Some("icons/nav_files.svg"),
            Self::FindDevice
            | Self::Clipboard
            | Self::MiShare
            | Self::Notifications
            | Self::CloudNotes
            | Self::CloudTodos
            | Self::CloudGallery
            | Self::CloudFind => None,
        }
    }

    pub fn icon_filename(self, selected: bool, is_dark: bool) -> &'static str {
        match (self, selected, is_dark) {
            (Self::FindDevice, true, false) => "interconnect.png",
            (Self::FindDevice, true, true) => "interconnect_dark.png",
            (Self::FindDevice, false, false) => "interconnect_muted.png",
            (Self::FindDevice, false, true) => "interconnect_muted_dark.png",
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
            (Self::RemoteFiles, true, _) => "my_files_active.png",
            (Self::RemoteFiles, false, _) => "my_files.png",
            (Self::CloudNotes, _, _) => "notes.png",
            (Self::CloudTodos, true, _) => "scheduled_active.png",
            (Self::CloudTodos, false, _) => "scheduled.png",
            (Self::CloudGallery, _, _) => "photos.png",
            (Self::CloudFind, _, _) => "find_device.png",
        }
    }

    pub fn main_view_mode(self) -> MainViewMode {
        match self {
            Self::FindDevice => MainViewMode::FindDevice,
            Self::Clipboard => MainViewMode::Clipboard,
            Self::MiShare => MainViewMode::MiShare,
            Self::Notifications => MainViewMode::Notifications,
            Self::RemoteFiles => MainViewMode::RemoteFiles,
            Self::CloudNotes => MainViewMode::CloudNotes,
            Self::CloudTodos => MainViewMode::CloudTodos,
            Self::CloudGallery => MainViewMode::CloudGallery,
            Self::CloudFind => MainViewMode::CloudFind,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainViewMode {
    Clipboard,
    MiShare,
    FindDevice,
    Notifications,
    RemoteFiles,
    CloudNotes,
    CloudTodos,
    CloudGallery,
    CloudFind,
    Settings,
}

pub(crate) fn resolve_effective_view_mode(
    view_mode: MainViewMode,
    sidebar_nav: SidebarNavItem,
) -> MainViewMode {
    match view_mode {
        MainViewMode::Settings => sidebar_nav.main_view_mode(),
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlTab {
    Account,
    General,
    Interconnect,
    Notifications,
    Diagnostics,
    About,
}

impl ControlTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::Account => "我的账号",
            Self::General => "通用",
            Self::Interconnect => "设备互联",
            Self::Notifications => "通知",
            Self::Diagnostics => "诊断",
            Self::About => "关于",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginStage {
    Credentials,
    EnterCode(VerifyChannel),
}

#[derive(Clone, Debug)]
pub enum InlineSubpage {
    DeviceDetail(String),
    ItemDetail(ClipboardItemView),
    Login,
}

pub struct InterconnectWorkspace {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) client: DaemonClient,
    pub(crate) icon_path: SharedString,
    pub snapshot: AppSnapshot,
    pub sidebar_nav: SidebarNavItem,
    pub view_mode: MainViewMode,
    pub control_tab: ControlTab,
    pub subpage: Option<InlineSubpage>,
    pub filter: HistoryFilter,
    pub search_open: bool,
    pub search_query: String,
    /// 剪贴板列表是否按时间升序排列（默认 `false` 即最新记录在前）。
    pub clipboard_sort_asc: bool,
    pub selected_mishare_device_id: Option<String>,
    pub mishare_sending_target: Option<String>,
    pub ringing_device_id: Option<String>,
    pub(crate) last_ringfind_status_event_id: u64,
    /// 当前前端已发起投屏的设备 ID 集合（支持多台设备同时投屏）。
    pub mirroring_device_ids: std::collections::HashSet<String>,
    pub hotspot_target_device_id: Option<String>,
    pub recent_apps_loading: bool,
    pub theme_mode: ThemeMode,
    pub theme_dropdown_open: bool,
    pub ttl_dropdown_open: bool,
    pub toast_message: Option<String>,
    pub busy_message: Option<String>,
    /// 破坏性操作二次确认令牌（再次点击同一按钮时真正执行，按 Esc 或切换视图自动清除）。
    pub confirm_token: Option<String>,
    pub window_scale_factor: f32,
    pub window_width: f32,
    pub last_window_logged_in: Option<bool>,
    pub remember_password: bool,
    pub resend_cooldown_secs: u32,
    pub login_stage: LoginStage,
    pub login_error: Option<String>,
    pub login_session: Arc<std::sync::Mutex<PassportLoginSession>>,
    pub search_input: Entity<TextInput>,
    pub notification_search_input: Entity<TextInput>,
    pub item_detail_text_input: Entity<TextInput>,
    pub account_input: Entity<TextInput>,
    pub password_input: Entity<TextInput>,
    pub code_input: Entity<TextInput>,
    pub(crate) device_name_input: Entity<TextInput>,
    pub(crate) device_name_saving: bool,
    /// 「刷新状态」按钮防连点；强制刷新请求在后台执行期间为 true。
    pub(crate) device_refresh_in_flight: bool,
    pub cloud_snapshot: CloudSnapshot,
    pub cloud_syncing: bool,
    pub cloud_error: Option<String>,
    pub selected_note_folder_id: Option<String>,
    pub selected_note_id: Option<String>,
    pub note_title_input: Entity<TextInput>,
    pub note_body_input: Entity<TextInput>,
    pub note_folder_input: Entity<TextInput>,
    pub note_saving: bool,
    pub note_dirty: bool,
    pub(crate) suppress_note_dirty: bool,
    pub todo_filter_done: Option<bool>,
    pub todo_search_input: Entity<TextInput>,
    pub todo_new_input: Entity<TextInput>,
    pub todo_edit_input: Entity<TextInput>,
    pub selected_album_id: Option<String>,
    pub album_new_input: Entity<TextInput>,
    pub gallery_busy_id: Option<String>,
    pub gallery_subtab: CloudGalleryTab,
    pub lightbox_media_id: Option<String>,
    pub note_trash_mode: bool,
    pub todo_completed_expanded: bool,
    pub selected_todo_id: Option<String>,
    pub selected_cloud_find_fid: Option<String>,
    pub note_scope_menu_open: bool,
    pub gallery_scope_menu_open: bool,
    pub show_old_notes_notice: bool,
    pub note_sort_by_create: bool,
    pub note_search_input: Entity<TextInput>,
    pub lightbox_info_open: bool,
    pub transfer_subtab: u8,
    pub remote_file_device_id: Option<String>,
    pub remote_file_current_path: String,
    pub remote_file_category: Option<crate::services::remote_file::RemoteFileCategory>,
    pub remote_file_states: Vec<crate::services::remote_file::RemoteDeviceFileState>,
    pub remote_file_entries: Vec<crate::services::remote_file::RemoteFileEntry>,
    pub remote_file_loading: bool,
    pub remote_file_mkdir_open: bool,
    pub remote_file_device_menu_open: bool,
    pub remote_file_mkdir_input: Entity<TextInput>,
    pub remote_file_search_input: Entity<TextInput>,
}

impl InterconnectWorkspace {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let client = DaemonClient::new();
        let initial_snapshot = client.fetch_snapshot();
        let selected_mishare_device_id = initial_snapshot.devices.first().map(|d| d.id.clone());
        let last_ringfind_status_event_id = initial_snapshot.ringfind_status_event_id;
        let initial_device_name = initial_snapshot.device_name.clone();
        let saved_theme_mode = super::theme::load_saved_theme_mode();

        let (saved_acc, saved_pwd, saved_rem) = load_saved_login_credentials();
        let search_input =
            cx.new(|cx| TextInput::new(cx, "搜索剪贴板…", false).with_tab_index(10));
        let notification_search_input =
            cx.new(|cx| TextInput::new(cx, "按应用或内容筛选通知…", false).with_tab_index(10));
        let item_detail_text_input = cx.new(|cx| {
            TextInput::new(cx, "", false)
                .with_multiline(true)
                .with_read_only(true)
        });
        let account_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "手机号 / 邮箱 / 小米 ID", false).with_tab_index(1);
            if !saved_acc.is_empty() {
                input.set_text(saved_acc, cx);
            }
            input
        });
        let password_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "请输入小米账号密码", true).with_tab_index(2);
            if saved_rem && !saved_pwd.is_empty() {
                input.set_text(saved_pwd, cx);
            }
            input
        });
        let code_input =
            cx.new(|cx| TextInput::new(cx, "请输入 6 位验证码", false).with_tab_index(3));
        let device_name_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "请输入本机名称", false).with_tab_index(4);
            input.set_text(initial_device_name, cx);
            input
        });
        cx.subscribe(
            &device_name_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submitted(_) => this.save_device_name(cx),
            },
        )
        .detach();
        cx.subscribe(
            &search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(text) | TextInputEvent::Submitted(text) => {
                    this.search_query = text.clone();
                    reset_scroll("clipboard-virtual-list");
                    cx.notify();
                }
            },
        )
        .detach();
        cx.subscribe(
            &notification_search_input,
            |_, _, event: &TextInputEvent, cx| {
                let (TextInputEvent::Changed(_) | TextInputEvent::Submitted(_)) = event;
                reset_scroll("notifications-view-scroll");
                cx.notify();
            },
        )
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

        let note_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索笔记", false).with_tab_index(10));
        let note_title_input =
            cx.new(|cx| TextInput::new(cx, "未命名笔记", false).with_tab_index(11));
        let note_body_input = cx.new(|cx| {
            TextInput::new(cx, "在此输入笔记内容（支持回车换行）…", false)
                .with_multiline(true)
                .with_tab_index(12)
        });
        let note_folder_input =
            cx.new(|cx| TextInput::new(cx, "请输入文件夹名称", false).with_tab_index(13));
        let todo_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索待办…", false).with_tab_index(10));
        let todo_new_input =
            cx.new(|cx| TextInput::new(cx, "输入新待办事项，回车添加…", false).with_tab_index(11));
        let todo_edit_input =
            cx.new(|cx| TextInput::new(cx, "编辑待办内容…", false).with_tab_index(12));
        let album_new_input =
            cx.new(|cx| TextInput::new(cx, "相册名称", false).with_tab_index(10));

        cx.subscribe(&note_search_input, |_, _, event: &TextInputEvent, cx| {
            let (TextInputEvent::Changed(_) | TextInputEvent::Submitted(_)) = event;
            reset_scroll("official-note-list-scroll");
            cx.notify();
        })
        .detach();
        cx.subscribe(&todo_search_input, |_, _, event: &TextInputEvent, cx| {
            let (TextInputEvent::Changed(_) | TextInputEvent::Submitted(_)) = event;
            reset_scroll("official-todo-left-scroll");
            cx.notify();
        })
        .detach();
        cx.subscribe(
            &note_title_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(_) => {
                    if !this.suppress_note_dirty && !this.note_trash_mode {
                        this.note_dirty = true;
                        cx.notify();
                    }
                }
                TextInputEvent::Submitted(_) => {
                    this.save_current_cloud_note(cx);
                }
            },
        )
        .detach();
        cx.subscribe(&note_body_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Changed(_) = event {
                if !this.suppress_note_dirty && !this.note_trash_mode {
                    this.note_dirty = true;
                    cx.notify();
                }
            }
        })
        .detach();
        cx.subscribe(&todo_new_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_new_cloud_todo(cx);
            }
        })
        .detach();
        cx.subscribe(&todo_edit_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.save_selected_cloud_todo(cx);
            }
        })
        .detach();
        cx.subscribe(&note_folder_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.create_cloud_note_folder(cx);
            }
        })
        .detach();
        cx.subscribe(&album_new_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.create_cloud_album(cx);
            }
        })
        .detach();
        let remote_file_mkdir_input =
            cx.new(|cx| TextInput::new(cx, "文件夹名称…", false).with_tab_index(11));
        let remote_file_search_input =
            cx.new(|cx| TextInput::new(cx, "搜索文件…", false).with_tab_index(10));
        cx.subscribe(
            &remote_file_mkdir_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(_) = event {
                    let dev_id = this
                        .remote_file_device_id
                        .clone()
                        .or_else(|| this.snapshot.devices.first().map(|d| d.id.clone()))
                        .unwrap_or_default();
                    if !dev_id.is_empty() {
                        this.submit_remote_mkdir(dev_id, cx);
                    }
                }
            },
        )
        .detach();
        cx.subscribe(
            &remote_file_search_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed(text) | TextInputEvent::Submitted(text) => {
                    this.search_remote_files(text.clone(), cx);
                }
            },
        )
        .detach();
        let initial_rf_dev_id = selected_mishare_device_id.clone();

        let initial_cloud_snapshot =
            load_cached_cloud_snapshot(&initial_snapshot.account_user_id).unwrap_or_default();
        let initial_selected_note = initial_cloud_snapshot.notes.first().cloned();
        if let Some(ref first_note) = initial_selected_note {
            let subj = first_note.subject.clone();
            let body = first_note.content.clone();
            note_title_input.update(cx, |i, cx| i.set_text(subj, cx));
            note_body_input.update(cx, |i, cx| i.set_text(body, cx));
        }

        let poll_client = client.clone();
        cx.spawn(async move |this, cx| loop {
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
                    let status_message =
                        if snap.ringfind_status_event_id != this.last_ringfind_status_event_id {
                            this.last_ringfind_status_event_id = snap.ringfind_status_event_id;
                            snap.ringfind_status_message.clone()
                        } else {
                            None
                        };
                    if this.selected_mishare_device_id.is_none() {
                        if let Some(first) = snap.devices.first() {
                            this.selected_mishare_device_id = Some(first.id.clone());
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
                    if let Some(message) = status_message {
                        this.show_toast(message, cx);
                    }
                    if changed {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();

        Self {
            focus_handle: cx.focus_handle(),
            client,
            icon_path: app_icon(),
            snapshot: initial_snapshot,
            sidebar_nav: SidebarNavItem::FindDevice,
            view_mode: MainViewMode::FindDevice,
            control_tab: ControlTab::Account,
            subpage: None,
            filter: HistoryFilter::All,
            search_open: false,
            search_query: String::new(),
            clipboard_sort_asc: false,
            selected_mishare_device_id,
            mishare_sending_target: None,
            ringing_device_id: None,
            last_ringfind_status_event_id,
            mirroring_device_ids: std::collections::HashSet::new(),
            hotspot_target_device_id: None,
            recent_apps_loading: false,
            theme_mode: saved_theme_mode,
            theme_dropdown_open: false,
            ttl_dropdown_open: false,
            toast_message: None,
            busy_message: None,
            confirm_token: None,
            window_scale_factor: 1.3333334,
            window_width: 980.0,
            last_window_logged_in: None,
            remember_password: saved_rem,
            resend_cooldown_secs: 0,
            login_stage: LoginStage::Credentials,
            login_error: None,
            login_session: Arc::new(std::sync::Mutex::new(PassportLoginSession::new())),
            search_input,
            notification_search_input,
            item_detail_text_input,
            account_input,
            password_input,
            code_input,
            device_name_input,
            device_name_saving: false,
            device_refresh_in_flight: false,
            cloud_snapshot: initial_cloud_snapshot,
            cloud_syncing: false,
            cloud_error: None,
            selected_note_folder_id: None,
            selected_note_id: initial_selected_note.map(|n| n.sync_id),
            note_title_input,
            note_body_input,
            note_folder_input,
            note_saving: false,
            note_dirty: false,
            suppress_note_dirty: false,
            todo_filter_done: None,
            todo_search_input,
            todo_new_input,
            todo_edit_input,
            selected_album_id: None,
            album_new_input,
            gallery_busy_id: None,
            gallery_subtab: CloudGalleryTab::Photos,
            lightbox_media_id: None,
            note_trash_mode: false,
            todo_completed_expanded: true,
            selected_todo_id: None,
            selected_cloud_find_fid: None,
            note_scope_menu_open: false,
            gallery_scope_menu_open: false,
            show_old_notes_notice: false,
            note_sort_by_create: false,
            note_search_input,
            lightbox_info_open: false,
            transfer_subtab: 2,
            remote_file_device_id: initial_rf_dev_id,
            remote_file_current_path: "/sdcard".to_string(),
            remote_file_category: None,
            remote_file_states: Vec::new(),
            remote_file_entries: Vec::new(),
            remote_file_loading: false,
            remote_file_mkdir_open: false,
            remote_file_device_menu_open: false,
            remote_file_mkdir_input,
            remote_file_search_input,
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

    /// 轻量级两步确认器：首次点击记录 `token` 并返回 `false`（按钮切换为确认态），
    /// 4 秒内再次点击同一按钮时清除 `token` 并返回 `true`。
    pub(crate) fn request_confirm(
        &mut self,
        token: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = token.into();
        if self.confirm_token.as_deref() == Some(key.as_str()) {
            self.confirm_token = None;
            cx.notify();
            return true;
        }
        self.confirm_token = Some(key.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3800))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.confirm_token.as_deref() == Some(key.as_str()) {
                    this.confirm_token = None;
                    cx.notify();
                }
            });
        })
        .detach();
        false
    }

    /// 打开剪贴板记录详情内联子页面，并同步填充只读多行可选中文本框。
    pub(crate) fn open_item_detail(&mut self, item: ClipboardItemView, cx: &mut Context<Self>) {
        let text = item.content.clone();
        self.item_detail_text_input
            .update(cx, |input, cx| input.set_text(text, cx));
        self.confirm_token = None;
        reset_scroll("item-detail-scroll");
        self.subpage = Some(InlineSubpage::ItemDetail(item));
        cx.notify();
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

    /// 判断指定设备当前是否处于投屏状态（严格取决于该设备的投屏子窗口是否打开）。
    pub(crate) fn is_device_mirroring(&self, device_id: &str, ip_addresses: &[String]) -> bool {
        self.snapshot.is_device_mirroring(device_id, ip_addresses)
    }

    pub(crate) fn toggle_device_mirror(
        &mut self,
        device_id: String,
        device_name: String,
        peer_ip: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ip_slice: Vec<String> = peer_ip.iter().cloned().collect();
        let is_mirroring_this = self.is_device_mirroring(&device_id, &ip_slice);
        let next_mirror = !is_mirroring_this;
        if !next_mirror {
            self.mirroring_device_ids.remove(&device_id);
            self.snapshot
                .mirror_devices
                .retain(|id| !id.eq_ignore_ascii_case(&device_id));
            if let Some(ip) = &peer_ip {
                self.snapshot
                    .mirror_devices
                    .retain(|id| !id.eq_ignore_ascii_case(ip) && !id.starts_with(&format!("{ip}:")));
            }
            self.snapshot.mirror_active = !self.snapshot.mirror_devices.is_empty();
            cx.notify();
        }
        let client = self.client.clone();
        let dev_id_for_call = device_id.clone();
        let dev_name_toast = device_name.clone();
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = if next_mirror {
                        client.start_mirror_cast(&dev_id_for_call, peer_ip.as_deref())
                    } else {
                        client.stop_mirror_cast_for_device(&dev_id_for_call, peer_ip.as_deref())
                    };
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_mirror {
                                format!("已向「{dev_name_toast}」发起镜像投屏请求")
                            } else {
                                format!("已关闭「{dev_name_toast}」投屏窗口")
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("投屏操作失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn send_mirror_nav_command(
        &mut self,
        device_id: String,
        command: i32,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.send_mirror_command(&device_id, command) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    this.show_toast(format!("发送「{label}」指令失败：{err}"), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_mirror_keyframe(&mut self, device_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let _ = cx
                .background_executor()
                .spawn(async move { client.request_mirror_idr(&device_id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.show_toast("已请求手机编码关键帧 (IDR)", cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换指定设备的镜像投屏发声位置（电脑发声 <-> 手机发声）。
    pub(crate) fn toggle_mirror_audio_routing(
        &mut self,
        device_id: String,
        peer_ip: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ip_slice: Vec<String> = peer_ip.iter().cloned().collect();
        let current = self.snapshot.mirror_audio_for_device(&device_id, &ip_slice);
        let next = !current;
        self.snapshot.mirror_audio_enabled = next;
        if !device_id.is_empty() {
            self.snapshot
                .mirror_device_audio
                .insert(device_id.clone(), next);
        }
        if let Some(ip) = &peer_ip {
            self.snapshot.mirror_device_audio.insert(ip.clone(), next);
        }
        cx.notify();

        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res =
                        client.set_mirror_audio_routing(&device_id, peer_ip.as_deref(), next);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                match res {
                    Ok(on_pc) => {
                        this.show_toast(
                            if on_pc {
                                "投屏声音已切换至电脑播放"
                            } else {
                                "投屏声音已切换回手机播放"
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("切换发声设备失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换指定设备的手机个人热点开关（`hotspot.start` / `hotspot.stop`）。
    pub(crate) fn toggle_device_hotspot(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        let currently_active = self
            .snapshot
            .hotspot_for_device(&device_id)
            .is_some_and(|h| h.is_active_or_opening())
            || self.hotspot_target_device_id.as_deref() == Some(device_id.as_str());
        let next_open = !currently_active;
        self.hotspot_target_device_id = if next_open {
            Some(device_id.clone())
        } else {
            None
        };
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name;
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = if next_open {
                        client.start_hotspot(&device_id)
                    } else {
                        client.stop_hotspot(&device_id)
                    };
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                if !next_open {
                    this.hotspot_target_device_id = None;
                }
                match res {
                    Ok(()) => {
                        this.show_toast(
                            if next_open {
                                format!("已向「{dev_name_toast}」请求开启手机热点")
                            } else {
                                format!("已向「{dev_name_toast}」请求关闭手机热点")
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        this.hotspot_target_device_id = None;
                        this.show_toast(format!("手机热点操作失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 请求同步指定设备的手机最近任务列表（`mirror.query_recent_apps`）。
    pub(crate) fn refresh_recent_apps(
        &mut self,
        device_id: String,
        device_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.recent_apps_loading {
            return;
        }
        self.recent_apps_loading = true;
        cx.notify();
        let client = self.client.clone();
        let dev_name_toast = device_name;
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.query_recent_apps(&device_id);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.recent_apps_loading = false;
                this.snapshot = snap;
                match res {
                    Ok(()) => {
                        this.show_toast(
                            format!("已向「{dev_name_toast}」请求同步最近应用列表"),
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("同步最近应用失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 请求在桌面独立小窗中打开手机指定应用（`mirror.open_recent_app`）。
    pub(crate) fn launch_recent_app(
        &mut self,
        device_id: String,
        package_name: String,
        app_label: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (res, snap) = cx
                .background_executor()
                .spawn(async move {
                    let res = client.open_recent_app(&device_id, &package_name);
                    let snap = client.fetch_snapshot();
                    (res, snap)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.snapshot = snap;
                match res {
                    Ok(()) => {
                        this.show_toast(format!("已请求在独立窗口打开「{app_label}」"), cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("打开「{app_label}」失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 复制文本到本机剪贴板并弹出轻提示。
    pub(crate) fn copy_text_with_toast(
        &mut self,
        text: String,
        toast: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(toast, cx);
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

    /// 强制刷新设备状态：请求 BLE 运行时立即重做一次 `00150323` 设备信息交换，
    /// 再拉取完整快照。与 `refresh_now`（仅重取快照）不同，本方法会主动更新端点/通道状态。
    pub(crate) fn request_device_refresh(&mut self, cx: &mut Context<Self>) {
        if self.device_refresh_in_flight {
            return;
        }
        self.device_refresh_in_flight = true;
        self.show_toast("正在强制刷新设备状态…", cx);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let client_for_request = client.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    client_for_request.call("service.refresh_devices", serde_json::json!({}))
                })
                .await;
            let snap = cx
                .background_executor()
                .spawn(async move { client.fetch_snapshot() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.device_refresh_in_flight = false;
                this.snapshot = snap;
                match result {
                    Ok(_) => this.show_toast("已强制刷新设备状态", cx),
                    Err(error) => this.show_toast(format!("强制刷新失败：{error:#}"), cx),
                }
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
                                this.snapshot.mishare_save_dir = dir.to_string_lossy().into_owned();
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
        if let Some(InlineSubpage::ItemDetail(ref mut detail)) = self.subpage {
            if detail.id == id {
                detail.is_favorite = !detail.is_favorite;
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

    pub(crate) fn pick_and_send_files(
        &mut self,
        target_override: Option<String>,
        cx: &mut Context<Self>,
    ) {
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
            self.account_input
                .update(cx, |i, cx| i.set_text(saved_acc, cx));
        }
        if saved_rem && !saved_pwd.is_empty() {
            self.password_input
                .update(cx, |i, cx| i.set_text(saved_pwd, cx));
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
                        this.sync_cloud_all(cx);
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
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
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
        let mut items: Vec<ClipboardItemView> = self
            .snapshot
            .history
            .iter()
            .filter(|item| item.matches_filter(self.filter, &self.search_query))
            .cloned()
            .collect();
        if self.clipboard_sort_asc {
            items.reverse();
        }
        items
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

    pub(crate) fn effective_view_mode(&self) -> MainViewMode {
        resolve_effective_view_mode(self.view_mode, self.sidebar_nav)
    }

    pub(crate) fn close_control_modal(&mut self, cx: &mut Context<Self>) {
        self.theme_dropdown_open = false;
        self.ttl_dropdown_open = false;
        self.confirm_token = None;
        self.view_mode = self.sidebar_nav.main_view_mode();
        cx.notify();
    }

    /// 当前是否有顶部分类/设备切换浮层菜单处于展开态。
    pub(crate) fn has_open_scope_popover(&self) -> bool {
        self.note_scope_menu_open
            || self.gallery_scope_menu_open
            || self.remote_file_device_menu_open
    }

    /// 关闭所有顶部分类/设备切换浮层菜单并触发重绘。
    pub(crate) fn close_scope_popovers(&mut self, cx: &mut Context<Self>) {
        if self.has_open_scope_popover() {
            self.note_scope_menu_open = false;
            self.gallery_scope_menu_open = false;
            self.remote_file_device_menu_open = false;
            self.confirm_token = None;
            cx.notify();
        }
    }

    pub(crate) fn select_sidebar_item(&mut self, item: SidebarNavItem, cx: &mut Context<Self>) {
        if self.sidebar_nav == SidebarNavItem::CloudNotes && item != SidebarNavItem::CloudNotes {
            self.flush_dirty_note_if_needed(cx);
        }
        self.subpage = None;
        self.confirm_token = None;
        self.sidebar_nav = item;
        self.note_scope_menu_open = false;
        self.gallery_scope_menu_open = false;
        self.remote_file_device_menu_open = false;
        if item == SidebarNavItem::Clipboard {
            self.filter = HistoryFilter::All;
        }
        match item {
            SidebarNavItem::FindDevice => reset_scroll("find-device-scroll"),
            SidebarNavItem::Clipboard => reset_scroll("clipboard-virtual-list"),
            SidebarNavItem::MiShare => reset_scroll("mishare-view-scroll"),
            SidebarNavItem::Notifications => reset_scroll("notifications-view-scroll"),
            SidebarNavItem::RemoteFiles => reset_scroll("remote-files-virtual-list"),
            SidebarNavItem::CloudNotes => reset_scroll("official-note-list-scroll"),
            SidebarNavItem::CloudTodos => reset_scroll("official-todo-left-scroll"),
            SidebarNavItem::CloudGallery => reset_scroll("gal-timeline-grid-scroll"),
            SidebarNavItem::CloudFind => reset_scroll("cloud-find-devices-scroll"),
        }
        self.view_mode = item.main_view_mode();
        if item.is_cloud() && self.cloud_snapshot.synced_at_ms == 0 && !self.cloud_syncing {
            self.sync_cloud_all(cx);
        }
        if item == SidebarNavItem::RemoteFiles {
            let dev_id = self
                .remote_file_device_id
                .clone()
                .or_else(|| self.snapshot.devices.first().map(|d| d.id.clone()));
            self.refresh_remote_files(dev_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_remote_files_for_device(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        self.subpage = None;
        self.confirm_token = None;
        self.remote_file_device_id = Some(device_id.clone());
        self.remote_file_current_path = "/sdcard".to_string();
        self.remote_file_category = None;
        self.sidebar_nav = SidebarNavItem::RemoteFiles;
        self.view_mode = MainViewMode::RemoteFiles;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
        cx.notify();
    }

    pub(crate) fn select_remote_file_device(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_token = None;
        self.remote_file_device_id = Some(device_id.clone());
        self.remote_file_current_path = "/sdcard".to_string();
        self.remote_file_category = None;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn refresh_remote_files(
        &mut self,
        device_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target_dev = device_id
            .or_else(|| self.remote_file_device_id.clone())
            .or_else(|| {
                self.snapshot
                    .devices
                    .iter()
                    .find(|d| !d.ip_addresses.is_empty())
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.snapshot.devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        if !target_dev.is_empty() && self.remote_file_device_id.is_none() {
            self.remote_file_device_id = Some(target_dev.clone());
        }
        self.remote_file_loading = true;
        cx.notify();
        let path = self.remote_file_current_path.clone();
        let cat = self.remote_file_category;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let (states_res, entries_res) = cx
                .background_executor()
                .spawn(async move {
                    let states = client.remote_file_status();
                    let entries = if let Some(c) = cat {
                        client
                            .remote_file_category(&target_dev, c)
                            .map(|list| (path, list))
                    } else {
                        client.remote_file_list(&target_dev, &path)
                    };
                    (states, entries)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remote_file_loading = false;
                if let Ok(states) = states_res {
                    this.remote_file_states = states;
                }
                if let Ok((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = entries;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn connect_remote_file_device(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let path = self.remote_file_current_path.clone();
        let cat = self.remote_file_category;
        self.remote_file_loading = true;
        self.show_toast("正在连接手机文件服务并同步媒体分类索引…", cx);
        cx.spawn(async move |this, cx| {
            let (states_res, entries_res) = cx
                .background_executor()
                .spawn(async move {
                    let states = client.remote_file_connect(&device_id);
                    let entries = if let Some(c) = cat {
                        client
                            .remote_file_category(&device_id, c)
                            .map(|list| (path, list))
                    } else {
                        client.remote_file_list(&device_id, &path)
                    };
                    (states, entries)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remote_file_loading = false;
                let mut toast_msg = "已发送远程文件服务握手与索引同步请求".to_string();
                if let Ok((msg, states)) = states_res {
                    toast_msg = msg;
                    this.remote_file_states = states;
                }
                if let Ok((resolved_path, entries)) = entries_res {
                    if this.remote_file_category.is_none() {
                        this.remote_file_current_path = resolved_path;
                    }
                    this.remote_file_entries = entries;
                }
                this.show_toast(toast_msg, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn set_remote_file_category(
        &mut self,
        category: Option<crate::services::remote_file::RemoteFileCategory>,
        cx: &mut Context<Self>,
    ) {
        self.confirm_token = None;
        self.remote_file_category = category;
        reset_scroll("remote-files-virtual-list");
        let dev_id = self.remote_file_device_id.clone();
        self.refresh_remote_files(dev_id, cx);
    }

    pub(crate) fn open_remote_directory(
        &mut self,
        device_id: String,
        dir_path: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_token = None;
        self.remote_file_category = None;
        self.remote_file_current_path = dir_path;
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn navigate_remote_parent_dir(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        let parent = crate::services::remote_file::RemoteFileService::parent_remote_path(
            &self.remote_file_current_path,
        );
        self.confirm_token = None;
        self.remote_file_current_path = if parent == "/" {
            "/sdcard".to_string()
        } else {
            parent
        };
        reset_scroll("remote-files-virtual-list");
        self.refresh_remote_files(Some(device_id), cx);
    }

    pub(crate) fn search_remote_files(&mut self, query: String, cx: &mut Context<Self>) {
        let trimmed = query.trim().to_string();
        let dev_id = self
            .remote_file_device_id
            .clone()
            .or_else(|| self.snapshot.devices.first().map(|d| d.id.clone()))
            .unwrap_or_default();
        reset_scroll("remote-files-virtual-list");
        if trimmed.is_empty() {
            self.refresh_remote_files(Some(dev_id), cx);
            return;
        }
        self.remote_file_loading = true;
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_search(&dev_id, &trimmed) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remote_file_loading = false;
                if let Ok(entries) = res {
                    this.remote_file_entries = entries;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn submit_remote_mkdir(&mut self, device_id: String, cx: &mut Context<Self>) {
        let folder_name = self.remote_file_mkdir_input.read(cx).text().trim().to_string();
        if folder_name.is_empty() {
            self.show_toast("请输入新文件夹名称", cx);
            return;
        }
        let new_path = format!("{}/{}", self.remote_file_current_path, folder_name);
        self.remote_file_mkdir_open = false;
        self.remote_file_mkdir_input.update(cx, |i, cx| i.clear(cx));
        let client = self.client.clone();
        let dev_clone = device_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_mkdir(&dev_clone, &new_path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => this.show_toast("已创建文件夹", cx),
                    Err(e) => this.show_toast(format!("创建文件夹失败：{e}"), cx),
                }
                this.refresh_remote_files(Some(device_id), cx);
            });
        })
        .detach();
    }

    pub(crate) fn delete_remote_entry(
        &mut self,
        device_id: String,
        remote_path: String,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let dev_clone = device_id.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_delete(&dev_clone, &remote_path, is_dir) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => this.show_toast("已删除远程条目", cx),
                    Err(e) => this.show_toast(format!("删除失败：{e}"), cx),
                }
                this.refresh_remote_files(Some(device_id), cx);
            });
        })
        .detach();
    }

    pub(crate) fn download_remote_file(
        &mut self,
        device_id: String,
        remote_path: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        self.show_toast("正在从手机拉取文件…", cx);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_download(&device_id, &remote_path, None) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(saved) => {
                        this.show_toast(format!("已下载至 {}", saved.display()), cx);
                    }
                    Err(e) => {
                        this.show_toast(format!("下载失败：{e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn upload_remote_files_paths(
        &mut self,
        device_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() || device_id.is_empty() {
            return;
        }
        let remote_dir = self.remote_file_current_path.clone();
        let client = self.client.clone();
        self.busy_message = Some(format!("正在上传 {} 个文件至手机目录…", files.len()));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let dev_clone = device_id.clone();
            let dir_clone = remote_dir.clone();
            let uploaded = cx
                .background_executor()
                .spawn(async move {
                    let mut ok_count = 0usize;
                    for p in &files {
                        if client.remote_file_upload(&dev_clone, p, &dir_clone).is_ok() {
                            ok_count += 1;
                        }
                    }
                    ok_count
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy_message = None;
                this.show_toast(format!("已上传 {uploaded} 个文件至 {remote_dir}"), cx);
                this.refresh_remote_files(Some(device_id), cx);
            });
        })
        .detach();
    }

    pub(crate) fn pick_and_upload_remote_file(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择要上传到当前手机目录的文件".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if !paths.is_empty() {
                    let _ = this.update(cx, |this, cx| {
                        this.upload_remote_files_paths(device_id, paths, cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn mount_and_open_remote_files(
        &mut self,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { client.remote_file_mount_open(&device_id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(target) => {
                        this.show_toast(format!("已在系统文件管理器中打开 ({target})"), cx);
                    }
                    Err(e) => {
                        this.show_toast(format!("{e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn writeback_remote_file(
        &mut self,
        remote_url: String,
        local_path: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    client.call(
                        "remote_file.writeback",
                        serde_json::json!({
                            "remote_url": remote_url,
                            "local_path": local_path,
                        }),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(_) => this.show_toast("已将本地修改写回手机", cx),
                    Err(e) => this.show_toast(format!("写回手机失败：{e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.view_mode, MainViewMode::Settings) {
            return;
        }
        if self.subpage.is_some() {
            self.subpage = None;
        }
        let handle = match self.effective_view_mode() {
            MainViewMode::CloudNotes => self.note_search_input.read(cx).focus_handle(cx),
            MainViewMode::CloudTodos => self.todo_search_input.read(cx).focus_handle(cx),
            MainViewMode::RemoteFiles => self.remote_file_search_input.read(cx).focus_handle(cx),
            MainViewMode::Notifications => self.notification_search_input.read(cx).focus_handle(cx),
            _ => {
                self.sidebar_nav = SidebarNavItem::Clipboard;
                self.view_mode = MainViewMode::Clipboard;
                self.search_open = true;
                self.search_input.read(cx).focus_handle(cx)
            }
        };
        window.focus(&handle, cx);
        cx.notify();
    }

    fn on_refresh_state(&mut self, _: &RefreshState, _: &mut Window, cx: &mut Context<Self>) {
        match self.effective_view_mode() {
            MainViewMode::FindDevice => self.request_device_refresh(cx),
            MainViewMode::RemoteFiles => {
                let dev_id = self.remote_file_device_id.clone();
                self.refresh_remote_files(dev_id, cx);
                self.show_toast("正在刷新远程文件目录…", cx);
            }
            MainViewMode::CloudNotes
            | MainViewMode::CloudTodos
            | MainViewMode::CloudGallery
            | MainViewMode::CloudFind => self.sync_cloud_all(cx),
            _ => {
                self.refresh_now(cx);
                self.show_toast("已刷新状态", cx);
            }
        }
    }

    fn on_save_note(&mut self, _: &SaveNote, _: &mut Window, cx: &mut Context<Self>) {
        if self.effective_view_mode() == MainViewMode::CloudNotes
            && self.subpage.is_none()
            && !matches!(self.view_mode, MainViewMode::Settings)
        {
            self.save_current_cloud_note(cx);
        }
    }

    fn on_hide_window(&mut self, _: &HideWindow, window: &mut Window, _cx: &mut Context<Self>) {
        super::hide_active_workspace_window(window);
    }

    fn on_lightbox_prev(&mut self, _: &LightboxPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step_lightbox_media(-1, cx);
    }

    fn on_lightbox_next(&mut self, _: &LightboxNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step_lightbox_media(1, cx);
    }

    fn on_cancel_or_back(&mut self, _: &CancelOrBack, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_token.is_some() {
            self.confirm_token = None;
            cx.notify();
            return;
        }
        if matches!(self.subpage, Some(InlineSubpage::Login)) {
            self.subpage = None;
            cx.notify();
            return;
        }
        if matches!(self.view_mode, MainViewMode::Settings) {
            if self.theme_dropdown_open || self.ttl_dropdown_open {
                self.theme_dropdown_open = false;
                self.ttl_dropdown_open = false;
                cx.notify();
                return;
            }
            window.focus(&self.focus_handle, cx);
            self.close_control_modal(cx);
            return;
        }
        if self.lightbox_info_open {
            self.lightbox_info_open = false;
            cx.notify();
            return;
        }
        if self.lightbox_media_id.is_some() {
            self.lightbox_media_id = None;
            cx.notify();
            return;
        }
        if self.has_open_scope_popover() {
            self.close_scope_popovers(cx);
            return;
        }
        if self.remote_file_mkdir_open {
            self.remote_file_mkdir_open = false;
            cx.notify();
            return;
        }
        if self.subpage.is_some() {
            self.subpage = None;
            window.focus(&self.focus_handle, cx);
            cx.notify();
            return;
        }
        match self.effective_view_mode() {
            MainViewMode::RemoteFiles
                if !self.remote_file_search_input.read(cx).text().is_empty() =>
            {
                self.remote_file_search_input.update(cx, |i, cx| i.clear(cx));
                let dev_id = self.remote_file_device_id.clone();
                self.refresh_remote_files(dev_id, cx);
                window.focus(&self.focus_handle, cx);
                return;
            }
            MainViewMode::CloudNotes if !self.note_search_input.read(cx).text().is_empty() => {
                self.note_search_input.update(cx, |i, cx| i.clear(cx));
                window.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            MainViewMode::CloudTodos if !self.todo_search_input.read(cx).text().is_empty() => {
                self.todo_search_input.update(cx, |i, cx| i.clear(cx));
                window.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            MainViewMode::Notifications
                if !self.notification_search_input.read(cx).text().is_empty() =>
            {
                self.notification_search_input
                    .update(cx, |i, cx| i.clear(cx));
                window.focus(&self.focus_handle, cx);
                cx.notify();
                return;
            }
            _ => {}
        }
        if !self.search_query.is_empty() || self.search_open {
            self.search_query.clear();
            self.search_open = false;
            self.search_input.update(cx, |input, cx| input.clear(cx));
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn switch_nav_shortcut(
        &mut self,
        item: SidebarNavItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_sidebar_item(item, cx);
        window.focus(&self.focus_handle, cx);
    }

    fn on_switch_nav_1(&mut self, _: &SwitchNav1, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::FindDevice, window, cx);
    }

    fn on_switch_nav_2(&mut self, _: &SwitchNav2, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::Clipboard, window, cx);
    }

    fn on_switch_nav_3(&mut self, _: &SwitchNav3, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::MiShare, window, cx);
    }

    fn on_switch_nav_4(&mut self, _: &SwitchNav4, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::Notifications, window, cx);
    }

    fn on_switch_nav_5(&mut self, _: &SwitchNav5, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::RemoteFiles, window, cx);
    }

    fn on_switch_nav_6(&mut self, _: &SwitchNav6, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::CloudGallery, window, cx);
    }

    fn on_switch_nav_7(&mut self, _: &SwitchNav7, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::CloudNotes, window, cx);
    }

    fn on_switch_nav_8(&mut self, _: &SwitchNav8, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::CloudFind, window, cx);
    }

    fn on_switch_nav_9(&mut self, _: &SwitchNav9, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_nav_shortcut(SidebarNavItem::CloudTodos, window, cx);
    }

    fn on_switch_settings(
        &mut self,
        _: &SwitchSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.view_mode, MainViewMode::Settings) {
            window.focus(&self.focus_handle, cx);
            self.close_control_modal(cx);
            return;
        }
        self.control_tab = ControlTab::Account;
        self.view_mode = MainViewMode::Settings;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_switch_diagnostics(
        &mut self,
        _: &SwitchDiagnostics,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.view_mode, MainViewMode::Settings)
            && self.control_tab == ControlTab::Diagnostics
        {
            window.focus(&self.focus_handle, cx);
            self.close_control_modal(cx);
            return;
        }
        self.control_tab = ControlTab::Diagnostics;
        self.view_mode = MainViewMode::Settings;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_quit_window(&mut self, _: &QuitWindow, window: &mut Window, cx: &mut Context<Self>) {
        window.remove_window();
        cx.quit();
    }
}

impl Focusable for InterconnectWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl InterconnectWorkspace {
    /// 客户端自绘窗口 (`WindowDecorations::Client`) 四边与四角八向隐式缩放拖拽热区。
    fn render_window_resize_handles() -> [Stateful<Div>; 8] {
        let edge_strip = |id: &'static str,
                          edge: ResizeEdge,
                          cursor: CursorStyle,
                          builder: fn(Stateful<Div>) -> Stateful<Div>| {
            builder(div().id(id).absolute().cursor(cursor).on_mouse_down(
                MouseButton::Left,
                move |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(edge);
                },
            ))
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
        self.window_width = f32::from(cur_bounds.size.width);
        let undersized_logged_in = self.snapshot.logged_in && cur_bounds.size.width < px(600.0);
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
                .focus_scope(0, cx)
                .on_action(cx.listener(Self::on_hide_window))
                .on_action(cx.listener(Self::on_quit_window))
                .cursor(CursorStyle::Arrow)
                .relative()
                .size_full()
                .bg(palette.bg_canvas)
                .border_1()
                .border_color(palette.border)
                .overflow_hidden()
                .child(self.render_login_subpage(palette, window, cx));
        }

        let control_open = matches!(self.view_mode, MainViewMode::Settings);

        let active_body = if let Some(ref sub) = self.subpage {
            match sub {
                InlineSubpage::DeviceDetail(dev_id) => self
                    .render_device_detail_subpage(dev_id, palette, cx)
                    .into_any_element(),
                InlineSubpage::ItemDetail(item) => self
                    .render_item_detail_subpage(item, palette, cx)
                    .into_any_element(),
                InlineSubpage::Login => self
                    .render_login_subpage(palette, window, cx)
                    .into_any_element(),
            }
        } else {
            match self.effective_view_mode() {
                MainViewMode::MiShare => self.render_mishare_view(palette, cx).into_any_element(),
                MainViewMode::FindDevice => {
                    self.render_find_device_view(palette, cx).into_any_element()
                }
                MainViewMode::Notifications => self
                    .render_notifications_view(palette, cx)
                    .into_any_element(),
                MainViewMode::RemoteFiles => self
                    .render_remote_files_view(palette, cx)
                    .into_any_element(),
                MainViewMode::CloudNotes => self
                    .render_cloud_notes_view(palette, cx)
                    .into_any_element(),
                MainViewMode::CloudTodos => self
                    .render_cloud_todos_view(palette, cx)
                    .into_any_element(),
                MainViewMode::CloudGallery => self
                    .render_cloud_gallery_view(palette, cx)
                    .into_any_element(),
                MainViewMode::CloudFind => self
                    .render_cloud_find_view(palette, cx)
                    .into_any_element(),
                MainViewMode::Clipboard | MainViewMode::Settings => {
                    self.render_clipboard_view(palette, cx).into_any_element()
                }
            }
        };

        div()
            .id("window-root")
            .track_focus(&self.focus_handle(cx))
            .focus_scope(0, cx)
            .when(
                self.lightbox_media_id.is_some()
                    && self.effective_view_mode() == MainViewMode::CloudGallery,
                |el| el.key_context("GalleryLightbox"),
            )
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_refresh_state))
            .on_action(cx.listener(Self::on_cancel_or_back))
            .on_action(cx.listener(Self::on_save_note))
            .on_action(cx.listener(Self::on_hide_window))
            .on_action(cx.listener(Self::on_lightbox_prev))
            .on_action(cx.listener(Self::on_lightbox_next))
            .on_action(cx.listener(Self::on_switch_nav_1))
            .on_action(cx.listener(Self::on_switch_nav_2))
            .on_action(cx.listener(Self::on_switch_nav_3))
            .on_action(cx.listener(Self::on_switch_nav_4))
            .on_action(cx.listener(Self::on_switch_nav_5))
            .on_action(cx.listener(Self::on_switch_nav_6))
            .on_action(cx.listener(Self::on_switch_nav_7))
            .on_action(cx.listener(Self::on_switch_nav_8))
            .on_action(cx.listener(Self::on_switch_nav_9))
            .on_action(cx.listener(Self::on_switch_settings))
            .on_action(cx.listener(Self::on_switch_diagnostics))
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
            .child(self.render_sidebar_pane(palette, cx))
            .child({
                let hide_top_header = (self.sidebar_nav.is_cloud()
                    || matches!(self.effective_view_mode(), MainViewMode::RemoteFiles))
                    && self.subpage.is_none();
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(palette.bg_canvas)
                    .flex()
                    .flex_col()
                    .when(!hide_top_header, |col| {
                        col.child(self.render_right_header_bar(palette, cx))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(active_body),
                    )
                    .when(hide_top_header, |col| {
                        col.child(self.render_floating_window_controls(palette))
                    })
            })
            .when(
                control_open && !matches!(self.subpage, Some(InlineSubpage::Login)),
                |el| el.child(self.render_control_center_overlay(palette, cx)),
            )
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
                            .px_6()
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .max_w(px(560.0))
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
                                    .truncate()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(gpui::white())
                                    .child(msg),
                            ),
                    )
                },
            )
            .children(Self::render_window_resize_handles())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_NAV_ITEMS: [SidebarNavItem; 9] = [
        SidebarNavItem::FindDevice,
        SidebarNavItem::Clipboard,
        SidebarNavItem::MiShare,
        SidebarNavItem::Notifications,
        SidebarNavItem::RemoteFiles,
        SidebarNavItem::CloudNotes,
        SidebarNavItem::CloudTodos,
        SidebarNavItem::CloudGallery,
        SidebarNavItem::CloudFind,
    ];

    #[test]
    fn test_sidebar_nav_item_main_view_mode_mapping() {
        for item in ALL_NAV_ITEMS {
            assert_ne!(item.main_view_mode(), MainViewMode::Settings);
        }
    }

    #[test]
    fn test_resolve_effective_view_mode_in_settings_modal() {
        for item in ALL_NAV_ITEMS {
            assert_eq!(
                resolve_effective_view_mode(MainViewMode::Settings, item),
                item.main_view_mode()
            );
        }
    }

    #[test]
    fn test_resolve_effective_view_mode_when_not_in_modal() {
        for item in ALL_NAV_ITEMS {
            let mode = item.main_view_mode();
            assert_eq!(resolve_effective_view_mode(mode, item), mode);
        }
    }
}
