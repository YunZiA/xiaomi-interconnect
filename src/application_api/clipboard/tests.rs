use super::*;
use crate::application_api::test_support::TestBackend;
use std::sync::atomic::Ordering;

#[test]
fn indexed_search_limits_body_reads_and_preserves_source_and_cursor_matching() {
    for persistent in [false, true] {
        let backend = TestBackend::with_histories(persistent);
        let client = &backend.client;
        let page = |query: &str, filter, after, ascending| client.clipboard().history_page(HistoryRead {
            query: HistoryQuery::Clipboard { filter, search: query.into(), ascending },
            after, offset: 0, limit: 64,
        }).unwrap();
        let all = HistoryFilter::All;
        assert!(page("示例中不存在的词", all, None, false).history.is_empty());
        assert_eq!(client.search_bodies.load(Ordering::Relaxed), 0);
        let rare = page("SAMPLE-002", all, None, false);
        assert_eq!(rare.history.len(), 1);
        assert_eq!(rare.history[0].content, "sample-002");
        assert!(client.search_bodies.load(Ordering::Relaxed) < 8);
        let source = page("来自 示例设备", all, None, false);
        assert_eq!(source.history.len(), 10);
        assert_eq!(page("本机", all, None, false).history.len(), 64);
        assert_eq!(page("00", HistoryFilter::Favorites, None, false).history.len(), 1);
        let first = page("s", all, None, true);
        assert_eq!(first.history[0].content, "sample-001");
        assert!(first.history_more);
        let second = page("s", all, Some(first.history.last().unwrap().id), true);
        assert_eq!(second.history[0].content, "sample-065");
        assert_eq!(second.history.len(), 64);
        assert!(!second.history_more);
        client.runtime.enqueue_record(crate::host::storage::ClipboardRecord {
            id: 0, content: "示例/照片Ö%_😊.jpg".into(), mime_type: "image/jpeg".into(),
            is_across_devices: false, source_device_id: None, source_device_name: None,
            source_device_type: None, created_at_ms: chrono::Utc::now().timestamp_millis(),
            is_favorite: false,
        }).unwrap();
        for term in ["照", "照片", "ö%_", "%_😊", "JPG"] {
            assert_eq!(page(term, HistoryFilter::Image, None, false).history.len(), 1);
        }
        assert!(page("照片", HistoryFilter::Text, None, false).history.is_empty());
    }
}
