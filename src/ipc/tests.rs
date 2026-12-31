//! 阶段 1 完整本地 IPC 集成测试：真实 `Runtime` + `IpcServer` + `IpcClient` + `AppClient::from_ipc`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::application_api::{
    AppClient, AppError, AppResult, CloudSnapshot, HistoryFilter, HistoryQuery, HistoryRead,
    MirrorNavigation, NotificationCategory, QrCodeChallenge, QrImageFormat, QrLoginTestDriver,
    QrTestCredential, QrTestWaitDecision, QrWaitOutcome, SessionId, SettingsState, Update,
};
use crate::application_events::Domain;
use crate::host::storage::ClipboardRecord;
use crate::ipc::client::IpcClient;
use crate::ipc::framing::{read_frame, write_frame};
use crate::ipc::protocol::{
    account_rpc, cloud_rpc, system_rpc, ClientRole, RpcResponse, WireMessage,
};
use crate::ipc::server::IpcServer;
use crate::ipc::transport::IpcStream;
use crate::runtime::{runtime_build_id, Runtime};

struct IpcTestHarness {
    dir: PathBuf,
    runtime: Arc<Runtime>,
    server: Arc<IpcServer>,
    ipc: Arc<IpcClient>,
    client: AppClient,
    activated: Arc<AtomicBool>,
    shutdown_called: Arc<AtomicBool>,
}

impl IpcTestHarness {
    async fn start() -> Self {
        let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/xi-ipc-{hex}"));
        std::fs::create_dir_all(&dir).expect("创建 IPC 测试临时目录");

        let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
        let activated = Arc::new(AtomicBool::new(false));
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let act_flag = Arc::clone(&activated);
        let shut_flag = Arc::clone(&shutdown_called);

        let server = IpcServer::start(
            Arc::clone(&runtime),
            Arc::new(move || {
                act_flag.store(true, Ordering::SeqCst);
            }),
            Arc::new(move || {
                shut_flag.store(true, Ordering::SeqCst);
            }),
        )
        .expect("启动 IpcServer");

        let ipc = IpcClient::connect(&dir, ClientRole::Ui)
            .await
            .expect("连接 IpcServer");
        let client = AppClient::from_ipc(Arc::clone(&ipc));

        Self {
            dir,
            runtime,
            server,
            ipc,
            client,
            activated,
            shutdown_called,
        }
    }
}

impl Drop for IpcTestHarness {
    fn drop(&mut self) {
        self.server.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

mod diagnostics;

#[tokio::test]
async fn remote_upload_ipc_refuses_missing_and_stale_identity_before_opening_files() {
    use crate::ipc::protocol::remote_file_rpc;
    let harness = IpcTestHarness::start().await;
    let revision = harness.client.settings().snapshot().device_profile.identity_revision;
    assert_ne!(revision, 0);
    for identity_revision in [None, Some(revision + 1)] {
        let reply = harness.ipc.call_async(remote_file_rpc::Upload {
            id: "example-phone".into(),
            path: harness.dir.join("unopened.txt"),
            dir: "/sdcard".into(),
            identity_revision,
        }).await;
        assert_eq!(reply, Err(AppError::Cancelled));
    }
    assert_eq!(harness.client.settings().snapshot().device_profile.identity_revision, revision);
}

#[tokio::test]
async fn direct_send_ipc_rejects_stale_or_implicit_consent_before_opening_files() {
    use crate::application_api::{DeviceMode, MiShareSendMode, WifiDirectMode};
    let harness = IpcTestHarness::start().await;
    let settings = harness.client.settings();
    let transfer = harness.client.transfer();
    let generation = harness.client.account().generation();
    let mode = |device_mode, account_generation| MiShareSendMode::P2pOnly { device_mode, account_generation };
    let paths = vec![harness.dir.join("unopened-fixture.bin")];
    let target = Some("AABBCCDD".to_string());
    let pc = DeviceMode::XiaomiPc;
    let before = settings.snapshot().device_profile;
    assert_eq!(transfer.send_files(target.clone(), paths.clone(), mode(pc, generation + 1)).await.err(),
        Some(AppError::Cancelled));
    for (device, destination, hint) in [
        (DeviceMode::XiaomiPad, target.clone(), "身份"),
        (pc, Some("127.0.0.1".into()), "选择直连目标"),
        (pc, Some("示例手机".into()), "选择直连目标"),
    ] {
        let error = transfer.send_files(destination, paths.clone(), mode(device, generation)).await.err().unwrap();
        assert!(matches!(&error, AppError::PreconditionFailed(reason) if reason.contains(hint)), "{error:?}");
    }
    assert_eq!(transfer.send_files(None, paths.clone(), mode(pc, generation)).await.err(), Some(AppError::InvalidInput));
    assert_eq!(settings.snapshot().device_profile, before);
    settings.set_wifi_direct_mode(pc, WifiDirectMode::LanOnly).await.unwrap();
    let error = transfer.send_files(target.clone(), paths.clone(), mode(pc, generation)).await.err().unwrap();
    assert!(matches!(&error, AppError::PreconditionFailed(reason) if reason.contains("仅使用局域网")), "{error:?}");
    assert_eq!(settings.snapshot().device_profile.wifi_direct_mode, WifiDirectMode::LanOnly);
    assert_eq!(transfer.send_files(target, paths, MiShareSendMode::Auto).await.err(),
        Some(AppError::Internal("meta_failed".into())));
    assert!(transfer.list().is_empty());
}

#[tokio::test]
async fn unlock_phone_ipc_validates_target_and_routes_through_mirror_rpc() {
    use crate::ipc::protocol::mirror_rpc;

    let harness = IpcTestHarness::start().await;
    harness.runtime.set_mirror_relay_enabled(true).unwrap();

    assert_eq!(
        harness.client.mirror().unlock_phone("   ".into()).await,
        Err(AppError::InvalidInput)
    );
    assert_eq!(
        harness
            .ipc
            .call_async(mirror_rpc::UnlockPhone {
                device: "nonexistent-device".into(),
            })
            .await,
        Err(AppError::DeviceOffline)
    );
    assert_eq!(
        harness
            .ipc
            .call_async(mirror_rpc::UnlockPhone {
                device: "default".into(),
            })
            .await,
        Err(AppError::UnsupportedDevice)
    );

    // 切换至平板身份后，跨端解锁仍受支持，应继续进入离线设备查找而非被身份门禁拒绝。
    harness
        .client
        .settings()
        .set_device_mode(crate::application_api::DeviceMode::XiaomiPad)
        .await
        .unwrap();
    assert_eq!(
        harness
            .ipc
            .call_async(mirror_rpc::UnlockPhone {
                device: "nonexistent-device".into(),
            })
            .await,
        Err(AppError::DeviceOffline)
    );
    assert_eq!(
        harness
            .ipc
            .call_async(mirror_rpc::UnlockPhone {
                device: "default".into(),
            })
            .await,
        Err(AppError::UnsupportedDevice)
    );
}

#[tokio::test]
async fn device_profile_ipc_keeps_network_consent_scoped_and_never_enrols_on_switch() {
    use crate::application_api::{
        DeviceMode, LanReceiverState, IdentityCredentials, TransferPreferences, WifiDirectMode,
    };
    let harness = IpcTestHarness::start().await;
    let settings = harness.client.settings();
    let initial = settings.snapshot().device_profile;
    assert_eq!(initial.mode, DeviceMode::XiaomiPc);
    assert_eq!(initial.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
    assert_eq!(initial.macbook_credentials, IdentityCredentials::SignedOut);
    assert_eq!(initial.lan_receiver, LanReceiverState::SignedOut);
    let generation = harness.client.account().generation();
    let mut pair = crate::application_api::IdentityPlan::pair(initial.mode, DeviceMode::OtherPc);
    pair.assign(crate::application_api::Business::Receive, DeviceMode::OtherPc);
    assert!(settings.set_identity_plan(generation, initial.mode, Some(pair)).await.is_err());
    assert!(!settings.snapshot().device_profile.custom_identities);
    assert_eq!(
        settings.set_lan_receiver(generation, true).await,
        Err(AppError::Internal("lan_receiver_update_failed".into()))
    );
    assert_eq!(
        settings.enrol_lan_receiver(generation).await,
        Err(AppError::Internal("lan_receiver_enrolment_failed".into()))
    );
    assert!(settings.set_device_mode(DeviceMode::MacBook).await.is_err());
    assert!(settings.device_join_code().await.is_err());
    assert!(!settings.is_join_code_current([0; 32]).await.unwrap());
    assert!(harness.client.device().cloud_peer_options("fixture".into(), None).await.is_err());
    assert!(!harness.dir.join("identities").exists());
    let protected = TransferPreferences::defaults(DeviceMode::MacBook);
    settings.set_transfer_preferences(initial.mode, protected).await.unwrap();
    settings.set_device_mode(DeviceMode::XiaomiPad).await.unwrap();
    let pad = settings.snapshot();
    // 切换至平板身份后沿用其独立默认不断网策略（ConcurrentOnly），不受电脑身份 LanOnly 覆盖，且不隐式授予切网许可。
    assert!(pad.spoof_as_pad);
    assert_eq!(pad.device_profile.wifi_direct_mode, WifiDirectMode::ConcurrentOnly);
    assert!(pad.device_profile.preferences.allow_cross_network);
    assert!(pad.device_profile.preferences.prevent_wifi_switch);
    assert!(!pad.device_profile.preferences.permits_p2p());
    assert!(settings.set_transfer_preferences(initial.mode, initial.preferences).await.is_err());
    settings.set_spoof_as_pad(false).await.unwrap();
    let restored = settings.snapshot().device_profile;
    assert_eq!(restored.mode, initial.mode);
    assert_eq!(restored.wifi_direct_mode, WifiDirectMode::LanOnly);
    assert_eq!(restored.preferences, protected);
    assert!(!restored.confirm_network_switch);
    assert!(!harness.dir.join("identities").exists());
}

#[tokio::test]
async fn full_13_domains_roundtrip_over_real_local_ipc() {
    let harness = IpcTestHarness::start().await;
    let client = &harness.client;

    // 1. HelloAck 握手元信息校验
    assert_eq!(harness.ipc.server_build_id(), runtime_build_id());
    assert_eq!(harness.ipc.server_pid(), std::process::id());
    assert_eq!(harness.ipc.data_dir(), harness.dir.as_path());
    assert!(harness.server.has_ui_client());

    // 2. Settings：读写与非法输入校验
    client
        .settings()
        .set_device_name("ipc-fixture-desktop".into())
        .await
        .unwrap();
    client.settings().set_notifications(false).await.unwrap();
    client.settings().set_history_ttl(86400).await.unwrap();
    let settings = client.settings().snapshot();
    assert_eq!(settings.device_name, "ipc-fixture-desktop");
    assert!(!settings.notification_preferences.enabled);
    assert_eq!(settings.history_ttl_seconds, 86400);
    assert_eq!(harness.ipc.history_ttl_seconds(), 86400);

    // 旧版守护进程只提供总开关。新增分类沿用默认值，不能重新打开已关闭的总开关。
    let mut legacy = serde_json::to_value(&settings).unwrap();
    assert_eq!(legacy["notifications_enabled"], false);
    assert!(legacy.get("notification_preferences").is_none());
    for key in [
        "clipboard_notification_enabled",
        "mishare_notification_enabled",
        "phone_notification_enabled",
        "ringfind_notification_enabled",
    ] {
        assert_eq!(
            legacy.as_object_mut().unwrap().remove(key),
            Some(true.into())
        );
    }
    assert_eq!(
        serde_json::from_value::<SettingsState>(legacy).unwrap(),
        settings
    );

    for category in NotificationCategory::ALL {
        client
            .settings()
            .set_notification_category(category, false)
            .await
            .unwrap();
        let preferences = client.settings().snapshot().notification_preferences;
        assert!(!preferences.enabled);
        for other in NotificationCategory::ALL {
            assert_eq!(preferences.is_enabled(other), other != category);
        }
        client
            .settings()
            .set_notification_category(category, true)
            .await
            .unwrap();
    }
    assert_eq!(
        client.settings().set_device_name("   ".into()).await,
        Err(AppError::InvalidInput)
    );

    // 3. Device：快照与刷新
    let dev_state = client.device().snapshot();
    assert_eq!(dev_state.build_id, runtime_build_id());
    client.device().refresh().await.unwrap();

    // 4. Clipboard：分页、搜索、收藏、删除、清空
    for idx in 1..=3 {
        harness
            .runtime
            .enqueue_record(ClipboardRecord {
                id: 0,
                content: format!("ipc-clip-{idx}"),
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
    let page = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: "ipc-clip-2".into(),
                ascending: false,
            },
            after: None,
            offset: 0,
            limit: 16,
        })
        .unwrap();
    assert_eq!(page.history.len(), 1);
    let target_id = page.history[0].id;
    assert_eq!(page.history[0].content, "ipc-clip-2");
    assert!(client.clipboard().next_expiry(&page.history).is_some());

    client.clipboard().toggle_favorite(target_id).await.unwrap();
    let fav_page = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::Favorites,
                search: String::new(),
                ascending: false,
            },
            after: None,
            offset: 0,
            limit: 16,
        })
        .unwrap();
    assert_eq!(fav_page.history.len(), 1);
    assert!(fav_page.history[0].is_favorite);

    client.clipboard().delete_record(target_id).await.unwrap();
    client.clipboard().clear_history().await.unwrap();
    let empty_page = client
        .clipboard()
        .history_page(HistoryRead {
            query: HistoryQuery::Clipboard {
                filter: HistoryFilter::All,
                search: String::new(),
                ascending: false,
            },
            after: None,
            offset: 0,
            limit: 16,
        })
        .unwrap();
    assert!(empty_page.history.is_empty());

    // 5. Transfer：列表、任务、取消、删除、清空与 reply_receive_prompt
    harness
        .runtime
        .file_transfer
        .report_external_progress("ipc-task-1", "demo.bin", 512, 1024, false);
    let list = client.transfer().list();
    assert!(list.iter().any(|t| t.transfer_id == "ipc-task-1"));
    let task = client.transfer().task("ipc-task-1").unwrap();
    assert_eq!(task.transferred_bytes, 512);
    assert!(!client.transfer().save_dir().as_os_str().is_empty());
    client
        .transfer()
        .cancel("ipc-task-1".into())
        .await
        .unwrap();
    client
        .transfer()
        .remove("ipc-task-1".into())
        .await
        .unwrap();
    client.transfer().clear().await.unwrap();
    assert!(client.transfer().list().is_empty());

    let server_for_prompt = Arc::clone(&harness.server);
    let prompt_registered = Arc::new(tokio::sync::Notify::new());
    let prompt_registered_tx = Arc::clone(&prompt_registered);
    harness
        .runtime
        .file_transfer
        .install_confirmation_handler(Arc::new(move |prompt| {
            if let Some(reply) = prompt.reply {
                server_for_prompt.register_prompt("prompt-ipc-1".into(), reply);
                prompt_registered_tx.notify_one();
            }
        }));
    let rt_for_confirm = Arc::clone(&harness.runtime);
    let confirm_task = tokio::task::spawn_blocking(move || {
        rt_for_confirm
            .file_transfer
            .prompt_mishare_inbound_confirmation("demo.bin", 1024, "示例手机")
    });
    tokio::time::timeout(Duration::from_secs(3), prompt_registered.notified())
        .await
        .expect("应及时触发互传确认处理器");
    assert!(client
        .transfer()
        .reply_receive_prompt("prompt-ipc-1".into(), true)
        .await
        .unwrap());
    assert!(confirm_task.await.unwrap());
    assert!(!client
        .transfer()
        .reply_receive_prompt("prompt-ipc-1".into(), false)
        .await
        .unwrap());

    // 6. Mirror：快照与无效会话错误码
    let mirror = client.mirror().snapshot();
    assert!(!mirror.mirror_active);
    assert_eq!(
        client
            .mirror()
            .navigate(SessionId(uuid::Uuid::nil()), MirrorNavigation::Back)
            .await,
        Err(AppError::Cancelled)
    );
    assert_eq!(
        client.mirror().stop_device(" ".into(), None).await,
        Err(AppError::InvalidInput)
    );

    // 7. RemoteFile：状态查询与缺失挂载错误码
    let rf_devices = client.remote_file().status().await.unwrap();
    assert!(rf_devices.is_empty());
    assert!(client.remote_file().status_snapshot().await.unwrap().is_empty());
    assert_eq!(
        client
            .remote_file()
            .rename(
                "fixture-peer".into(),
                "/sdcard/a.txt".into(),
                "/sdcard/b.txt".into()
            )
            .await,
        Err(AppError::Internal("remote_file_rename_failed".into()))
    );

    // 8. Notification：分页与 relay
    let notif = client
        .notification()
        .history_page(HistoryRead {
            query: HistoryQuery::Notifications {
                ids: None,
                search: String::new(),
            },
            after: None,
            offset: 0,
            limit: 16,
        })
        .unwrap();
    assert!(notif.notifications.is_empty());
    let relay = client.notification().relay();
    assert!(relay.notification_relay.is_empty());

    // 9. Ring：快照与禁用服务错误码
    let ring = client.ring().snapshot();
    assert!(!ring.ringfind_active);
    client
        .settings()
        .set_cross_device_flow_enabled(false)
        .await
        .unwrap();
    assert_eq!(
        client
            .ring()
            .start("fixture-peer".into(), "示例手机".into())
            .await,
        Err(AppError::ServiceDisabled)
    );

    // 10. Hotspot：快照与未开启时手动连网错误透传
    let hotspot = client.hotspot().snapshot();
    assert!(hotspot.hotspot_devices.is_empty());
    assert_eq!(
        client.hotspot().connect_wifi("fixture-peer".into()).await,
        Err(AppError::Internal("hotspot_not_active".into()))
    );

    // 11. Account：快照、代次与凭据元数据
    let account = client.account().snapshot();
    assert!(!account.logged_in);
    assert_eq!(
        client.account().generation(),
        harness.runtime.account_session_generation()
    );
    let _meta = client.account().load_saved_login_metadata();

    // 12. Cloud：缓存快照读取与未登录错误码
    let uid = "fixture-cloud-uid";
    let mut cached = CloudSnapshot::default();
    cached.user_id = uid.into();
    crate::services::micloud::save_cached_cloud_snapshot(&harness.dir, &cached);
    let loaded = client.cloud().load_snapshot(uid).expect("应读到缓存云快照");
    assert_eq!(loaded.user_id, uid);
    let session = client.cloud().session(uid);
    assert!(!session.is_current());
    assert_eq!(session.sync(loaded).await, Err(AppError::NotLoggedIn));

    // 13. Diagnostics::summary + read_domain + System::shutdown
    let snap = client.fetch_snapshot();
    let summary = client.diagnostics().summary(&snap);
    assert!(summary.contains(runtime_build_id()));
    let update = client
        .read_domain(
            Domain::Settings,
            None,
            HistoryRead {
                query: HistoryQuery::Hidden,
                after: None,
                offset: 0,
                limit: 0,
            },
        )
        .unwrap();
    assert!(matches!(update, Update::Settings(_)));

    assert!(!harness.activated.load(Ordering::SeqCst));
    client.system().shutdown();
    assert!(harness.shutdown_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn domain_changed_push_and_transfer_burst_coalescing() {
    let harness = IpcTestHarness::start().await;
    let client = &harness.client;

    let mut sub_settings = client.subscribe(Domain::Settings);
    let mut sub_transfer = client.subscribe(Domain::Transfer);

    // 触发 Settings 变更并验证实时推送到 IPC 客户端
    client.settings().set_tray_flash(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), sub_settings.changed())
        .await
        .expect("应及时收到 Settings 领域变更推送")
        .unwrap();

    // 突发 1000 次同一组互传任务进度通知，验证跨进程增量合并
    for i in 0..1000 {
        let id = if i % 2 == 0 {
            "burst-task-a"
        } else {
            "burst-task-b"
        };
        harness.runtime.changes.transfer(id);
    }

    let mut seen = std::collections::HashSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while seen.len() < 2 && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(())) = tokio::time::timeout(Duration::from_millis(300), sub_transfer.changed()).await
        {
            if let Some(ids) = sub_transfer.take_tasks() {
                for id in ids {
                    seen.insert(id);
                }
            }
        }
    }
    assert!(seen.contains("burst-task-a"), "应收到 burst-task-a 增量推送");
    assert!(seen.contains("burst-task-b"), "应收到 burst-task-b 增量推送");
}

#[tokio::test]
async fn server_stop_and_shutdown_broadcast_wake_waiters_and_cancel_requests() {
    let harness = IpcTestHarness::start().await;
    assert!(!harness.ipc.is_disconnected());

    // 广播退出时没有任何活跃订阅者，随后晚调用的 wait_shutdown() 必须立即返回。
    harness.server.broadcast_shutdown();
    tokio::time::timeout(Duration::from_secs(2), harness.ipc.wait_shutdown())
        .await
        .expect("晚订阅的 wait_shutdown() 必须立即返回");

    harness.server.stop();
    tokio::time::timeout(Duration::from_secs(3), harness.ipc.wait_disconnected())
        .await
        .expect("服务端停止后应立即唤醒 wait_disconnected");
    assert!(harness.ipc.is_disconnected());
    // 断连后晚调用的 wait_disconnected() 同样立即返回。
    tokio::time::timeout(Duration::from_secs(1), harness.ipc.wait_disconnected())
        .await
        .expect("晚订阅的 wait_disconnected() 必须立即返回");

    // 断连后异步与同步请求均应立即返回 AppError::Cancelled
    assert_eq!(
        harness.client.device().refresh().await,
        Err(AppError::Cancelled)
    );
    assert_eq!(
        harness.client.read_domain(
            Domain::Device,
            None,
            HistoryRead {
                query: HistoryQuery::Hidden,
                after: None,
                offset: 0,
                limit: 0,
            }
        ),
        Err(AppError::Cancelled)
    );
}

/// 跨进程扫码登录测试驱动，用于精确同步服务端轮询进入、放行与取消事件。
struct IpcGateQrDriver {
    release: Arc<tokio::sync::Notify>,
    entered_wait: Arc<tokio::sync::Notify>,
    cancelled: Arc<tokio::sync::Notify>,
    cancelled_flag: Arc<AtomicBool>,
    decision: Mutex<Option<AppResult<QrTestWaitDecision>>>,
}

impl IpcGateQrDriver {
    fn new(decision: AppResult<QrTestWaitDecision>) -> Arc<Self> {
        Arc::new(Self {
            release: Arc::new(tokio::sync::Notify::new()),
            entered_wait: Arc::new(tokio::sync::Notify::new()),
            cancelled: Arc::new(tokio::sync::Notify::new()),
            cancelled_flag: Arc::new(AtomicBool::new(false)),
            decision: Mutex::new(Some(decision)),
        })
    }
}

impl QrLoginTestDriver for IpcGateQrDriver {
    fn start(
        &self,
        _device_id: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>,
    > {
        Box::pin(async {
            Ok(QrCodeChallenge {
                image_bytes: Arc::from([0x89, b'P', b'N', b'G'].as_slice()),
                image_format: QrImageFormat::Png,
                expires_in: Duration::from_secs(120),
            })
        })
    }

    fn wait(
        &self,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>,
    > {
        let release = Arc::clone(&self.release);
        let entered_wait = Arc::clone(&self.entered_wait);
        let cancelled = Arc::clone(&self.cancelled);
        let cancelled_flag = Arc::clone(&self.cancelled_flag);
        let decision = self
            .decision
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Ok(QrTestWaitDecision::Expired));
        Box::pin(async move {
            entered_wait.notify_one();
            if *cancel_rx.borrow() {
                cancelled_flag.store(true, Ordering::SeqCst);
                cancelled.notify_one();
                return Ok(QrTestWaitDecision::Cancelled);
            }
            tokio::select! {
                _ = release.notified() => decision,
                _ = cancel_rx.changed() => {
                    cancelled_flag.store(true, Ordering::SeqCst);
                    cancelled.notify_one();
                    Ok(QrTestWaitDecision::Cancelled)
                }
            }
        })
    }
}

fn fixture_qr_credential() -> QrTestCredential {
    QrTestCredential {
        user_id: "fixture-user".into(),
        service_token: "fixture-service-token".into(),
        c_user_id: "fixture-c-user".into(),
        ssecurity: "fixture-ssecurity".into(),
        pass_token: "fixture-pass-token".into(),
    }
}

#[tokio::test]
async fn qr_login_roundtrip_over_real_local_ipc() {
    let harness = IpcTestHarness::start().await;
    let initial_gen = harness.ipc.account_generation();
    assert_eq!(harness.ipc.current_uid(), None);
    let driver = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Authenticated(
        fixture_qr_credential(),
    )));
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver.clone());

    let mut sub_account = harness.client.subscribe(Domain::Account);

    let session = harness.client.account().qr_login_session();
    let challenge = session.start().await.expect("跨进程启动扫码会话应成功");
    assert_eq!(challenge.image_format, QrImageFormat::Png);
    assert_eq!(challenge.image_bytes.as_ref(), &[0x89, b'P', b'N', b'G']);
    assert_eq!(challenge.expires_in, Duration::from_secs(120));

    let wait_task = tokio::spawn(session.wait_for_authentication());
    tokio::time::timeout(Duration::from_secs(3), driver.entered_wait.notified())
        .await
        .expect("守护进程应及时进入扫码轮询");
    driver.release.notify_one();

    let outcome = tokio::time::timeout(Duration::from_secs(3), wait_task)
        .await
        .expect("等待跨进程扫码授权结果超时")
        .expect("扫码等待任务异常退出")
        .expect("跨进程扫码授权应返回成功");
    assert_eq!(outcome, QrWaitOutcome::Authenticated);

    // 应答返回瞬间即携带服务端权威代次与 UID，不依赖额外 StateSync 或客户端猜测。
    let after_login_gen = harness.runtime.account_session_generation();
    assert_eq!(after_login_gen, initial_gen + 1);
    assert_eq!(harness.ipc.account_generation(), after_login_gen);
    assert_eq!(harness.ipc.current_uid().as_deref(), Some("fixture-user"));

    assert_eq!(harness.runtime.is_logged_in(), 1);
    let installed = harness
        .runtime
        .current_credential()
        .expect("守护进程应已安装扫码登录凭据");
    assert_eq!(installed.user_id, "fixture-user");
    assert_eq!(installed.pass_token.as_deref(), Some("fixture-pass-token"));

    tokio::time::timeout(Duration::from_secs(3), sub_account.changed())
        .await
        .expect("扫码登录成功后应推送 Account 领域变更")
        .unwrap();
    let snapshot = harness.client.account().snapshot();
    assert!(snapshot.logged_in);
    assert_eq!(snapshot.account_user_id, "fixture-user");

    harness.client.account().logout().await.unwrap();
    let after_logout_gen = harness.runtime.account_session_generation();
    assert_eq!(after_logout_gen, after_login_gen + 1);
    assert_eq!(harness.ipc.account_generation(), after_logout_gen);
    assert_eq!(harness.ipc.current_uid(), None);
}

#[tokio::test]
async fn qr_login_cancel_and_drop_over_ipc_abort_server_session() {
    let harness = IpcTestHarness::start().await;

    // 显式调用 cancel() 应立即结束客户端等待并通知守护进程中止轮询。
    let driver_cancel = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Expired));
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver_cancel.clone());

    let session = harness.client.account().qr_login_session();
    session.start().await.expect("启动首次扫码会话应成功");
    let wait_task = tokio::spawn(session.wait_for_authentication());
    tokio::time::timeout(Duration::from_secs(3), driver_cancel.entered_wait.notified())
        .await
        .expect("守护进程应进入首次扫码轮询");

    session.cancel();
    let wait_result = tokio::time::timeout(Duration::from_secs(3), wait_task)
        .await
        .expect("cancel() 后客户端等待应立即返回")
        .expect("等待任务异常退出");
    assert_eq!(wait_result, Err(AppError::Cancelled));
    tokio::time::timeout(Duration::from_secs(3), driver_cancel.cancelled.notified())
        .await
        .expect("cancel() 应及时中止守护进程侧扫码轮询");
    assert!(driver_cancel.cancelled_flag.load(Ordering::SeqCst));

    // 释放 QrLoginSession 句柄时 Drop 应同样立即中止守护进程侧轮询。
    let driver_drop = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Expired));
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver_drop.clone());

    let session = harness.client.account().qr_login_session();
    session.start().await.expect("启动第二次扫码会话应成功");
    let wait_task = tokio::spawn(session.wait_for_authentication());
    tokio::time::timeout(Duration::from_secs(3), driver_drop.entered_wait.notified())
        .await
        .expect("守护进程应进入第二次扫码轮询");

    drop(session);
    let wait_result = tokio::time::timeout(Duration::from_secs(3), wait_task)
        .await
        .expect("Drop 后客户端等待应立即返回")
        .expect("等待任务异常退出");
    assert_eq!(wait_result, Err(AppError::Cancelled));
    tokio::time::timeout(Duration::from_secs(3), driver_drop.cancelled.notified())
        .await
        .expect("Drop 应及时中止守护进程侧扫码轮询");
    assert!(driver_drop.cancelled_flag.load(Ordering::SeqCst));
}

#[tokio::test]
async fn qr_login_disconnect_from_ui_window_close_aborts_daemon_poll() {
    let harness = IpcTestHarness::start().await;
    let driver = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Expired));
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver.clone());

    // 使用独立原始连接模拟 `--ui` 进程直接退出/关闭窗口（未发送 Cancel 帧）时的断连清理。
    let stream = IpcStream::connect(&harness.dir)
        .await
        .expect("建立原始 IPC 连接应成功");
    let (mut reader, mut writer) = stream.into_split();

    write_frame(
        &mut writer,
        &WireMessage::Hello {
            build_id: runtime_build_id().to_string(),
            role: ClientRole::Ui,
        },
    )
    .await
    .expect("发送 Hello 应成功");
    let ack = read_frame::<_, WireMessage>(&mut reader)
        .await
        .expect("读取 HelloAck 应成功");
    let generation = match ack {
        Some(WireMessage::HelloAck {
            account_generation, ..
        }) => account_generation,
        other => panic!("预期 HelloAck，实际收到：{other:?}"),
    };

    write_frame(
        &mut writer,
        &WireMessage::Request {
            id: 1,
            trace: None,
            op: account_rpc::QrLoginStart {
                session_id: 99,
                generation,
            }
            .into(),
        },
    )
    .await
    .expect("发送 AccountQrLoginStart 应成功");
    let start_resp = read_frame::<_, WireMessage>(&mut reader)
        .await
        .expect("读取 AccountQrLoginStart 应答应成功");
    assert!(matches!(
        start_resp,
        Some(WireMessage::Response {
            id: 1,
            result: Ok(RpcResponse::QrCodeChallenge { .. }),
        })
    ));

    write_frame(
        &mut writer,
        &WireMessage::Request {
            id: 2,
            trace: None,
            op: account_rpc::QrLoginWait {
                session_id: 99,
                generation,
            }
            .into(),
        },
    )
    .await
    .expect("发送 AccountQrLoginWait 应成功");
    tokio::time::timeout(Duration::from_secs(3), driver.entered_wait.notified())
        .await
        .expect("守护进程应进入扫码轮询");

    // 直接关闭连接（模拟界面进程退出），守护进程必须立即中止在途扫码轮询。
    drop(writer);
    drop(reader);

    tokio::time::timeout(Duration::from_secs(3), driver.cancelled.notified())
        .await
        .expect("界面断连后守护进程应立即中止扫码轮询");
    assert!(driver.cancelled_flag.load(Ordering::SeqCst));
}

#[tokio::test]
async fn qr_login_over_ipc_rejects_stale_credential_after_generation_mismatch() {
    let harness = IpcTestHarness::start().await;
    let driver = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Authenticated(
        fixture_qr_credential(),
    )));
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver.clone());

    let session = harness.client.account().qr_login_session();
    let challenge = session.start().await.expect("启动扫码会话应成功");
    assert_eq!(challenge.image_format, QrImageFormat::Png);

    let wait_task = tokio::spawn(session.wait_for_authentication());
    tokio::time::timeout(Duration::from_secs(3), driver.entered_wait.notified())
        .await
        .expect("守护进程应进入扫码轮询");

    // 在授权返回前执行退出登录推进账号代次，旧会话放行后必须被拒绝且不落盘凭据。
    harness.client.account().logout().await.unwrap();
    driver.release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(3), wait_task)
        .await
        .expect("等待代次失配结果超时")
        .expect("等待任务异常退出");
    assert_eq!(result, Err(AppError::Cancelled));
    assert_eq!(harness.runtime.is_logged_in(), 0);
    assert!(harness.runtime.current_credential().is_none());
}

#[tokio::test]
async fn out_of_order_cloud_snapshot_commits_ignore_stale_write_seq() {
    let harness = IpcTestHarness::start().await;
    let driver = IpcGateQrDriver::new(Ok(QrTestWaitDecision::Authenticated(
        fixture_qr_credential(),
    )));
    driver.release.notify_one();
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(driver);

    let qr = harness.client.account().qr_login_session();
    qr.start().await.unwrap();
    assert_eq!(
        qr.wait_for_authentication().await.unwrap(),
        QrWaitOutcome::Authenticated
    );

    let generation = harness.ipc.account_generation();
    let mut newer = CloudSnapshot::default();
    newer.user_id = "fixture-user".into();
    newer.synced_at_ms = 2000;

    let mut older = CloudSnapshot::default();
    older.user_id = "fixture-user".into();
    older.synced_at_ms = 1000;

    // 模拟乱序到达：write_seq=2 先提交，随后 write_seq=1 到达，服务端必须拒绝旧序号覆盖。
    harness
        .ipc
        .call_async(cloud_rpc::SaveSnapshot {
            uid: "fixture-user".into(),
            generation,
            write_seq: 2,
            snapshot: newer,
        })
        .await
        .unwrap();
    harness
        .ipc
        .call_async(cloud_rpc::SaveSnapshot {
            uid: "fixture-user".into(),
            generation,
            write_seq: 1,
            snapshot: older,
        })
        .await
        .unwrap();

    let loaded = harness
        .client
        .cloud()
        .load_snapshot("fixture-user")
        .expect("应读到已落盘云快照");
    assert_eq!(loaded.synced_at_ms, 2000);

    // 模拟 UI 重启建立全新 IPC 连接，新客户端写入序号从 1 重新开始，必须正常落盘；
    // 旧 UI 连接滞后到达的高序号写入不得覆盖新 UI 连接已落盘的快照。
    let second_ipc = IpcClient::connect(&harness.dir, ClientRole::Ui)
        .await
        .expect("重启后的 UI 应能连接守护进程");
    let second_client = AppClient::from_ipc(Arc::clone(&second_ipc));

    let mut restarted_ui_snapshot = CloudSnapshot::default();
    restarted_ui_snapshot.user_id = "fixture-user".into();
    restarted_ui_snapshot.synced_at_ms = 3000;
    second_ipc
        .call_async(cloud_rpc::SaveSnapshot {
            uid: "fixture-user".into(),
            generation,
            write_seq: 1,
            snapshot: restarted_ui_snapshot,
        })
        .await
        .unwrap();
    assert_eq!(
        second_client
            .cloud()
            .load_snapshot("fixture-user")
            .expect("重启后的 UI 写入应已落盘")
            .synced_at_ms,
        3000
    );

    let mut stale_old_ui_snapshot = CloudSnapshot::default();
    stale_old_ui_snapshot.user_id = "fixture-user".into();
    stale_old_ui_snapshot.synced_at_ms = 2500;
    harness
        .ipc
        .call_async(cloud_rpc::SaveSnapshot {
            uid: "fixture-user".into(),
            generation,
            write_seq: 99,
            snapshot: stale_old_ui_snapshot,
        })
        .await
        .unwrap();
    assert_eq!(
        second_client
            .cloud()
            .load_snapshot("fixture-user")
            .expect("应保留新 UI 连接落盘的云快照")
            .synced_at_ms,
        3000
    );
}

struct OversizedQrDriver;

impl QrLoginTestDriver for OversizedQrDriver {
    fn start(
        &self,
        _device_id: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>,
    > {
        Box::pin(async {
            // Vec<u8> 按 JSON 数组编码每字节占 2 字节，35 MiB 原始字节编码后超过 64 MiB 帧上限。
            Ok(QrCodeChallenge {
                image_bytes: Arc::from(vec![0u8; 35 * 1024 * 1024]),
                image_format: QrImageFormat::Png,
                expires_in: Duration::from_secs(120),
            })
        })
    }

    fn wait(
        &self,
        _cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>,
    > {
        Box::pin(async { Ok(QrTestWaitDecision::Cancelled) })
    }
}

#[tokio::test]
async fn oversized_ipc_response_returns_fallback_error_and_keeps_connection_alive() {
    let harness = IpcTestHarness::start().await;
    harness
        .server
        .client()
        .account()
        .set_qr_test_driver(Arc::new(OversizedQrDriver));

    let session = harness.client.account().qr_login_session();
    let err = session
        .start()
        .await
        .expect_err("超限响应必须返回兜底错误");
    assert_eq!(err, AppError::Internal("response_too_large".into()));

    // 连接必须保持存活，后续普通 RPC 正常返回。
    assert!(!harness.ipc.is_disconnected());
    let settings = harness.client.settings().snapshot();
    assert!(!settings.device_name.is_empty());
}

#[tokio::test]
async fn open_mishare_send_queues_for_cold_ui_and_delivers_once() {
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/xi-ipc-msend-cold-{hex}"));
    std::fs::create_dir_all(&dir).expect("创建冷启动互传测试目录");
    let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
    let activated = Arc::new(AtomicBool::new(false));
    let act_flag = Arc::clone(&activated);
    let server = IpcServer::start(
        runtime,
        Arc::new(move || {
            act_flag.store(true, Ordering::SeqCst);
        }),
        Arc::new(|| {}),
    )
    .expect("启动测试 IpcServer");

    let expected = vec![PathBuf::from("/tmp/demo-a.png"), PathBuf::from("/tmp/demo-b.pdf")];
    server.dispatch_open_mishare_send(expected.clone());
    assert!(
        activated.load(Ordering::SeqCst),
        "投递访达互传请求应立即触发唤醒主界面回调"
    );

    let first_ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("连接首个 UI 客户端");
    let received = tokio::time::timeout(Duration::from_secs(2), first_ui.wait_open_mishare_send())
        .await
        .expect("首个连入的 UI 客户端应立即收到暂存文件列表");
    assert_eq!(received.paths, expected);
    assert!(!received.append);

    // 第二个后连入的 UI 客户端不得重复收到已消费的暂存列表。
    let second_ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("连接第二个 UI 客户端");
    let second_res =
        tokio::time::timeout(Duration::from_millis(120), second_ui.wait_open_mishare_send()).await;
    assert!(second_res.is_err(), "第二个 UI 客户端不得重复消费暂存互传请求");

    // 已连接的 UI 客户端应即时收到 Launcher 发来的 OpenMiShareSend RPC 并再次触发激活回调；
    // 因距首批投递尚在默认续传窗口内，该批应标记为 append = true。
    let launcher = IpcClient::connect(&dir, ClientRole::Launcher)
        .await
        .expect("连接 Launcher 客户端");
    let live_expected = vec![PathBuf::from("/tmp/live-send.zip")];
    activated.store(false, Ordering::SeqCst);
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: live_expected.clone(),
        })
        .await
        .expect("发送 OpenMiShareSend RPC 应成功");
    let live_received =
        tokio::time::timeout(Duration::from_secs(2), first_ui.wait_open_mishare_send())
            .await
            .expect("已连接的 UI 客户端应即时收到 OpenMiShareSend 事件");
    assert_eq!(live_received.paths, live_expected);
    assert!(live_received.append);
    assert!(
        activated.load(Ordering::SeqCst),
        "OpenMiShareSend RPC 应触发唤醒主界面回调"
    );

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_mishare_send_batches_concurrent_requests_and_deduplicates() {
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/xi-ipc-msend-batch-{hex}"));
    std::fs::create_dir_all(&dir).expect("创建多选聚合测试目录");
    let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
    let server = IpcServer::start_with_mishare_batch_window(
        runtime,
        Arc::new(|| {}),
        Arc::new(|| {}),
        Duration::from_millis(80),
        Duration::from_millis(300),
        Duration::from_millis(80),
    )
    .expect("启动测试 IpcServer");

    let ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("连接 UI 客户端");
    let launcher_a = IpcClient::connect(&dir, ClientRole::Launcher)
        .await
        .expect("连接 Launcher A");
    let launcher_b = IpcClient::connect(&dir, ClientRole::Launcher)
        .await
        .expect("连接 Launcher B");

    let f1 = PathBuf::from("/tmp/batch-1.jpg");
    let f2 = PathBuf::from("/tmp/batch-2.pdf");
    let f3 = PathBuf::from("/tmp/batch-3.zip");

    launcher_a
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f1.clone()],
        })
        .await
        .expect("发送首个文件");
    tokio::time::sleep(Duration::from_millis(20)).await;
    launcher_b
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f2.clone(), f1.clone()],
        })
        .await
        .expect("发送第二个及重复文件");
    tokio::time::sleep(Duration::from_millis(20)).await;
    launcher_a
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f3.clone()],
        })
        .await
        .expect("发送第三个文件");

    let merged = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("聚合窗口到期后应收到合并后的批次");
    assert_eq!(merged.paths, vec![f1, f2, f3]);
    assert!(!merged.append);

    // 确认该批次不会产生额外重复推送，同时等待超过 continuation_window（80ms）。
    let extra = tokio::time::timeout(Duration::from_millis(120), ui.wait_open_mishare_send()).await;
    assert!(extra.is_err(), "同一批次只应向 UI 推送一次");

    // 续传窗口过期后发起的新请求应作为独立新批次（append = false）送达。
    let f4 = PathBuf::from("/tmp/batch-next.txt");
    launcher_b
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f4.clone()],
        })
        .await
        .expect("发送新一轮文件");
    let next_batch = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("新批次应独立送达");
    assert_eq!(next_batch.paths, vec![f4]);
    assert!(!next_batch.append);

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_mishare_send_flushes_at_max_wait_and_merges_for_cold_ui() {
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/xi-ipc-msend-maxwait-{hex}"));
    std::fs::create_dir_all(&dir).expect("创建冷启动多批合并测试目录");
    let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
    let server = IpcServer::start_with_mishare_batch_window(
        runtime,
        Arc::new(|| {}),
        Arc::new(|| {}),
        Duration::from_millis(60),
        Duration::from_millis(120),
        Duration::from_millis(300),
    )
    .expect("启动测试 IpcServer");

    let f1 = PathBuf::from("/tmp/cold-1.txt");
    let f2 = PathBuf::from("/tmp/cold-2.txt");
    let f3 = PathBuf::from("/tmp/cold-3.txt");

    // 在无 UI 在线时持续以小于 debounce 的间隔投递，跨过 max_wait 触发至少两次刷出并合并进 pending_mishare_send。
    server.dispatch_open_mishare_send(vec![f1.clone()]);
    tokio::time::sleep(Duration::from_millis(40)).await;
    server.dispatch_open_mishare_send(vec![f2.clone()]);
    tokio::time::sleep(Duration::from_millis(120)).await;
    server.dispatch_open_mishare_send(vec![f3.clone(), f1.clone()]);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("首个 UI 连入");
    let received = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("首个连入 UI 应一次性收到全部冷启动合并文件");
    assert_eq!(received.paths, vec![f1, f2, f3]);
    assert!(!received.append);

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_mishare_send_marks_max_wait_overflow_as_continuation_and_resets_after_window() {
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/xi-ipc-msend-cont-{hex}"));
    std::fs::create_dir_all(&dir).expect("创建续传溢出测试目录");
    let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
    let server = IpcServer::start_with_mishare_batch_window(
        runtime,
        Arc::new(|| {}),
        Arc::new(|| {}),
        Duration::from_millis(60),
        Duration::from_millis(100),
        Duration::from_millis(250),
    )
    .expect("启动测试 IpcServer");

    let ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("连接 UI 客户端");
    let launcher = IpcClient::connect(&dir, ClientRole::Launcher)
        .await
        .expect("连接 Launcher 客户端");

    let f1 = PathBuf::from("/tmp/cont-1.txt");
    let f2 = PathBuf::from("/tmp/cont-2.txt");
    let f3 = PathBuf::from("/tmp/cont-3.txt");
    let f4 = PathBuf::from("/tmp/cont-4.txt");
    let f5 = PathBuf::from("/tmp/cont-5.txt");

    // 连续投递跨过 max_wait（100ms），触发首批刷出后继续收到尾批。
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f1.clone()],
        })
        .await
        .expect("发送 f1");
    tokio::time::sleep(Duration::from_millis(35)).await;
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f2.clone()],
        })
        .await
        .expect("发送 f2");
    tokio::time::sleep(Duration::from_millis(35)).await;
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f3.clone()],
        })
        .await
        .expect("发送 f3");

    let batch1 = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("首批应在 max_wait 到期时送达");
    assert!(!batch1.append, "首批必须标记 append = false");

    // 在 continuation_window（250ms）内到达的续传文件必须标记 append = true。
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f4.clone()],
        })
        .await
        .expect("发送续传文件 f4");
    let batch2 = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("续传批次应及时送达");
    assert!(batch2.append, "续传批次必须标记 append = true");

    let mut combined = batch1.paths;
    combined.extend(batch2.paths);
    assert_eq!(combined, vec![f1, f2, f3, f4]);

    // 超过 continuation_window（250ms）后到达的新批次应重置为 append = false。
    tokio::time::sleep(Duration::from_millis(320)).await;
    launcher
        .call_async(system_rpc::OpenMiShareSend {
            paths: vec![f5.clone()],
        })
        .await
        .expect("发送窗口过期后的新批次 f5");
    let batch3 = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("新批次应送达");
    assert_eq!(batch3.paths, vec![f5]);
    assert!(!batch3.append, "续传窗口过期后的新批次必须标记 append = false");

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_mishare_send_cold_start_split_marks_in_flight_and_trailing_batches_as_append() {
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/xi-ipc-msend-coldsplit-{hex}"));
    std::fs::create_dir_all(&dir).expect("创建冷启动分批测试目录");
    let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
    let server = IpcServer::start_with_mishare_batch_window(
        runtime,
        Arc::new(|| {}),
        Arc::new(|| {}),
        Duration::from_millis(80),
        Duration::from_millis(160),
        Duration::from_millis(300),
    )
    .expect("启动测试 IpcServer");

    let f1 = PathBuf::from("/tmp/coldsplit-1.txt");
    let f2 = PathBuf::from("/tmp/coldsplit-2.txt");
    let f3 = PathBuf::from("/tmp/coldsplit-3.txt");

    // 1. 无 UI 时首批刷入 pending_mishare_send。
    server.dispatch_open_mishare_send(vec![f1.clone()]);
    tokio::time::sleep(Duration::from_millis(120)).await;

    // 2. 第二批正在聚合（尚未到期），此时冷启动 UI 连入。
    server.dispatch_open_mishare_send(vec![f2.clone()]);
    let ui = IpcClient::connect(&dir, ClientRole::Ui)
        .await
        .expect("冷启动 UI 连入");

    let first = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("冷启动 UI 应先收到 pending 首批");
    assert_eq!(first.paths, vec![f1]);
    assert!(!first.append);

    let second = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("在途聚合尾批应随后送达");
    assert_eq!(second.paths, vec![f2]);
    assert!(
        second.append,
        "UI 连入时已在聚合的尾批必须被标记为 append = true"
    );

    // 3. 紧随其后在续传窗口内到达的第三批同样应标记为 append = true。
    server.dispatch_open_mishare_send(vec![f3.clone()]);
    let third = tokio::time::timeout(Duration::from_secs(2), ui.wait_open_mishare_send())
        .await
        .expect("紧随尾批到达的续传批次应送达");
    assert_eq!(third.paths, vec![f3]);
    assert!(third.append);

    server.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wifi_direct_mode_advanced_settings_and_self_test_roundtrip_over_ipc() {
    use crate::application_api::{
        DeviceMode, NetworkAdvancedSettings, WifiDirectMode, WifiSelfTestPhase,
    };

    let harness = IpcTestHarness::start().await;
    let settings = harness.client.settings();
    let initial = settings.snapshot().device_profile;
    assert_eq!(initial.mode, DeviceMode::XiaomiPc);

    settings
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::LanOnly)
        .await
        .expect("切换为仅使用局域网模式应成功");
    assert_eq!(
        settings.snapshot().device_profile.wifi_direct_mode,
        WifiDirectMode::LanOnly
    );

    settings
        .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::AllowSwitch)
        .await
        .expect("切换为允许切换网络模式应成功");
    assert_eq!(
        settings.snapshot().device_profile.wifi_direct_mode,
        WifiDirectMode::AllowSwitch
    );

    // 非当前激活身份的写入必须被服务端拒绝，防止串写其他身份策略。
    assert!(
        settings
            .set_wifi_direct_mode(DeviceMode::XiaomiPad, WifiDirectMode::LanOnly)
            .await
            .is_err()
    );

    let custom_advanced = NetworkAdvancedSettings {
        prefer_lan_when_concurrent: false,
        adaptive_rate_limit: false,
        prioritize_mirror: true,
    };
    settings
        .set_network_advanced_settings(DeviceMode::XiaomiPc, custom_advanced)
        .await
        .expect("保存高级网络设置应成功");
    assert_eq!(
        settings.snapshot().device_profile.network_advanced,
        custom_advanced
    );

    // 阶段 1 静态自检与取消接口通过强类型 IPC 往返。
    let stage1 = harness
        .client
        .diagnostics()
        .run_wifi_self_test(false)
        .await
        .expect("执行阶段 1 静态自检应成功");
    assert!(stage1.stage >= 1);
    assert!(!stage1.steps.is_empty());

    let cancelled = harness
        .client
        .diagnostics()
        .cancel_wifi_self_test()
        .await
        .expect("取消无线网卡自检应成功");
    assert!(matches!(
        cancelled.phase,
        WifiSelfTestPhase::Cancelled | WifiSelfTestPhase::Idle | WifiSelfTestPhase::Stage1Ready
    ));
}
