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
fn add_menu_stays_aligned_and_blocks_clicks_on_other_controls(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = open_page(&backend, cx);
    page.update(cx, |page, cx| {
        page.set_entries_for_test(vec![crate::application_api::RemoteFileEntry {
            name: "示例目录".into(),
            path: "/sdcard/示例目录".into(),
            parent_path: "/sdcard".into(),
            is_dir: true,
            size: 0,
            category: RemoteFileCategory::All,
            mirror_resource_url: None,
            local_cache_path: None,
        }]);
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
