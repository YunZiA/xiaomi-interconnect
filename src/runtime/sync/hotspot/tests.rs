//! 模拟一次被拒绝的热点请求，验证身份切换等待业务线程退出时的重试边界。

use super::*;
use crate::runtime::service_bus::ServiceStopToken;
use crate::services::clipboard::history::OutboundClipboardHistory;
use interconnect_core::sdk::protocol::session_registry::PluginRoutes;
use std::{sync::mpsc, time::Duration};

#[test]
fn hotspot_retry_obeys_generation_without_waiting_for_shutdown_locks() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open_for_test(dir.path()).unwrap();
    let install = |id| {
        let stop = ServiceStopToken::default();
        let p2p = runtime.build_p2p_client(stop.clone(), Arc::new(OutboundClipboardHistory::new()));
        let generation = Arc::new(ServiceGeneration::new(id, stop, None, p2p));
        runtime.transport.install_generation(generation.clone());
        generation
    };
    let old = install(1);
    let current = install(2);
    let hotspot = &runtime.plugin_host.hotspot;
    let (token, payload) = hotspot.begin_open("EXAMPLE_PHONE", "EXAMPLE_PEER", 0, 2);
    let routes = PluginRoutes::default();
    let route = routes.register(&token.peer, "LyraAccountApService");
    let sender = route.sender();
    let receipt = sender.send_tracked(payload).unwrap();
    assert!(hotspot.bind_wlan_delivery(&token, sender.lease_id(), receipt, 0x30));
    hotspot.record_logical_channel_failure(
        &token.peer, Some(sender.lease_id().key()), 0x30, Some(52019), "示例拒绝".into(),
    );
    sender.close();
    drop(route);

    runtime.reconcile_hotspot(&old);
    assert_eq!(hotspot.device_state(&token.target).unwrap().phase, HotspotPhase::Opening);
    let completed = std::thread::scope(|scope| {
        let _account = runtime.account.credential_update.lock().unwrap();
        let _inbound = runtime.transport.xiaomi_inbound.lock().unwrap();
        let (done, wait) = mpsc::channel();
        let owner = runtime.clone();
        scope.spawn(move || {
            owner.reconcile_hotspot(&current);
            let _ = done.send(());
        });
        // 超时后先释放两把锁，确保回归时也能退出测试线程并报告失败。
        wait.recv_timeout(Duration::from_secs(3))
    });
    completed.expect("热点重试等待了关闭服务所持有的锁");
    let state = hotspot.device_state(&token.target).unwrap();
    assert_eq!(state.phase, HotspotPhase::Failed);
    assert_eq!(state.route_status, Some(52019));
    runtime.shutdown_daemon_runtime();
}
