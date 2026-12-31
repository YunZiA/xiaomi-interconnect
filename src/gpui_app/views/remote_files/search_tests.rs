//! 远程文件搜索框防抖、回车立即触发与取消路径回归测试。

use std::time::Duration;

use super::*;
use crate::application_api::{events::Domain, AppSnapshot, RemoteDeviceFileState};
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{TestAppContext, VisualTestContext};

struct SearchPane(Entity<RemoteFilesView>);

impl Render for SearchPane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

fn open_search_page<'a>(
    cx: &'a mut TestAppContext,
) -> (TestBackend, Entity<RemoteFilesView>, &'a mut VisualTestContext) {
    let backend = TestBackend::new();
    // 关闭测试后端，使异步搜索在首轮 poll 即返回取消且不引入外部线程唤醒干扰确定性时钟。
    backend.client.system().shutdown();
    let (pane, cx) = cx.add_window_view(|_, cx| {
        SearchPane(cx.new(|cx| {
            let services =
                ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
            let mut view = RemoteFilesView::new(services, cx);
            view.remote_file_device_id = Some("fixture-phone".into());
            view.remote_file_states.push(RemoteDeviceFileState {
                device_id: "fixture-phone".into(),
                device_name: "示例手机".into(),
                reachable: true,
                mount_ready: true,
                auth_status: "authorized".into(),
                indexed_file_count: 10,
                storage_info: Vec::new(),
                last_error: None,
            });
            view.remote_file_states.push(RemoteDeviceFileState {
                device_id: "fixture-tablet".into(),
                device_name: "示例平板".into(),
                reachable: true,
                mount_ready: true,
                auth_status: "authorized".into(),
                indexed_file_count: 5,
                storage_info: Vec::new(),
                last_error: None,
            });
            view
        }))
    });
    let page = pane.read_with(cx, |pane, _| pane.0.clone());
    (backend, page, cx)
}

fn type_search(page: &Entity<RemoteFilesView>, text: &str, cx: &mut VisualTestContext) {
    let input = page.read_with(cx, |page, _| page.remote_file_search_input.clone());
    input.update(cx, |input, cx| input.set_text(text.to_string(), cx));
    cx.run_until_parked();
}

fn submit_search(page: &Entity<RemoteFilesView>, cx: &mut VisualTestContext) {
    let input = page.read_with(cx, |page, _| page.remote_file_search_input.clone());
    input.update(cx, |input, cx| {
        cx.emit(TextInputEvent::Submitted(input.text()));
    });
    cx.run_until_parked();
}

#[gpui::test]
fn consecutive_typing_debounces_to_single_final_search(cx: &mut TestAppContext) {
    let (_backend, page, cx) = open_search_page(cx);

    type_search(&page, "r", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(80));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.dispatched_searches.is_empty());
        assert!(page.pending_search_task.is_some());
    });

    type_search(&page, "re", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(80));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.dispatched_searches.is_empty());
    });

    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(SEARCH_DEBOUNCE - Duration::from_millis(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.dispatched_searches.is_empty());
    });

    cx.background_executor
        .advance_clock(Duration::from_millis(2));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert_eq!(
            page.dispatched_searches,
            vec![("fixture-phone".to_string(), "rep".to_string())]
        );
        assert!(page.pending_search_task.is_none());
    });
}

#[gpui::test]
fn submit_cancels_pending_debounce_and_searches_immediately_once(cx: &mut TestAppContext) {
    let (_backend, page, cx) = open_search_page(cx);

    type_search(&page, "r", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    type_search(&page, "re", cx);
    submit_search(&page, cx);

    page.read_with(cx, |page, _| {
        assert_eq!(
            page.dispatched_searches,
            vec![("fixture-phone".to_string(), "re".to_string())]
        );
        assert!(page.pending_search_task.is_none());
    });

    // 原先的防抖定时器已被取消，即使推进足够长的时间也不应重复触发搜索。
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert_eq!(page.dispatched_searches.len(), 1);
    });
}

#[gpui::test]
fn clearing_input_switching_device_deactivating_and_reset_cancel_pending_search(
    cx: &mut TestAppContext,
) {
    let (_backend, page, cx) = open_search_page(cx);

    // 1. 清空输入立即取消防抖任务并恢复目录刷新，不发出搜索。
    let gen_before_clear = page.read_with(cx, |page, _| page.request_generation);
    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    type_search(&page, "", cx);
    page.read_with(cx, |page, _| {
        assert!(page.pending_search_task.is_none());
        assert!(page.dispatched_searches.is_empty());
        assert!(page.request_generation > gen_before_clear);
    });
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.dispatched_searches.is_empty());
    });

    // 2. 切换设备取消待发防抖搜索。
    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.select_remote_file_device("fixture-tablet".into(), cx);
    });
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.dispatched_searches.is_empty());
        assert_eq!(
            page.remote_file_device_id.as_deref(),
            Some("fixture-tablet")
        );
    });

    // 3. 离开页面取消待发防抖搜索。
    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.on_deactivate(cx);
    });
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.pending_search_task.is_none());
        assert!(page.dispatched_searches.is_empty());
    });

    // 4. Esc 清空搜索框取消待发防抖搜索。
    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        assert!(page.handle_escape(window, cx));
    });
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.pending_search_task.is_none());
        assert!(page.dispatched_searches.is_empty());
    });

    // 5. 身份修订号变化取消待发防抖搜索。
    type_search(&page, "rep", cx);
    cx.background_executor
        .advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.identity_revision += 1;
        });
    });
    cx.background_executor
        .advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.pending_search_task.is_none());
        assert!(page.dispatched_searches.is_empty());
    });
}
