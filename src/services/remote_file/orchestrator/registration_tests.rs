//! 控制服务未注册与数据监听尚未就绪的重试边界。

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const PEER: &str = "FEED0001";

#[test]
fn missing_control_service_stops_auto_connect_but_manual_connect_probes_again() {
    let dir = tempfile::tempdir().unwrap();
    let service = Arc::new(RemoteFileService::new("test-local", dir.path()));
    let mut plan = RemoteFileRouteOrchestrator::with_service(service.clone());
    let now = Instant::now();
    plan.request_connect_at(PEER, now);
    let control = plan.take_due_actions(now).pop().unwrap();
    plan.on_route_failed_at(
        &control.service_name,
        PEER,
        control.trust_level,
        Some(15021),
        "模拟对端诊断",
        now,
    );
    assert!(plan.has_terminal_error());
    plan.on_route_confirmed_at(&control.service_name, PEER, control.trust_level, now);
    assert!(!plan.has_pending_actions());
    let state = service.device_states().pop().unwrap();
    assert_eq!(
        state.channel_block,
        Some(RemoteFileChannelBlock::Unregistered)
    );
    assert!(!state.should_auto_connect(i64::MAX));
    let detail = state.last_error.unwrap();
    assert!(detail.contains("15021") && detail.contains("未注册"));
    assert!(!detail.contains("拒绝") && !detail.contains("模拟对端诊断"));

    let attempts = Arc::new(AtomicUsize::new(0));
    let hits = attempts.clone();
    let weak = Arc::downgrade(&service);
    service.set_connect_handler(Arc::new(move |peer| {
        hits.fetch_add(1, Ordering::Relaxed);
        let service = weak.upgrade().unwrap();
        let retry = service.device_states().pop().unwrap();
        assert_eq!(retry.channel_block, None);
        assert_eq!(retry.auth_status, "connecting");
        assert!(retry.last_error.is_none());
        service.record_channel_error(peer, "模拟本次手动重试结果");
    }));
    service.auto_connect_if_needed(PEER);
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    let err = service.connect_and_authorize(PEER).unwrap_err();
    assert_eq!(err.to_string(), "模拟本次手动重试结果");
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[test]
fn missing_data_listener_gets_one_retry_after_control_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let service = Arc::new(RemoteFileService::new("test-local", dir.path()));
    let mut plan = RemoteFileRouteOrchestrator::with_service(service.clone());
    let now = Instant::now();
    plan.request_connect_at(PEER, now);
    let control = plan.take_due_actions(now).pop().unwrap();
    plan.on_route_confirmed_at(&control.service_name, PEER, control.trust_level, now);
    for (attempt, at) in [now, now + DATA_COLD_START_RETRY_DELAY]
        .into_iter()
        .enumerate()
    {
        let actions = plan.take_due_actions(at);
        assert_eq!(actions.len(), 1);
        let data = &actions[0];
        assert_eq!(data.service_name, DISTRIBUTED_FILE_DATA_SERVICE_NAME);
        plan.on_route_failed_at(
            &data.service_name,
            PEER,
            data.trust_level,
            Some(15021),
            "",
            at,
        );
        assert_eq!(plan.has_terminal_error(), attempt == 1);
    }
    assert!(!plan.has_pending_actions());
    assert_eq!(
        service.device_states()[0].channel_block,
        Some(RemoteFileChannelBlock::Unregistered)
    );
}
