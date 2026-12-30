use super::*;
use crate::host::updater::fetch::FetchOutcome;
use crate::host::updater::version::BuildIdentity;
use crate::host::updater::{
    InstallCapability, UpdateAssetSpec, UpdateAvailabilityKind, UpdateChannel, UpdateManifest,
    UpdaterView,
};
use crate::runtime::updater::RuntimeUpdater;

fn stage(data_dir: &Path, suffix: &str) -> StagedUpdateMeta {
    let name = format!("xiaomi-interconnect-1.2.3-{suffix}");
    let payload = b"fixture";
    let dir = staging_dir(data_dir);
    std::fs::create_dir_all(&dir).unwrap();
    let staged_path = dir.join(&name);
    std::fs::write(&staged_path, payload).unwrap();
    let meta = StagedUpdateMeta {
        target: AvailableUpdate {
            channel: UpdateChannel::Release,
            availability: UpdateAvailabilityKind::Upgrade,
            release_version: "1.2.3".into(),
            base_version: "1.2.3".into(),
            build_id: "shared-build".into(),
            git_sha: String::new(),
            published_at: String::new(),
            html_url: String::new(),
            release_notes: Vec::new(),
            asset_name: name,
            asset_url: String::new(),
            asset_sha256: hex::encode(Sha256::digest(payload)),
            asset_size: payload.len() as u64,
            capability: InstallCapability::InAppRestart,
        },
        staged_path,
        install_command_hint: None,
    };
    persist(data_dir, &meta);
    meta
}

#[test]
fn arm64_appimage_restores_only_matching_architecture_and_format() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mode = PlatformInstallMode::LinuxAppImage {
        appimage_path: dir.join("fixture.AppImage"),
    };
    let restore_arm = || restore(dir, "installed", "linux-arm64", &mode);
    stage(dir, "linux-amd64.AppImage");
    assert!(restore_arm().is_none());
    stage(dir, "linux-arm64.tar.gz");
    assert!(restore_arm().is_none());
    let mut meta = stage(dir, "linux-arm64.AppImage");
    assert!(matches!(
        restore_arm(),
        Some(UpdaterPhase::ReadyToInstall { .. })
    ));
    assert!(restore(dir, "shared-build", "linux-arm64", &mode).is_none());

    meta.staged_path = staging_dir(dir).join("xiaomi-interconnect-1.2.3-linux-amd64.AppImage");
    persist(dir, &meta);
    assert!(restore_arm().is_none());
}

#[test]
fn rpm_install_rejects_staged_deb_and_regenerates_the_rpm_command() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let rpm = PlatformInstallMode::LinuxSystemRpm;
    let restore_rpm = || restore(dir, "installed", "linux-amd64", &rpm);
    let mut meta = stage(dir, "linux-amd64.deb");
    meta.target.capability = InstallCapability::OpenDownloadedPackage;
    persist(dir, &meta);
    assert!(restore_rpm().is_none());

    let mut meta = stage(dir, "linux-amd64.rpm");
    meta.target.capability = InstallCapability::OpenDownloadedPackage;
    meta.install_command_hint = Some("stale".into());
    persist(dir, &meta);
    assert!(matches!(
        restore_rpm(),
        Some(UpdaterPhase::ReadyToInstall {
            install_command_hint: Some(command),
            ..
        }) if command.starts_with("sudo dnf install ")
    ));
}

#[test]
fn same_build_does_not_reuse_another_architecture_or_changed_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mode = PlatformInstallMode::LinuxUserTarball {
        install_dir: dir.join("fixture"),
    };
    let amd = stage(dir, "linux-amd64.tar.gz");
    let ready = restore(dir, "installed", "linux-amd64", &mode).unwrap();
    let arm = stage(dir, "linux-arm64.tar.gz");
    assert!(!can_reuse(&ready, &arm.target));
    assert!(can_reuse(&ready, &amd.target));
    let mut replaced = amd.target.clone();
    replaced.asset_sha256 = "ff".repeat(32);
    assert!(!can_reuse(&ready, &replaced));
    std::fs::remove_file(amd.staged_path).unwrap();
    assert!(!can_reuse(&ready, &amd.target));
}

#[test]
fn modified_payload_returns_to_download_and_cannot_be_restored() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mode = PlatformInstallMode::LinuxAppImage {
        appimage_path: dir.join("fixture.AppImage"),
    };
    let meta = stage(dir, "linux-arm64.AppImage");
    let inner = CacheMutex::with_repair(
        UpdaterInner {
            phase: restore(dir, "installed", "linux-arm64", &mode).unwrap(),
            last_checked_unix_ms: None,
            checking: false,
            downloading: false,
            cancel_tx: None,
        },
        "自动更新状态测试",
        crate::runtime::updater::repair_updater_state as fn(&mut UpdaterInner),
    );
    assert_eq!(verified_path(&inner, dir).unwrap(), meta.staged_path);
    std::fs::write(&meta.staged_path, b"changed").unwrap();
    assert!(verified_path(&inner, dir).is_err());
    assert_eq!(inner.lock().phase, UpdaterPhase::Available(meta.target));
    assert!(restore(dir, "installed", "linux-arm64", &mode).is_none());
}

fn open_updater(dir: &Path) -> RuntimeUpdater {
    RuntimeUpdater::from_installation(
        dir,
        BuildIdentity::parse("1.2.2", "1.2.2+abcdef000000.20250101000000"),
        "linux-arm64",
        PlatformInstallMode::LinuxUserTarball {
            install_dir: dir.join("fixture"),
        },
    )
}

fn staged_release(dir: &Path) -> (RuntimeUpdater, UpdateManifest) {
    let target = stage(dir, "linux-arm64.tar.gz").target;
    let updater = open_updater(dir);
    assert!(matches!(
        updater.inner.lock().phase,
        UpdaterPhase::ReadyToInstall { .. }
    ));
    let manifest = UpdateManifest {
        schema_version: 1,
        channel: target.channel,
        base_version: target.base_version,
        release_version: target.release_version,
        tag: "v1.2.3".into(),
        build_id: target.build_id,
        git_sha: target.git_sha,
        published_at_utc: target.published_at,
        html_url: target.html_url,
        notes_markdown: String::new(),
        recent_releases: vec![],
        assets: vec![UpdateAssetSpec {
            name: target.asset_name,
            platform: "linux-arm64".into(),
            kind: "tar.gz".into(),
            url: target.asset_url,
            sha256: target.asset_sha256,
            size: target.asset_size,
        }],
    };
    (updater, manifest)
}

#[test]
fn republished_digest_cannot_restore_the_previous_package_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (updater, mut manifest) = staged_release(dir);
    let new_digest = hex::encode(Sha256::digest(b"new payload"));
    manifest.assets[0].sha256 = new_digest.clone();
    let view = UpdaterView {
        auto_download_enabled: false,
        ..Default::default()
    };
    assert!(updater
        .finish_check(dir, &view, false, Ok(FetchOutcome::Manifest(manifest)))
        .is_none());
    assert!(matches!(
        &updater.inner.lock().phase,
        UpdaterPhase::Available(target) if target.asset_sha256 == new_digest
    ));
    drop(updater);
    let reopened = open_updater(dir);
    assert_eq!(reopened.inner.lock().phase, UpdaterPhase::Idle);
    assert!(verified_path(&reopened.inner, dir).is_err());
}

#[test]
fn unchanged_manifest_and_network_errors_preserve_ready_package_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (updater, manifest) = staged_release(dir);
    let view = UpdaterView::default();
    let original = verified_path(&updater.inner, dir).unwrap();
    updater.finish_check(dir, &view, false, Ok(FetchOutcome::Manifest(manifest)));
    updater.finish_check(dir, &view, false, Err(anyhow::anyhow!("网络不可用")));
    drop(updater);
    let reopened = open_updater(dir);
    assert_eq!(verified_path(&reopened.inner, dir).unwrap(), original);
}

#[test]
fn manual_check_keeps_the_same_package_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (updater, manifest) = staged_release(dir);
    let view = UpdaterView {
        phase: updater.inner.lock().phase.clone(),
        ..Default::default()
    };
    updater.inner.lock().phase = UpdaterPhase::Checking;
    updater.finish_check(dir, &view, true, Ok(FetchOutcome::Manifest(manifest)));
    assert_eq!(updater.inner.lock().phase, view.phase);
    drop(updater);
    assert_eq!(open_updater(dir).inner.lock().phase, view.phase);
}

#[test]
fn withdrawn_asset_invalidates_staging_even_during_manual_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (updater, mut manifest) = staged_release(dir);
    let view = UpdaterView {
        phase: updater.inner.lock().phase.clone(),
        ..Default::default()
    };
    updater.inner.lock().phase = UpdaterPhase::Checking;
    manifest.assets.clear();
    updater.finish_check(dir, &view, true, Ok(FetchOutcome::Manifest(manifest)));
    assert!(matches!(
        updater.inner.lock().phase,
        UpdaterPhase::Error { .. }
    ));
    drop(updater);
    let reopened = open_updater(dir);
    assert_eq!(reopened.inner.lock().phase, UpdaterPhase::Idle);
}
