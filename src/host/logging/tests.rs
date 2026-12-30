//! 日志测试全部使用局部订阅器及独立目录，避免替换并行测试的全局订阅器和 panic 钩子。
use super::*;
use flate2::read::GzDecoder;
use std::{fs, io::Read};

mod kcp;

pub(crate) fn capture_with_role(role: Role, work: impl FnOnce()) -> Vec<Record> {
    let (tx, rx) = mpsc::sync_channel(128);
    let layer = LogLayer {
        role,
        tx,
        health: Arc::default(),
    };
    tracing::subscriber::with_default(Registry::default().with(layer), work);
    rx.try_iter().flatten().map(|record| *record).collect()
}

pub(crate) fn checked_record(bytes: &[u8]) -> Option<Record> {
    Record::checked(bytes)
}

pub(crate) fn capture(work: impl FnOnce()) -> Vec<Record> {
    capture_with_role(Role::App, work)
}

pub(crate) fn write_example(dir: &Path) {
    let rows = capture(|| {
        Trace::background(Operation::SendFiles).run(|| {
            let timer = Timer::start(Stage::Wlan);
            timer.finish(Some(Reason::Timeout));
            Timer::fallback(FallbackRoute::WlanToBle, Reason::Timeout);
        });
        Trace::background(Operation::Login).run(|| tracing::info!("示例登录"));
        let token_wait_ms: f64 = 13.25;
        tracing::info!(
            kcp_file_id = 1234567_u64,
            quota_pct = 30_u8,
            token_wait_ms,
            slot_wait_ms = 29.5_f64,
            burst_loss_shrinks = 2_u64,
            bytes = 15_728_640_u64,
            elapsed_ms = 1_200_u64,
            throughput_mb_s = 12.5_f64,
            srtt_ms = 2.75_f64,
            retransmits = 3_u64,
            rmt_wnd = 1024_u16,
            "KCP 文件流示例"
        );
        tracing::debug!(
            kcp_file_id = 1234567_u64,
            stream_elapsed_ms = 1_000_u64,
            sample_bytes = 0_u64,
            throughput_mb_s = 0.0_f64,
            "KCP 文件流采样示例"
        );
    });
    storage::append(dir, "app.log", &rows, storage::LIMIT, true).unwrap();
}

#[test]
fn static_catalog_drops_dynamic_payloads_and_keeps_operation_metadata() {
    let private = "fixture-secret";
    let trace = Trace::new(Operation::SendFiles, 7);
    let rows = capture(|| {
        trace.run(|| {
            let timer = Timer::start(Stage::Wlan);
            tracing::warn!(
                tid = private,
                password = private,
                bytes = 42u64,
                "测试失败 {private}"
            );
            Timer::fallback(FallbackRoute::WlanToBle, Reason::Timeout);
            timer.finish(Some(Reason::Timeout));
        })
    });
    assert_eq!(rows.len(), 4);
    assert!(rows
        .iter()
        .all(|row| row.trace == Some(trace) && row.business() == "互传"));
    assert_eq!(rows[1].message, "测试失败 {private}");
    assert_eq!(rows[1].metrics.bytes, Some(42));
    assert!(rows[1].metrics.link.is_some());
    assert_eq!(rows[2].step.unwrap().stage, Stage::Fallback);
    assert_eq!(rows[2].step.unwrap().route, Some(FallbackRoute::WlanToBle));
    assert_eq!(rows[3].step.unwrap().reason, Some(Reason::Timeout));
    assert!(rows[3].step.unwrap().elapsed_ms.is_some());
    assert!(!serde_json::to_string(&rows).unwrap().contains(private));
    assert!(Trace::current().is_none());
}

#[test]
fn metrics_capture_numeric_protocol_status_and_stay_backward_compatible() {
    let secret = "fixture-secret";
    let rows = capture(|| {
        tracing::warn!(
            status = 52017u32,
            code = "authentication_failed",
            peer = secret,
            "协议拒绝 {secret}"
        );
        tracing::info!(configuration = -2i32, "屏幕配置测试");
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].metrics.status, Some(52017));
    assert_eq!(rows[0].metrics.code, Some(Reason::Authentication));
    assert_eq!(rows[1].metrics.status, Some(-2));
    assert!(!serde_json::to_string(&rows).unwrap().contains(secret));

    // 旧版不含 status 字段的记录仍能通过 Record::checked 校验。
    let mut legacy = serde_json::to_value(&rows[0]).unwrap();
    legacy["metrics"].as_object_mut().unwrap().remove("status");
    let checked = Record::checked(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(checked.metrics.status, None);
    assert_eq!(checked.metrics.code, Some(Reason::Authentication));
}

#[test]
fn metrics_capture_u128_and_i128_elapsed_ms() {
    let rows = capture(|| {
        tracing::info!(elapsed_ms = 135u128, "耗时指标 u128 测试");
        tracing::info!(elapsed_ms = -5i128, "负数耗时忽略测试");
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].metrics.elapsed_ms, Some(135));
    assert_eq!(rows[1].metrics.elapsed_ms, None);
}

#[test]
fn session_end_metrics_preserve_code_signed_status_and_elapsed_while_stripping_error() {
    let secret = "fixture-private-device-token";
    let rows = capture(|| {
        tracing::warn!(
            code = "invalid_argument",
            status = -107i64,
            elapsed_ms = 245u64,
            error = %secret,
            "WLAN 入站会话结束"
        );
        tracing::warn!(
            code = "authentication_failed",
            status = 16037i64,
            elapsed_ms = 89u64,
            error = %secret,
            "WLAN 主动会话结束"
        );
        tracing::info!(
            code = "timeout",
            status = -109i64,
            elapsed_ms = 20001u64,
            error = %secret,
            "BLE 主动会话结束"
        );
    });
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].metrics.code, Some(Reason::InvalidInput));
    assert_eq!(rows[0].metrics.status, Some(-107));
    assert_eq!(rows[0].metrics.elapsed_ms, Some(245));
    assert_eq!(rows[1].metrics.code, Some(Reason::Authentication));
    assert_eq!(rows[1].metrics.status, Some(16037));
    assert_eq!(rows[1].metrics.elapsed_ms, Some(89));
    assert_eq!(rows[2].metrics.code, Some(Reason::Timeout));
    assert_eq!(rows[2].metrics.status, Some(-109));
    assert_eq!(rows[2].metrics.elapsed_ms, Some(20001));
    assert!(!serde_json::to_string(&rows).unwrap().contains(secret));
}

#[test]
fn fallback_route_is_optional_for_older_rows_and_separate_from_failures() {
    let temp = tempfile::tempdir().unwrap();
    write_example(temp.path());
    let path = export(temp.path(), temp.path(), &"fixture").unwrap();
    let json: serde_json::Value =
        serde_json::from_reader(GzDecoder::new(fs::File::open(path).unwrap())).unwrap();
    assert_eq!(json["totals"]["fallback"], 1);
    assert_eq!(json["totals"]["completed"], 1);
    assert_eq!(json["totals"]["failed"], 1);
    let mut row = json["events"][2].clone();
    assert_eq!(row["step"]["route"], "WlanToBle");
    row["step"].as_object_mut().unwrap().remove("route");
    let old = Record::checked(&serde_json::to_vec(&row).unwrap()).unwrap();
    assert_eq!(old.step.unwrap().stage, Stage::Fallback);
    assert!(old.step.unwrap().route.is_none());
}

#[test]
fn rotation_clear_and_export_respect_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let settings = Settings {
        level: Level::Debug,
        backups: 3,
    };
    settings.save(dir).unwrap();
    fs::write(dir.join("clipboard.db"), b"fixture-private").unwrap();
    fs::write(dir.join("unrelated.log"), b"fixture-private").unwrap();
    for i in 1..=5 {
        storage::append(dir, "app.log", &[Record::loss(Role::App, i)], 1, false).unwrap();
    }
    assert!(dir.join("app.log.3").exists());
    assert!(!dir.join("app.log.4").exists());
    fs::write(dir.join("ui.log"), b"fixture-private\n").unwrap();
    let mut forged = Record::loss(Role::Confirm, 2);
    forged.message = "fixture-private".into();
    storage::append(dir, "confirm.log", &[forged], 1000, true).unwrap();
    let crash = Record::panic(
        Role::Mirror,
        3,
        "0: xiaomi_interconnect::example\n at /fixture-private\n1: fixture-private",
    );
    assert_eq!(crash.stack, vec!["xiaomi_interconnect::example"]);
    storage::append(dir, "panic.log", &[crash], 1000, true).unwrap();
    let report = recent(dir, None).unwrap().unwrap();
    assert!(recent(dir, Some(report.revision)).unwrap().is_none());
    assert_eq!(report.settings, settings);
    assert_eq!(report.rows.len(), 5);
    assert_eq!(report.skipped, 2);
    let path = export(dir, dir, &"fixture-environment").unwrap();
    let mut json = String::new();
    GzDecoder::new(fs::File::open(&path).unwrap())
        .read_to_string(&mut json)
        .unwrap();
    assert!(!json.contains("fixture-private"));
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["events"].as_array().unwrap().len(), 5);
    assert_eq!(value["totals"]["skipped"], 2);
    Settings::default().save(dir).unwrap();
    assert!(!dir.join("app.log.2").exists());
    let before = Record::loss(Role::App, 9);
    clear(dir).unwrap();
    storage::append(dir, "app.log", &[before], 1000, true).unwrap();
    assert_eq!(
        recent(dir, Some(report.revision)).unwrap().unwrap().bytes,
        0
    );
    for keep in [
        path,
        dir.join("clipboard.db"),
        dir.join("unrelated.log"),
        dir.join("logging.json"),
    ] {
        assert!(keep.exists());
    }
}

#[test]
fn worker_drains_and_reports_overflow_and_honors_reload() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let settings = Settings {
        level: Level::Info,
        backups: 1,
    };
    let (filter, handle) = reload::Layer::new(settings.filter());
    let health = Arc::<Health>::default();
    let (tx, rx) = mpsc::sync_channel(2);
    let layer = LogLayer {
        role: Role::Ui,
        tx,
        health: health.clone(),
    };
    let mut worker = Worker {
        dir: dir.to_owned(),
        role: Role::Ui,
        health: health.clone(),
        settings,
        filter: handle,
    };
    tracing::subscriber::with_default(Registry::default().with(filter).with(layer), || {
        tracing::debug!("不应写入");
        tracing::info!("第一条");
        Settings {
            level: Level::Debug,
            backups: 1,
        }
        .save(dir)
        .unwrap();
        worker.refresh();
        tracing::debug!("调试已开启");
        tracing::info!("队列已满");
        assert_eq!(health.lost.load(Ordering::Relaxed), 1);
        health.stopping.store(true, Ordering::Release);
        worker.run(rx);
    });
    let report = recent(dir, None).unwrap().unwrap();
    assert_eq!(report.rows.len(), 3);
    assert!(report.rows.iter().any(|row| row.message == "调试已开启"));
    assert!(report.rows.iter().any(|row| row.metrics.count == Some(1)));
}

#[tokio::test]
async fn trace_is_local_to_each_future_and_inherited_on_blocking_pool() {
    let a = Trace::new(Operation::Login, 1);
    let b = Trace::new(Operation::Device, 2);
    async fn observed() -> Option<Trace> {
        tokio::task::yield_now().await;
        tokio::task::spawn_blocking(Trace::inherit(Trace::current))
            .await
            .unwrap()
    }
    let seen = tokio::join!(a.scope(observed()), b.scope(observed()));
    assert_eq!(seen, (Some(a), Some(b)));
    assert_eq!(Trace::current(), None);
}

#[cfg(unix)]
#[test]
fn links_cannot_redirect_writes_or_exports() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let target = dir.join("fixture");
    fs::write(&target, b"fixture-private").unwrap();
    std::os::unix::fs::symlink(&target, dir.join("app.log")).unwrap();
    assert!(storage::append(dir, "app.log", &[Record::loss(Role::App, 1)], 1, false).is_err());
    assert!(export(dir, dir, &()).is_err());
    assert!(clear(dir).is_err());
    assert_eq!(fs::read(target).unwrap(), b"fixture-private");
}
