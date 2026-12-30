//! 按工作台的侧栏与边框尺寸分配文件页宽度，不触发页面激活时的远程查询。

use super::*;
use crate::application_api::{test_support::StorageInfo, AppSnapshot, RemoteDeviceFileState};
use crate::gpui_app::components::{
    PAGE_CONTROL_HEIGHT_PX, SIDEBAR_WIDTH_PX, WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{TestAppContext, VisualTestContext};

struct FilePane(Entity<RemoteFilesView>);

impl RemoteFilesView {
    /// 跨页布局测试直接注入目录，不建立设备连接，也不触发远程查询。
    pub(crate) fn set_entries_for_test(
        &mut self,
        entries: Vec<crate::application_api::RemoteFileEntry>,
    ) {
        self.remote_file_entries = Arc::new(entries);
    }
}

impl Render for FilePane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .border_1()
            .pl(px(SIDEBAR_WIDTH_PX))
            .child(self.0.clone())
    }
}

fn open_page<'a>(
    backend: &TestBackend,
    cx: &'a mut TestAppContext,
) -> (Entity<RemoteFilesView>, &'a mut VisualTestContext) {
    let (pane, cx) = cx.add_window_view(|_, cx| {
        FilePane(cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            let mut view = RemoteFilesView::new(services, cx);
            view.remote_file_device_id = Some("fixture-phone".into());
            view.remote_file_states.push(RemoteDeviceFileState {
                device_id: "fixture-phone".into(),
                device_name: "用于验证顶栏截断的示例手机".repeat(3),
                reachable: true,
                mount_ready: false,
                auth_status: "connecting".into(),
                indexed_file_count: 0,
                storage_info: vec![StorageInfo {
                    total_size: 512 << 30,
                    available_size: 128 << 30,
                }],
                last_error: None,
            });
            view
        }))
    });
    let page = pane.read_with(cx, |pane, _| pane.0.clone());
    (page, cx)
}

fn click(id: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("找不到控件 {id}"));
    cx.simulate_click(bounds.center(), Default::default());
    cx.run_until_parked();
}

#[gpui::test]
fn device_and_search_stay_separate_when_resizing(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    let wide = gpui::size(px(1200.0), initial.height);
    for (path, category) in [
        ("/sdcard", None),
        ("/sdcard/示例", Some(RemoteFileCategory::Image)),
        ("/sdcard/示例", None),
    ] {
        page.update(cx, |page, cx| {
            page.remote_file_current_path = path.into();
            page.remote_file_category = category;
            cx.notify();
        });
        for size in [wide, initial, minimum] {
            cx.simulate_resize(size);
            cx.run_until_parked();
            let device = cx.debug_bounds("rf-device-scope-btn").unwrap();
            let name = cx.debug_bounds("rf-device-name").unwrap();
            let chevron = cx.debug_bounds("rf-device-chevron").unwrap();
            assert!(cx.debug_bounds("rf-storage-summary-0").is_none());
            let search = cx.debug_bounds("rf-search").unwrap();
            let add = cx.debug_bounds("rf-add").unwrap();
            let refresh = cx.debug_bounds("rf-refresh").unwrap();
            let title = cx.debug_bounds("page-title").unwrap();
            let track = cx.debug_bounds("page-filter-track").unwrap();
            let connection = cx.debug_bounds("rf-connection").unwrap();
            let first_label = cx.debug_bounds("page-filter-label-0").unwrap();
            assert_eq!(first_label.left(), title.left());
            assert!(track.right() < connection.left() && connection.right() < size.width);
            assert!(device.size.width >= px(76.0) && device.right() < search.left());
            assert_eq!(device.size.height, px(PAGE_CONTROL_HEIGHT_PX));
            assert!((name.center().y - title.center().y).abs() <= px(1.0));
            assert!((chevron.center().y - title.center().y).abs() <= px(1.0));
            assert!(name.right() < chevron.left() && chevron.right() <= device.right());
            if size == wide {
                assert!(device.size.width >= px(160.0));
                assert_eq!(search.size.width, px(168.0));
            }
            assert!(search.size.width >= px(112.0) && search.right() < add.left());
            assert_eq!(add.right() + px(4.0), refresh.left());
            let margin = size.width - refresh.right();
            if cfg!(target_os = "macos") {
                assert!(margin >= px(12.0) && margin <= px(29.0), "{margin:?}");
            } else {
                assert!(margin >= px(WIN_CONTROLS_SAFE_RIGHT_PX));
            }
        }
    }
    let search = cx.debug_bounds("rf-search").unwrap();
    cx.simulate_click(search.center(), Default::default());
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        assert!(page
            .remote_file_search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window));
    });
}

#[gpui::test]
fn storage_follows_its_device_and_reading_it_preserves_the_directory(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.remote_file_current_path = "/sdcard/示例".into();
        let mut second = page.remote_file_states[0].clone();
        second.device_id = "fixture-tablet".into();
        second.device_name = "示例平板".into();
        second.storage_info[0].total_size = 0;
        page.remote_file_states.insert(0, second);
        cx.notify();
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let button = cx.debug_bounds("rf-device-scope-btn").unwrap();
    let name = cx.debug_bounds("rf-device-name").unwrap();
    let search = cx.debug_bounds("rf-search").unwrap();
    cx.simulate_mouse_move(button.center(), None, Default::default());
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(cx.debug_bounds("toolbar-hint").is_some());
    click("rf-device-chevron", cx);
    assert!(cx.debug_bounds("toolbar-hint").is_none());
    let menu = cx.debug_bounds("page-scope-menu").unwrap();
    let phone = cx.debug_bounds("rf-device-option-1").unwrap();
    let usage = cx.debug_bounds("rf-storage-summary-1").unwrap();
    assert_eq!(button.left(), menu.left());
    assert_eq!(cx.debug_bounds("rf-device-name"), Some(name));
    assert_eq!(
        name.left(),
        cx.debug_bounds("rf-device-option-name-1").unwrap().left()
    );
    assert!(menu.top() > button.bottom() && menu.top() > search.bottom());
    assert!(menu.right() <= cx.debug_bounds("page-tools").unwrap().right());
    assert!(phone.contains(&usage.center()));
    assert!(cx.debug_bounds("rf-storage-summary-0").is_none());
    click("rf-storage-summary-1", cx);
    assert!(cx.debug_bounds("page-scope-menu").is_none());
    page.read_with(cx, |page, _| {
        assert_eq!(page.remote_file_current_path, "/sdcard/示例");
        assert_eq!(page.request_generation, 0);
    });

    page.update(cx, |page, cx| {
        page.remote_file_states[0].storage_info[0].total_size = 256 << 30;
        page.remote_file_states[1].storage_info.clear();
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("rf-device-scope-btn"), Some(button));
    assert_eq!(cx.debug_bounds("rf-search"), Some(search));
    click("rf-device-scope-btn", cx);
    assert!(cx.debug_bounds("rf-storage-summary-1").is_none());
    click("rf-storage-summary-0", cx);
    assert!(cx.debug_bounds("page-scope-menu").is_none());
    page.read_with(cx, |page, _| {
        assert_eq!(
            page.remote_file_device_id.as_deref(),
            Some("fixture-tablet")
        );
        assert_eq!(page.remote_file_current_path, "/sdcard");
    });
}

#[gpui::test]
fn unregistered_file_service_keeps_manual_retry_on_an_empty_page(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    let generation = page.update(cx, |page, cx| {
        let mut state = page.remote_file_states[0].clone();
        state.auth_status = "error".into();
        state.last_error = Some(crate::i18n::errors::REMOTE_FILE_UNREGISTERED.into());
        let id = state.device_id.clone();
        let current = page.request_generation;
        assert!(!page.apply_connection_snapshot(current, &id, Ok(vec![state]), false, cx));
        assert!(page.remote_file_entries.is_empty());
        current
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("empty-state-card").is_some());
    assert!(cx.debug_bounds("rf-rename-0").is_none());
    // 这里只验证按钮派发新请求，关闭测试后端以免外部线程唤醒 GPUI 的确定性调度器。
    backend.client.system().shutdown();
    click("rf-retry", cx);
    page.read_with(cx, |page, _| {
        assert_eq!(page.request_generation, generation + 1);
    });
}

#[gpui::test]
fn cached_directory_keeps_the_connection_error_and_retry_visible(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.set_entries_for_test(vec![cached_directory()]);
        let mut target = page.remote_file_states[0].clone();
        target.indexed_file_count = 1;
        let generation = page.request_generation;
        let id = target.device_id.clone();
        let snapshot = Ok(vec![target.clone()]);
        assert!(page.apply_connection_snapshot(generation, &id, snapshot, false, cx));
        target.last_error = Some("手机文件服务响应超时".into());
        assert!(!page.apply_connection_snapshot(generation, &id, Ok(vec![target]), false, cx));
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let hint = cx.debug_bounds("rf-connection-hint").unwrap();
    let retry = cx.debug_bounds("rf-retry").unwrap();
    assert!(retry.bottom() <= hint.top());
    assert!(hint.bottom() <= cx.debug_bounds("rf-rename-0").unwrap().top());
    assert!(cx.debug_bounds("rf-connect").is_none());
    page.update(cx, |page, cx| {
        let state = &mut page.remote_file_states[0];
        state.auth_status = "authorized".into();
        state.mount_ready = true;
        state.last_error = None;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-retry").is_none());
    assert!(cx.debug_bounds("rf-connection-hint").is_none());
    assert!(cx.debug_bounds("rf-rename-0").is_some());
}

#[gpui::test]
fn phone_confirmation_waits_and_authorized_errors_allow_retry(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.set_entries_for_test(vec![cached_directory()]);
        let mut state = page.remote_file_states[0].clone();
        state.auth_status = "waiting_phone_confirm".into();
        state.last_error = Some("请在手机上确认文件访问请求".into());
        let id = state.device_id.clone();
        let current = page.request_generation;
        assert!(page.apply_connection_snapshot(current, &id, Ok(vec![state]), false, cx));
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-connection-hint").is_some());
    assert!(cx.debug_bounds("rf-retry").is_none());
    page.update(cx, |page, cx| {
        let mut state = page.remote_file_states[0].clone();
        state.auth_status = "authorized".into();
        state.mount_ready = true;
        state.last_error = Some("手机文件服务连接已断开，请重新连接".into());
        let id = state.device_id.clone();
        let current = page.request_generation;
        assert!(!page.apply_connection_snapshot(current, &id, Ok(vec![state]), false, cx));
        assert_eq!(page.request_generation, current);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-connection-hint").is_some());
    assert!(cx.debug_bounds("rf-retry").is_some());
}

#[gpui::test]
fn smb_522_with_synced_index_reloads_and_renders_hint_above_directory(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let (page, cx) = open_page(&backend, cx);
    let generation = page.update(cx, |page, cx| {
        let mut waiting = page.remote_file_states[0].clone();
        waiting.auth_status = "waiting_phone_confirm".into();
        waiting.last_error = Some("请在手机上确认文件访问请求".into());
        let id = waiting.device_id.clone();
        let current = page.request_generation;
        assert!(page.apply_connection_snapshot(current, &id, Ok(vec![waiting.clone()]), false, cx));

        // SMB 初始化返回 522 但索引已同步完成，应自动触发一次目录刷新而非停留在空页。
        let mut smb_failed = waiting;
        smb_failed.auth_status = "rejected(522)".into();
        smb_failed.indexed_file_count = 42;
        smb_failed.last_error = Some(crate::i18n::errors::REMOTE_FILE_SMB_INIT_FAILED.into());
        assert!(!page.apply_connection_snapshot(current, &id, Ok(vec![smb_failed]), false, cx));
        assert_eq!(page.request_generation, current + 1);
        page.set_entries_for_test(vec![cached_directory()]);
        page.remote_file_loading = false;
        cx.notify();
        current
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let hint = cx.debug_bounds("rf-connection-hint").unwrap();
    let row = cx.debug_bounds("rf-rename-0").unwrap();
    assert!(hint.bottom() <= row.top());
    assert!(cx.debug_bounds("rf-retry").is_some());
    page.read_with(cx, |page, _| {
        assert_eq!(page.request_generation, generation + 1);
    });
}

#[gpui::test]
fn connection_watch_ignores_stale_results_and_stops_on_timeout(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        let first = page.remote_file_states[0].clone();
        let generation = page.request_generation;
        let mut second = first.clone();
        second.device_id = "fixture-tablet".into();
        page.remote_file_states.push(second.clone());
        page.remote_file_device_id = Some(second.device_id.clone());
        let old_id = first.device_id.as_str();
        assert!(!page.apply_connection_snapshot(generation, old_id, Ok(vec![]), false, cx));
        assert_eq!(page.remote_file_states[0], first);
        page.on_deactivate(cx);
        let id = second.device_id.clone();
        assert!(!page.apply_connection_snapshot(generation, &id, Ok(vec![]), false, cx));
        assert_eq!(page.remote_file_states[1], second);
        let current = page.request_generation;
        assert!(!page.apply_connection_snapshot(current, &id, Ok(vec![second]), true, cx));
        assert!(page.remote_file_states[1]
            .last_error
            .as_deref()
            .unwrap()
            .contains("超时"));
        assert!(!connection::pending(&page.remote_file_states[1]));
    });
}

fn cached_directory() -> crate::application_api::RemoteFileEntry {
    crate::application_api::RemoteFileEntry {
        name: "示例目录".into(),
        path: "/sdcard/示例目录".into(),
        parent_path: "/sdcard".into(),
        is_dir: true,
        size: 0,
        category: RemoteFileCategory::All,
        mirror_resource_url: None,
        local_cache_path: None,
    }
}

#[gpui::test]
fn add_menu_stays_aligned_and_blocks_clicks_on_other_controls(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.set_entries_for_test(vec![cached_directory()]);
        cx.notify();
    });
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    cx.simulate_resize(initial);
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-upload").is_none());
    assert!(cx.debug_bounds("rf-mkdir").is_none());
    click("rf-add", cx);
    for size in [minimum, gpui::size(px(1200.0), initial.height)] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let menu = cx.debug_bounds("rf-add-menu").unwrap();
        let add = cx.debug_bounds("rf-add").unwrap();
        assert_eq!(menu.right(), cx.debug_bounds("page-tools").unwrap().right());
        assert!(menu.top() > add.bottom() && menu.left() < add.left());
        assert!(menu.bottom() <= cx.debug_bounds("rf-rename-0").unwrap().top());
        let upload = cx.debug_bounds("rf-upload").unwrap();
        let folder = cx.debug_bounds("rf-mkdir").unwrap();
        assert!(menu.top() < upload.top() && upload.bottom() < folder.top());
        assert!(folder.bottom() < menu.bottom());
    }
    click("rf-device-scope-btn", cx);
    assert!(cx.debug_bounds("rf-add-menu").is_none());
    assert!(cx.debug_bounds("page-scope-menu").is_none());
    click("rf-device-scope-btn", cx);
    assert!(cx.debug_bounds("page-scope-menu").is_some());
    click("rf-add", cx);
    page.read_with(cx, |page, _| assert!(!page.has_open_popover()));
    click("rf-add", cx);
    page.update_in(cx, |page, window, cx| {
        assert!(page.focus_search(window, cx));
        assert!(!page.has_open_popover());
        assert!(page
            .remote_file_search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window));
    });
}

#[gpui::test]
fn add_menu_opens_file_picker_or_edits_folder_in_current_directory(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.remote_file_current_path = "/sdcard/示例".into();
        cx.notify();
    });
    cx.run_until_parked();
    click("rf-add", cx);
    click("rf-upload", cx);
    assert!(cx.debug_bounds("rf-add-menu").is_none());
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple && !options.directories);
        None
    });
    cx.run_until_parked();

    click("rf-add", cx);
    click("rf-mkdir", cx);
    assert!(cx.debug_bounds("rf-add-menu").is_none());
    page.update_in(cx, |page, window, cx| {
        assert!(matches!(
            &page.name_edit,
            Some(NameEdit::Create { device, parent })
                if device == "fixture-phone" && parent == "/sdcard/示例"
        ));
        assert!(page.name_input.read(cx).focus_handle(cx).is_focused(window));
    });
    click("rf-add", cx);
    page.update_in(cx, |page, window, cx| {
        assert!(page.handle_escape(window, cx));
        assert!(!page.has_open_popover());
        assert!(page.name_edit.is_some());
    });
    cx.run_until_parked();
    click("rf-add", cx);
    click("rf-mkdir", cx);
    assert!(cx.debug_bounds("rf-add-menu").is_none());
    assert!(cx.debug_bounds("rf-name-cancel").is_none());
}

#[gpui::test]
fn no_eligible_devices_disables_add_and_drop_zone(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (pane, cx) = cx.add_window_view(|_, cx| {
        FilePane(cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            RemoteFilesView::new(services, cx)
        }))
    });
    let page = pane.read_with(cx, |pane, _| pane.0.clone());
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    // 无可选设备时点击「+」不会展开添加菜单，正文也不挂载拖放目标提示。
    click("rf-add", cx);
    assert!(cx.debug_bounds("rf-add-menu").is_none());
    assert!(cx.debug_bounds("rf-drop-target-banner").is_none());

    // 即使先前菜单处于打开态，无设备时也会自动收起。
    page.update(cx, |page, cx| {
        page.toolbar_menu = Some(ToolbarMenu::Add);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-add-menu").is_none());

    // 向禁用状态的拖放区投递外部文件不会触发上传。
    let drop_center = cx.debug_bounds("page-body").unwrap().center();
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: drop_center,
        paths: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Submit {
        position: drop_center,
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        assert!(page.busy_message(cx).is_none());
        assert!(page.last_upload_report.is_none());
    });
}

#[gpui::test]
fn category_view_shows_upload_target_dir_and_resets_to_root(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.remote_file_current_path = "/sdcard/DCIM/Camera".into();
        page.remote_file_category = Some(RemoteFileCategory::Image);
        cx.notify();
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    assert!(cx.debug_bounds("rf-upload-target-dir").is_some());
    assert!(cx.debug_bounds("rf-reset-upload-root").is_some());
    assert!(cx.debug_bounds("rf-drop-target-banner").is_some());

    // 点击切回根目录后，上传目标重置为 /sdcard 且保留当前分类筛选。
    click("rf-reset-upload-root", cx);
    page.read_with(cx, |page, _| {
        assert_eq!(page.remote_file_current_path, "/sdcard");
        assert_eq!(page.remote_file_category, Some(RemoteFileCategory::Image));
    });
    assert!(cx.debug_bounds("rf-upload-target-dir").is_some());
    assert!(cx.debug_bounds("rf-reset-upload-root").is_none());
}

#[gpui::test]
fn remote_upload_picker_is_revoked_even_when_the_final_owner_is_unchanged(cx: &mut TestAppContext) {
    use crate::application_api::events::Domain;

    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    let file = tempfile::NamedTempFile::new().unwrap();
    page.update(cx, |page, cx| {
        page.pick_and_upload_remote_file("example-phone".into(), cx);
    });
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.identity_revision += 2;
        });
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| page.set_busy_message(Some("新任务".into()), cx));
    cx.simulate_path_prompt_response(|_| Some(vec![file.path().to_owned()]));
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        assert!(page.last_upload_report.is_none());
        assert_eq!(page.busy_message(cx).as_deref(), Some("新任务"));
    });
}

#[gpui::test]
fn upload_batch_report_handles_all_failed_and_partial_failure_with_retry(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let (page, cx) = open_page(&backend, cx);
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    // 1. 全部失败：绝不提示「已上传 0 个文件」，并展示失败原因与重试入口。
    page.update(cx, |page, cx| {
        page.apply_upload_batch_result(
            "fixture-phone".into(),
            "示例手机".into(),
            "/sdcard/示例".into(),
            0,
            vec![
                (PathBuf::from("/tmp/example-a.txt"), "磁盘空间不足".into()),
                (PathBuf::from("/tmp/example-b.txt"), "连接断开".into()),
            ],
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-upload-report").is_some());
    assert!(cx.debug_bounds("rf-upload-retry").is_some());
    assert!(cx.debug_bounds("rf-upload-report-close").is_some());
    page.read_with(cx, |page, cx| {
        let msg = page.feedback.read(cx).message().unwrap_or_default();
        assert!(!msg.contains("已上传 0 个文件"), "不应提示已上传 0 个文件: {msg}");
        assert!(msg.contains("上传失败（共 2 个文件）：磁盘空间不足"), "{msg}");
    });

    // 2. 部分失败：展示成功数、失败数与首条失败原因，并保留失败项重试按钮。
    page.update(cx, |page, cx| {
        page.apply_upload_batch_result(
            "fixture-phone".into(),
            "示例手机".into(),
            "/sdcard/示例".into(),
            2,
            vec![(PathBuf::from("/tmp/example-c.txt"), "权限不足".into())],
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-upload-report").is_some());
    assert!(cx.debug_bounds("rf-upload-retry").is_some());
    page.read_with(cx, |page, cx| {
        let msg = page.feedback.read(cx).message().unwrap_or_default();
        assert!(msg.contains("已上传 2 个文件，1 个失败：权限不足"), "{msg}");
    });

    // 3. 点击关闭按钮清除上传结果条。
    click("rf-upload-report-close", cx);
    assert!(cx.debug_bounds("rf-upload-report").is_none());
    page.read_with(cx, |page, _| {
        assert!(page.last_upload_report.is_none());
    });

    // 4. 全部成功自动清理旧报告并提示成功数与目标目录。
    page.update(cx, |page, cx| {
        page.apply_upload_batch_result(
            "fixture-phone".into(),
            "示例手机".into(),
            "/sdcard/示例".into(),
            0,
            vec![(PathBuf::from("/tmp/example-d.txt"), "超时".into())],
            cx,
        );
        page.apply_upload_batch_result(
            "fixture-phone".into(),
            "示例手机".into(),
            "/sdcard/示例".into(),
            2,
            Vec::new(),
            cx,
        );
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rf-upload-report").is_none());
    page.read_with(cx, |page, cx| {
        assert!(page.last_upload_report.is_none());
        let msg = page.feedback.read(cx).message().unwrap_or_default();
        assert_eq!(msg, "已上传 2 个文件至 /sdcard/示例");
    });
}
