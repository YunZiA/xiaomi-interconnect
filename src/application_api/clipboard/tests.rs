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
        client.test_runtime().enqueue_record(crate::host::storage::ClipboardRecord {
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

#[test]
fn history_page_enforces_16mib_byte_budget_for_browse_and_search() {
    let backend = TestBackend::new();
    let client = &backend.client;
    let payload_size = 3_500_000usize; // 3.5 MiB * 6 = 21 MiB > 16 MiB 单页预算
    let padding = "x".repeat(payload_size);
    for idx in 1..=6 {
        client
            .test_runtime()
            .enqueue_record(crate::host::storage::ClipboardRecord {
                id: 0,
                content: format!("budget-marker-{idx:02}-{padding}"),
                mime_type: "text/plain".into(),
                is_across_devices: false,
                source_device_id: None,
                source_device_name: None,
                source_device_type: None,
                created_at_ms: chrono::Utc::now().timestamp_millis(),
                is_favorite: false,
            })
            .unwrap();
    }

    // 1. 非搜索顺序浏览分页：每页最多 4 条（~14 MiB <= 16 MiB），剩余 2 条通过游标续页返回。
    let first = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: String::new(),
                ascending: false,
            },
            after: None,
            offset: 0,
            limit: 64,
        })
        .unwrap();
    assert_eq!(first.history.len(), 4);
    assert!(first.history_more);

    let second = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: String::new(),
                ascending: false,
            },
            after: first.history.last().map(|item| item.id),
            offset: first.history.len(),
            limit: 64,
        })
        .unwrap();
    assert_eq!(second.history.len(), 2);
    assert!(!second.history_more);

    // 2. 搜索分支分页：同样遵守 16 MiB 累计正文预算并可通过游标续页。
    let search_first = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: "budget-marker".into(),
                ascending: false,
            },
            after: None,
            offset: 0,
            limit: 64,
        })
        .unwrap();
    assert_eq!(search_first.history.len(), 4);
    assert!(search_first.history_more);

    let search_second = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: "budget-marker".into(),
                ascending: false,
            },
            after: search_first.history.last().map(|item| item.id),
            offset: search_first.history.len(),
            limit: 64,
        })
        .unwrap();
    assert_eq!(search_second.history.len(), 2);
    assert!(!search_second.history_more);
}

#[test]
fn history_page_budgets_json_escaped_size_for_control_characters() {
    let backend = TestBackend::new();
    let client = &backend.client;
    // 单条原始正文 3 MiB 控制字符（4 条共 12 MiB < 16 MiB），经 JSON `\u0001` 转义后单条约 18 MiB，
    // 若不计转义合并 4 条将达 ~72 MiB > 64 MiB IPC 帧上限。
    let ctrl_payload = "\x01".repeat(3_000_000);
    for idx in 1..=4 {
        client
            .test_runtime()
            .enqueue_record(crate::host::storage::ClipboardRecord {
                id: 0,
                content: format!("ctrl-escape-{idx:02}-{ctrl_payload}"),
                mime_type: "text/plain".into(),
                is_across_devices: false,
                source_device_id: None,
                source_device_name: None,
                source_device_type: None,
                created_at_ms: chrono::Utc::now().timestamp_millis(),
                is_favorite: false,
            })
            .unwrap();
    }

    // 1. 顺序浏览分支：按 JSON 转义后体积每页仅放 1 条，且单页 JSON 严格小于 IPC 64 MiB 上限。
    let mut after = None;
    let mut seen = 0usize;
    loop {
        let page = client
            .clipboard()
            .history_page(HistoryRead {
                query: HistoryQuery::Clipboard {
                    filter: HistoryFilter::All,
                    search: String::new(),
                    ascending: false,
                },
                after,
                offset: seen,
                limit: 64,
            })
            .unwrap();
        assert_eq!(page.history.len(), 1);
        let encoded_len = serde_json::to_vec(&page).unwrap().len();
        assert!(
            encoded_len < crate::ipc::framing::MAX_FRAME_BYTES,
            "单页 JSON 体积 {encoded_len} 超过 IPC 帧上限"
        );
        seen += page.history.len();
        after = page.history.last().map(|item| item.id);
        if !page.history_more {
            break;
        }
    }
    assert_eq!(seen, 4);

    // 2. 搜索分支：同样按 JSON 转义后体积分页且每页小于 64 MiB 上限。
    let mut after = None;
    let mut seen_search = 0usize;
    loop {
        let page = client
            .clipboard()
            .history_page(HistoryRead {
                query: HistoryQuery::Clipboard {
                    filter: HistoryFilter::All,
                    search: "ctrl-escape".into(),
                    ascending: false,
                },
                after,
                offset: seen_search,
                limit: 64,
            })
            .unwrap();
        assert_eq!(page.history.len(), 1);
        let encoded_len = serde_json::to_vec(&page).unwrap().len();
        assert!(encoded_len < crate::ipc::framing::MAX_FRAME_BYTES);
        seen_search += page.history.len();
        after = page.history.last().map(|item| item.id);
        if !page.history_more {
            break;
        }
    }
    assert_eq!(seen_search, 4);
}
