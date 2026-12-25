//! 使用隔离目录与真实的 IPC 服务，验证跨进程日志与诊断包。
use super::{AppClient, ClientRole, Duration, IpcClient, IpcTestHarness, PathBuf};

/// 独立测试进程各自安装全局订阅器，确保真实 IPC 和跨进程热更新不会污染其他并行测试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostic_trace_crosses_processes_and_excludes_personal_data() {
    use crate::host::logging::{self, Level, Operation, Role, Settings, Stage};
    use std::io::Read;
    const MODE: &str = "XI_TEST_LOG_PROCESSES";
    let (_, case) = concat!(
        module_path!(),
        "::diagnostic_trace_crosses_processes_and_excludes_personal_data"
    )
    .split_once("::")
    .expect("去除测试可执行文件的 crate 名");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", case]).env("RUST_LOG", "info");
    match std::env::var(MODE).as_deref() {
        Ok("server") => {
            let harness = IpcTestHarness::start().await;
            let guard = logging::init_logging(&harness.dir, Role::App).unwrap();
            let status = child
                .env(MODE, "ui")
                .env("XI_TEST_LOG_DIR", &harness.dir)
                .status()
                .unwrap();
            assert!(status.success());
            tokio::time::timeout(Duration::from_secs(6), async {
                while !tracing::enabled!(tracing::Level::DEBUG) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
            tracing::debug!("后台已收到跨进程等级变更");
            drop(guard);
            let api = harness.client.diagnostics();
            let report = api.logs(None).await.unwrap().unwrap();
            let rows = report.rows;
            let trace = rows
                .iter()
                .find_map(|row| row.trace.filter(|t| t.operation == Operation::Settings))
                .unwrap();
            assert_eq!(
                trace.command,
                Some(crate::application_events::commands::CommandName::SettingsSetDeviceName)
            );
            for (role, stage) in [(Role::Ui, Stage::Client), (Role::App, Stage::Server)] {
                assert!(rows.iter().any(|row| row.role == role
                    && row.trace == Some(trace)
                    && row.step.is_some_and(|s| s.stage == stage
                        && s.elapsed_ms.is_some()
                        && s.reason.is_none())));
            }
            assert!(rows
                .iter()
                .any(|r| r.level == Level::Debug && r.role == Role::App));
            assert!(rows
                .iter()
                .any(|r| r.message == "Rust panic" && !r.stack.is_empty()));
            let mut snapshot = crate::application_api::AppSnapshot::default();
            snapshot.device_name = "fixture-private".into();
            snapshot.ble.adapter_address = "fixture-private".into();
            snapshot.p2p.wifi_mac = "fixture-private".into();
            snapshot.p2p.reason = "fixture-private".into();
            snapshot.p2p.last_join = Some(crate::application_api::P2pJoinView {
                ssid: "fixture-private".into(),
                error: "fixture-private".into(),
                ..Default::default()
            });
            assert!(!api.summary(&snapshot).contains("fixture-private"));
            let bundle = api
                .export_logs(&snapshot, harness.dir.clone())
                .await
                .unwrap();
            let mut data = String::new();
            flate2::read::GzDecoder::new(std::fs::File::open(bundle).unwrap())
                .read_to_string(&mut data)
                .unwrap();
            assert!(data.contains(&format!("{:032x}", trace.trace_id)));
            assert!(!data.contains("fixture-private"));
            for file in ["app.log", "ui.log", "panic.log"] {
                assert!(!std::fs::read_to_string(harness.dir.join(file))
                    .unwrap()
                    .contains("fixture-private"));
            }
        }
        Ok("ui") => {
            let dir = PathBuf::from(std::env::var_os("XI_TEST_LOG_DIR").unwrap());
            let _guard = logging::init_logging(&dir, Role::Ui).unwrap();
            let client =
                AppClient::from_ipc(IpcClient::connect(&dir, ClientRole::Ui).await.unwrap());
            client
                .settings()
                .set_device_name("fixture-private".into())
                .await
                .unwrap();
            client
                .diagnostics()
                .set_logging(Settings {
                    level: Level::Debug,
                    backups: 2,
                })
                .await
                .unwrap();
            assert!(std::panic::catch_unwind(|| panic!("fixture-private")).is_err());
        }
        _ => assert!(child.env(MODE, "server").status().unwrap().success()),
    }
}
