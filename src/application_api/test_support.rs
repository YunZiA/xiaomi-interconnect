//! 测试使用隔离的数据目录，不启动发现服务，不读取账号凭据。

use super::AppClient;
pub(crate) use super::remote_file::StorageInfo;
pub(crate) use crate::continuity::netbus::options::screen_state;

pub(crate) struct TestBackend {
    pub(crate) client: AppClient,
    directory: std::path::PathBuf,
}

impl TestBackend {
    pub(crate) fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("app-test-{}", uuid::Uuid::new_v4()));
        Self::open(directory)
    }

    /// 为需要核对账号代次的回调安装虚构凭据，不启动发现或云同步。
    pub(crate) fn with_cloud_account(uid: &str) -> Self {
        use crate::continuity::identity::account::{ServiceToken, XIAOMI_ACCOUNT_SID};
        let backend = Self::new();
        let token = ServiceToken {
            sid: XIAOMI_ACCOUNT_SID.into(),
            user_id: uid.into(),
            service_token: "example-service".into(),
            c_user_id: "example-user".into(),
            ssecurity: "example-security".into(),
            pass_token: Some("example-pass".into()),
            user_name: Some("示例".into()),
        };
        backend
            .client
            .test_runtime()
            .install_credential(token, false)
            .unwrap();
        backend
    }

    fn open(directory: std::path::PathBuf) -> Self {
        let runtime = crate::runtime::Runtime::open_for_test(&directory).expect("打开测试运行时");
        let mut client = AppClient::new(runtime);
        client.recent_app_queries = Some(Default::default());
        Self { client, directory }
    }

    pub(crate) fn recent_app_queries(&self) -> Vec<String> {
        self.client
            .recent_app_queries
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .clone()
    }

    pub(crate) fn seed_diagnostic_logs(&self) {
        crate::host::logging::tests::write_example(&self.directory);
    }

    pub(crate) fn with_histories(persistent: bool) -> Self {
        let directory = std::env::temp_dir().join(format!("app-test-{}", uuid::Uuid::new_v4()));
        let mut config = crate::host::config::AppConfig::load_readonly(&directory);
        config.max_history = 256;
        config.persist_clipboard_history = persistent;
        config.save().unwrap();
        let items: Vec<_> = (1..=100).rev().map(|id| {
            let peer = if id <= 70 { "fixture-a" } else { "fixture-b" };
            serde_json::json!({
                "id": id, "package_name": "example.fixture", "category": "",
                "title": format!("示例通知 {id}"), "content": format!("message-{id:03}"),
                "verify_code": "", "device_name": peer, "peer_id": peer, "timestamp_ms": 0,
            })
        }).collect();
        std::fs::write(directory.join("notification_history.json"), serde_json::to_vec(&items).unwrap()).unwrap();
        let backend = Self::open(directory);
        for index in 1..=128 {
            backend.insert_clip(index);
        }
        backend
    }

    pub(crate) fn insert_clip(&self, index: usize) {
        self.client.test_runtime().enqueue_record(crate::host::storage::ClipboardRecord {
            id: 0, content: format!("sample-{index:03}"), mime_type: "text/plain".into(),
            is_across_devices: index <= 10, source_device_id: Some("fixture-a".into()),
            source_device_name: Some("示例设备".into()), source_device_type: None,
            created_at_ms: chrono::Utc::now().timestamp_millis(), is_favorite: index == 1,
        }).unwrap();
    }

    pub(crate) fn set_notifications(&self, enabled: bool) {
        self.client
            .test_runtime()
            .set_notifications_enabled(enabled)
            .unwrap();
    }

    pub(crate) fn initial(&self) -> super::AppSnapshot {
        self.client.fetch_snapshot()
    }

    pub(crate) fn read_count(&self, domain: super::events::Domain) -> usize {
        self.client.reads[domain as usize].load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn progress(&self, task: &str, bytes: i64) {
        self.client.test_runtime().file_transfer.report_external_progress(
            task,
            "fixture.txt",
            bytes,
            10000,
            false,
        );
    }
}

impl Drop for TestBackend {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn file_query_after_shutdown_is_cancelled_on_first_poll() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let files = backend.client.remote_file();
    let mut request = std::pin::pin!(files.status());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(
        request.as_mut().poll(&mut cx),
        Poll::Ready(Err(super::AppError::Cancelled))
    ));
}

#[tokio::test]
async fn typed_app_client_enforces_settings_validation_and_disabled_service_policy() {
    use super::{events::Domain, AppError};
    let backend = TestBackend::new();
    let client = &backend.client;
    let settings = client.subscribe(Domain::Settings);
    let history = client.subscribe(Domain::Clipboard);
    client
        .settings()
        .set_device_name("fixture-desktop".into())
        .await
        .unwrap();
    assert!(settings.pending());
    assert!(!history.pending());

    let call = |method, params| client.test_runtime().dispatch_daemon_value(method, params);
    let snapshot = call("ui.full_snapshot", serde_json::json!({}))
        .result
        .unwrap();
    assert_eq!(snapshot["local_device_name"], "fixture-desktop");

    // 强类型入口校验非法设备名与总开关门禁。
    assert_eq!(
        client
            .settings()
            .set_device_name(" ".into())
            .await
            .unwrap_err(),
        AppError::from_code("invalid_device_name")
    );
    client
        .settings()
        .set_cross_device_flow_enabled(false)
        .await
        .unwrap();
    assert_eq!(
        client
            .ring()
            .start("fixture-peer".into(), "fixture-phone".into())
            .await,
        Err(AppError::ServiceDisabled)
    );

    // JSON v1 写方法全部返回 unsupported_method 且不触发领域变更通知。
    let notifications = client.subscribe(Domain::Notification);
    let transfers = client.subscribe(Domain::Transfer);
    for (method, params) in [
        ("config.device_name.set", serde_json::json!({"device_name": " "})),
        ("ringfind.start", serde_json::json!({})),
        ("notify_trans.clear", serde_json::json!({})),
        ("mishare.clear_transfers", serde_json::json!({})),
        ("service.start", serde_json::json!({})),
        ("runtime.shutdown", serde_json::json!({})),
    ] {
        let response = call(method, params);
        assert!(!response.ok, "{method}");
        assert_eq!(response.error.unwrap().code, "unsupported_method", "{method}");
    }
    assert!(!notifications.pending());
    assert!(!transfers.pending());

    // 强类型清空入口各自精确通知对应领域。
    client.notification().clear().await.unwrap();
    assert!(notifications.pending());
    assert!(!transfers.pending());
    client.transfer().clear().await.unwrap();
    assert!(transfers.pending());

    client.system().shutdown();
    assert_eq!(client.device().refresh().await, Err(AppError::Cancelled));
    let closed = call("service.snapshot", serde_json::json!({}));
    assert!(!closed.ok);
    assert_eq!(closed.error.unwrap().code, "runtime_closed");
}

#[tokio::test]
async fn in_process_and_ipc_app_clients_share_business_gates_and_snapshot_state() {
    use super::AppError;
    use crate::ipc::{IpcClient, IpcServer, protocol::ClientRole};
    use std::sync::Arc;

    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = std::path::PathBuf::from(format!("/tmp/xi-dual-{hex}"));
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = crate::runtime::Runtime::open_for_test(&dir).unwrap();
    let server = IpcServer::start(Arc::clone(&runtime), Arc::new(|| {}), Arc::new(|| {})).unwrap();
    let ipc = IpcClient::connect(&dir, ClientRole::Ui).await.unwrap();

    let in_process = AppClient::new(Arc::clone(&runtime));
    let remote = AppClient::from_ipc(Arc::clone(&ipc));

    // 双模式设置写入与只读诊断快照保持一致。
    remote
        .settings()
        .set_device_name("fixture-dual".into())
        .await
        .unwrap();
    assert_eq!(in_process.settings().snapshot().device_name, "fixture-dual");
    assert_eq!(remote.settings().snapshot().device_name, "fixture-dual");
    let snapshot = runtime
        .dispatch_daemon_value("ui.full_snapshot", serde_json::json!({}))
        .result
        .unwrap();
    assert_eq!(snapshot["local_device_name"], "fixture-dual");

    // 双模式业务门禁（关闭跨设备流转总开关）返回一致的 AppError::ServiceDisabled。
    in_process
        .settings()
        .set_cross_device_flow_enabled(false)
        .await
        .unwrap();
    assert_eq!(
        in_process
            .ring()
            .start("fixture-peer".into(), "fixture-phone".into())
            .await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        remote
            .ring()
            .start("fixture-peer".into(), "fixture-phone".into())
            .await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        in_process.mirror().open_screen("fixture-peer".into(), None).await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        remote.mirror().open_screen("fixture-peer".into(), None).await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        in_process.hotspot().set_enabled("fixture-peer".into(), true).await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        remote.hotspot().set_enabled("fixture-peer".into(), true).await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        in_process.remote_file().connect("fixture-peer").await,
        Err(AppError::ServiceDisabled)
    );
    assert_eq!(
        remote.remote_file().connect("fixture-peer").await,
        Err(AppError::ServiceDisabled)
    );

    drop(remote);
    drop(ipc);
    server.stop();
    drop(server);
    drop(in_process);
    runtime.shutdown_daemon_runtime();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clearing_one_notification_source_includes_unloaded_rows_and_keeps_other_devices() {
    use super::{HistoryQuery, HistoryRead, HISTORY_PAGE_SIZE};
    let backend = TestBackend::with_histories(true);
    let api = backend.client.notification();
    let read = || HistoryRead {
        query: HistoryQuery::Notifications { ids: None, search: String::new() },
        after: None, offset: 0, limit: HISTORY_PAGE_SIZE,
    };
    let first = api.history_page(read()).unwrap();
    assert_eq!(first.notifications.len(), 64);
    let mut next = read();
    next.after = first.notifications.last().map(|row| row.id);
    let second = api.history_page(next).unwrap();
    assert_eq!(second.notifications.len(), 36);
    assert!(first.notification_sources.shares_storage(&second.notification_sources));
    assert!(first.notification_sources.shares_storage(&backend.initial().notification_sources));
    let ids: Vec<_> = first.notification_sources.iter()
        .filter(|source| source.peer_id == "fixture-a").map(|source| source.id).collect();
    assert_eq!(ids.len(), 70);
    api.delete(ids).await.unwrap();
    let remaining = api.history_page(read()).unwrap();
    assert!(!first.notification_sources.shares_storage(&remaining.notification_sources));
    assert_eq!(first.notification_sources.len(), 100);
    assert_eq!(remaining.notifications.len(), 30);
    assert!(remaining.notifications.iter().all(|row| row.peer_id == "fixture-b"));
    assert!(!remaining.notifications_more);
}

#[tokio::test]
async fn typed_rename_preserves_files_and_relocates_nested_mount_entries() {
    use std::fs;
    let backend = TestBackend::new();
    let id = "fixture-peer";
    let root = backend.directory.join("mount");
    fs::create_dir_all(root.join("folder/sub")).unwrap();
    fs::write(root.join("folder/sub/old.txt"), b"fixture-original").unwrap();
    fs::write(root.join("folder/sub/busy.txt"), b"fixture-other").unwrap();
    let service = &backend.client.test_runtime().plugin_host.remote_file;
    service.bind_test_mount(id, &root);
    for dir in ["/sdcard", "/sdcard/folder", "/sdcard/folder/sub"] {
        service.list_directory(id, dir).unwrap();
    }
    let src = "/sdcard/folder/sub/old.txt";
    service.ingest_search_result_json(id, &serde_json::json!([{"path":src}]).to_string()).unwrap();
    let api = backend.client.remote_file();
    assert_eq!(
        api.rename(id.into(), src.into(), "/sdcard/folder/sub/busy.txt".into()).await,
        Err(super::AppError::FileAlreadyExists)
    );
    assert_eq!(fs::read(root.join("folder/sub/busy.txt")).unwrap(), b"fixture-other");
    assert_eq!(fs::read(root.join("folder/sub/old.txt")).unwrap(), b"fixture-original");
    assert_eq!(service.search_files(id, "old.txt").len(), 1);
    api.rename(id.into(), src.into(), "/sdcard/folder/sub/新 文件.zip".into()).await.unwrap();
    assert!(!root.join("folder/sub/old.txt").exists());
    assert!(service.search_files(id, "old.txt").is_empty());
    api.rename(id.into(), "/sdcard/folder".into(), "/sdcard/新版".into()).await.unwrap();
    assert!(!root.join("folder").exists());
    let renamed = root.join("新版/sub/新 文件.zip");
    assert_eq!(fs::read(&renamed).unwrap(), b"fixture-original");
    assert!(service.search_files(id, "/folder/").is_empty());
    let hits = service.search_files(id, "新 文件");
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.path, "/sdcard/新版/sub/新 文件.zip");
    assert_eq!(hit.id, hit.path);
    assert_eq!(hit.parent_path, "/sdcard/新版/sub");
    assert_eq!(hit.local_cache_path.as_deref().map(std::path::Path::new), Some(renamed.as_path()));
    assert_eq!(api.category(id, super::RemoteFileCategory::Archive).unwrap().len(), 1);
    // JSON v1 写命令 remote_file.rename 已裁剪，返回 unsupported_method 且不改动文件。
    let v1_response = backend.client.test_runtime().dispatch_daemon_value(
        "remote_file.rename",
        serde_json::json!({
            "device_id": id,
            "src_path": hit.path,
            "dst_path": "/sdcard/新版/sub/final.zip"
        }),
    );
    assert!(!v1_response.ok);
    assert_eq!(v1_response.error.unwrap().code, "unsupported_method");
    assert!(renamed.exists());

    // 通过强类型 AppClient 完成最终重命名并验证索引持久化。
    api.rename(
        id.into(),
        hit.path.clone(),
        "/sdcard/新版/sub/final.zip".into(),
    )
    .await
    .unwrap();
    assert!(!renamed.exists());
    assert_eq!(fs::read(root.join("新版/sub/final.zip")).unwrap(), b"fixture-original");
    let reloaded = crate::services::remote_file::RemoteFileService::new("fixture-local", &backend.directory);
    assert_eq!(reloaded.search_files(id, "final.zip").len(), 1);
    assert!(reloaded.search_files(id, "新 文件.zip").is_empty());
}

#[tokio::test]
async fn typed_rename_reports_missing_mount_and_v1_rejects_write_method() {
    let backend = TestBackend::new();
    let client = &backend.client;
    assert_eq!(
        client
            .remote_file()
            .rename(
                "fixture-peer".into(),
                "/sdcard/example.txt".into(),
                "/sdcard/renamed.txt".into(),
            )
            .await,
        Err(super::AppError::from_code("remote_file_rename_failed"))
    );
    let v1_response = client.test_runtime().dispatch_daemon_value(
        "remote_file.rename",
        serde_json::json!({
            "device_id": "fixture-peer",
            "src_path": "/sdcard/example.txt",
            "dst_path": "/sdcard/renamed.txt"
        }),
    );
    assert!(!v1_response.ok);
    assert_eq!(v1_response.error.unwrap().code, "unsupported_method");
}

#[test]
fn rejection_is_distinct_from_unconfirmed_completion_and_late_failure() {
    use super::{AppError, TransferPhase};
    let backend = TestBackend::new();
    backend.progress("fixture-task", 10000);
    let transfer = backend.client.transfer();
    assert!(!transfer.task("fixture-task").unwrap().is_complete);
    let engine = &backend.client.test_runtime().file_transfer;
    engine.mark_rejected("fixture-task", 1);
    engine.mark_failed("fixture-task", "fixture-late-failure");
    let rejected = transfer.task("fixture-task").unwrap();
    assert_eq!(rejected.phase, TransferPhase::Failed);
    assert_eq!(rejected.error, Some(AppError::TransferRejected));
    assert_eq!(rejected.phase_label(), "对端已拒绝接收");
}
