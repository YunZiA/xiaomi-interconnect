//! 运行时侧单一数据源自动更新状态机与后台巡检调度器。
//!
//! 守护进程独占该状态机，负责读取/持久化更新偏好、防并发重复检查或下载、
//! 后台流式下载与 `SHA-256` 校验，以及协调原地替换与重启。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::sync::watch;

use crate::application_events::Domain;
use crate::host::config::AppConfig;
use crate::host::updater::fetch::{download_and_verify, fetch_channel_manifest, FetchOutcome};
use crate::host::updater::installer::{
    detect_install_mode, prepare_apply_or_open, select_best_asset, PlatformInstallMode,
};
use crate::host::updater::version::{
    build_applicable_release_notes, evaluate_manifest, BuildIdentity,
};
use crate::host::updater::{
    staging_dir, ApplyAction, AvailableUpdate, InstallCapability, StagedUpdateMeta,
    UpdateAvailabilityKind, UpdateChannel, UpdaterPhase, UpdaterView, PROJECT_RELEASES_URL,
};

use super::{runtime_build_id, Runtime};

const INITIAL_BACKGROUND_CHECK_DELAY: Duration = Duration::from_secs(25);
const BACKGROUND_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);

struct UpdaterInner {
    phase: UpdaterPhase,
    last_checked_unix_ms: Option<i64>,
    checking: bool,
    downloading: bool,
    cancel_tx: Option<watch::Sender<bool>>,
}

/// 挂在 [`Runtime`] 上的更新状态控制器。
pub(crate) struct RuntimeUpdater {
    identity: BuildIdentity,
    install_mode: PlatformInstallMode,
    inner: Mutex<UpdaterInner>,
    scheduler_started: AtomicBool,
}

impl RuntimeUpdater {
    /// 构造初始状态机；若暂存目录已有有效且未生效的已校验更新包则直接恢复为 `ReadyToInstall`。
    pub(crate) fn new(data_dir: &Path) -> Self {
        let identity = BuildIdentity::parse(env!("CARGO_PKG_VERSION"), runtime_build_id());
        let install_mode = detect_install_mode();
        let initial_phase = restore_staged_phase(data_dir, &identity.raw_build_id)
            .unwrap_or(UpdaterPhase::Idle);

        Self {
            identity,
            install_mode,
            inner: Mutex::new(UpdaterInner {
                phase: initial_phase,
                last_checked_unix_ms: None,
                checking: false,
                downloading: false,
                cancel_tx: None,
            }),
            scheduler_started: AtomicBool::new(false),
        }
    }

    fn effective_channel(&self, config: &AppConfig) -> UpdateChannel {
        config.update_channel.unwrap_or_else(|| {
            UpdateChannel::default_for_build_id(env!("CARGO_PKG_VERSION"), &self.identity.raw_build_id)
        })
    }

    fn effective_auto_download(&self, config: &AppConfig, channel: UpdateChannel) -> bool {
        config
            .auto_download_updates
            .unwrap_or_else(|| channel.default_auto_download())
    }
}

fn restore_staged_phase(data_dir: &Path, current_build_id: &str) -> Option<UpdaterPhase> {
    let meta_path = staging_dir(data_dir).join("staged-meta.json");
    let raw = std::fs::read_to_string(&meta_path).ok()?;
    let meta: StagedUpdateMeta = serde_json::from_str(&raw).ok()?;
    if meta.target.build_id == current_build_id || !meta.staged_path.is_file() {
        return None;
    }
    Some(UpdaterPhase::ReadyToInstall {
        target: meta.target,
        staged_path: meta.staged_path,
        install_command_hint: meta.install_command_hint,
    })
}

fn persist_staged_meta(data_dir: &Path, meta: &StagedUpdateMeta) {
    let dir = staging_dir(data_dir);
    if std::fs::create_dir_all(&dir).is_ok() {
        if let Ok(bytes) = serde_json::to_vec_pretty(meta) {
            let _ = crate::host::atomic_file::write(&dir.join("staged-meta.json"), &bytes);
        }
    }
}

impl Runtime {
    /// 读取当前自动更新视图快照（单源汇总配置偏好与运行时状态机）。
    pub(crate) fn updater_view(&self) -> UpdaterView {
        let config = self.settings.read().ok().map(|g| g.clone());
        let (channel, auto_check_enabled, auto_download_enabled, ignored_build_id) =
            if let Some(cfg) = config.as_ref() {
                let channel = self.updater.effective_channel(cfg);
                let auto_download = self.updater.effective_auto_download(cfg, channel);
                (
                    channel,
                    cfg.auto_check_updates,
                    auto_download,
                    cfg.ignored_update_build_id.clone(),
                )
            } else {
                let channel = UpdateChannel::default_for_build_id(
                    env!("CARGO_PKG_VERSION"),
                    &self.updater.identity.raw_build_id,
                );
                (channel, true, channel.default_auto_download(), None)
            };

        let guard = self
            .updater
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        UpdaterView {
            channel,
            installed_is_nightly: self.updater.identity.is_nightly(),
            installed_is_dev_source: self.updater.identity.is_dev_source(),
            auto_check_enabled,
            auto_download_enabled,
            ignored_build_id,
            last_checked_unix_ms: guard.last_checked_unix_ms,
            phase: guard.phase.clone(),
        }
    }

    /// 生产守护进程启动后拉起后台定时巡检任务（单元测试与本地源码构建不自动发起网络请求）。
    pub(crate) fn start_update_scheduler(self: &Arc<Self>) {
        if self.updater.identity.is_dev_source() {
            return;
        }
        if self
            .updater
            .scheduler_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }

        let runtime = Arc::downgrade(self);
        crate::host::async_rt::shared_runtime().spawn(async move {
            tokio::time::sleep(INITIAL_BACKGROUND_CHECK_DELAY).await;
            loop {
                let Some(rt) = runtime.upgrade() else {
                    break;
                };
                if rt.is_closed() {
                    break;
                }
                let view = rt.updater_view();
                if view.auto_check_enabled {
                    rt.run_update_check(false).await;
                }
                drop(rt);
                tokio::time::sleep(BACKGROUND_CHECK_INTERVAL).await;
            }
        });
    }

    /// 切换更新通道并持久化，同时清空旧通道的暂存提示并立即按新通道检查。
    pub(crate) fn set_update_channel(self: &Arc<Self>, channel: UpdateChannel) -> Result<()> {
        self.settings.update(
            |cfg| {
                cfg.update_channel = Some(channel);
            },
            |_| Ok(()),
        )?;
        {
            let mut guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            guard.downloading = false;
            guard.phase = UpdaterPhase::Idle;
        }
        self.changes.notify(Domain::Updater);
        self.check_for_updates_now();
        Ok(())
    }

    /// 开关后台自动检查更新。
    pub(crate) fn set_auto_check_updates(&self, enabled: bool) -> Result<()> {
        self.settings.update(
            |cfg| {
                cfg.auto_check_updates = enabled;
            },
            |_| Ok(()),
        )?;
        self.changes.notify(Domain::Updater);
        Ok(())
    }

    /// 开关后台自动静默下载更新。
    pub(crate) fn set_auto_download_updates(&self, enabled: bool) -> Result<()> {
        self.settings.update(
            |cfg| {
                cfg.auto_download_updates = Some(enabled);
            },
            |_| Ok(()),
        )?;
        self.changes.notify(Domain::Updater);
        Ok(())
    }

    /// 记录或清除用户忽略的远端构建标识。
    pub(crate) fn set_ignored_update_build(&self, build_id: Option<String>) -> Result<()> {
        self.settings.update(
            |cfg| {
                cfg.ignored_update_build_id = build_id.filter(|s| !s.trim().is_empty());
            },
            |_| Ok(()),
        )?;
        self.changes.notify(Domain::Updater);
        Ok(())
    }

    /// 手动立即检查更新（允许本地源码构建查看远端最新版本）。
    pub(crate) fn check_for_updates_now(self: &Arc<Self>) {
        let rt = Arc::clone(self);
        crate::host::async_rt::shared_runtime().spawn(async move {
            rt.run_update_check(true).await;
        });
    }

    async fn run_update_check(self: &Arc<Self>, manual: bool) {
        let view = self.updater_view();
        let channel = view.channel;
        {
            let mut guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.checking || guard.downloading {
                return;
            }
            guard.checking = true;
            if manual || matches!(guard.phase, UpdaterPhase::Idle | UpdaterPhase::Error { .. }) {
                guard.phase = UpdaterPhase::Checking;
            }
        }
        self.changes.notify(Domain::Updater);

        let result = fetch_channel_manifest(channel).await;
        let now_ms = chrono::Utc::now().timestamp_millis();

        let auto_download_target = {
            let mut guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.checking = false;
            guard.last_checked_unix_ms = Some(now_ms);

            match result {
                Ok(FetchOutcome::NoPublishedRelease) => {
                    guard.phase = UpdaterPhase::NoPublishedRelease;
                    None
                }
                Ok(FetchOutcome::Manifest(manifest)) => {
                    match evaluate_manifest(&self.updater.identity, channel, &manifest) {
                        None => {
                            guard.phase = UpdaterPhase::UpToDate;
                            None
                        }
                        Some(availability) => {
                            if let Some(asset) =
                                select_best_asset(&manifest, &self.updater.install_mode)
                            {
                                let target = AvailableUpdate {
                                    channel: manifest.channel,
                                    availability,
                                    release_version: manifest.release_version.clone(),
                                    base_version: manifest.base_version.clone(),
                                    build_id: manifest.build_id.clone(),
                                    git_sha: manifest.git_sha.clone(),
                                    published_at: manifest.published_at_utc.clone(),
                                    html_url: manifest.html_url.clone(),
                                    release_notes: build_applicable_release_notes(
                                        &self.updater.identity,
                                        availability,
                                        &manifest,
                                    ),
                                    asset_name: asset.name.clone(),
                                    asset_url: asset.url.clone(),
                                    asset_sha256: asset.sha256.clone(),
                                    asset_size: asset.size,
                                    capability: self.updater.install_mode.capability(),
                                };

                                // 若同 build_id 已校验就绪在暂存目录，直接维持 ReadyToInstall。
                                let already_ready = matches!(
                                    &guard.phase,
                                    UpdaterPhase::ReadyToInstall {
                                        target: existing,
                                        staged_path,
                                        ..
                                    } if existing.build_id == target.build_id && staged_path.is_file()
                                );
                                if already_ready {
                                    None
                                } else {
                                    let should_auto_download = !manual
                                        && view.auto_download_enabled
                                        && !self.updater.identity.is_dev_source()
                                        && availability == UpdateAvailabilityKind::Upgrade
                                        && target.capability == InstallCapability::InAppRestart
                                        && view.ignored_build_id.as_deref()
                                            != Some(target.build_id.as_str());
                                    guard.phase = UpdaterPhase::Available(target.clone());
                                    should_auto_download.then_some(target)
                                }
                            } else {
                                guard.phase = UpdaterPhase::Error {
                                    message: "当前系统架构在发布清单中未找到对应安装包".into(),
                                    fallback_url: manifest.html_url,
                                };
                                None
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, ?channel, "检查 GitHub 更新失败");
                    if manual {
                        guard.phase = UpdaterPhase::Error {
                            message: err.to_string(),
                            fallback_url: PROJECT_RELEASES_URL.to_owned(),
                        };
                    } else if matches!(guard.phase, UpdaterPhase::Checking) {
                        guard.phase = UpdaterPhase::Idle;
                    }
                    None
                }
            }
        };
        self.changes.notify(Domain::Updater);

        if let Some(target) = auto_download_target {
            self.spawn_download_for_target(target);
        }
    }

    /// 启动当前可用更新包的流式下载与 `SHA-256` 校验。
    pub(crate) fn start_update_download(self: &Arc<Self>) -> Result<()> {
        let target = {
            let guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.downloading {
                return Ok(());
            }
            match &guard.phase {
                UpdaterPhase::Available(target) => target.clone(),
                UpdaterPhase::ReadyToInstall { .. } => return Ok(()),
                _ => bail!("当前没有可下载的更新版本"),
            }
        };
        self.spawn_download_for_target(target);
        Ok(())
    }

    fn spawn_download_for_target(self: &Arc<Self>, target: AvailableUpdate) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.downloading {
                return;
            }
            guard.downloading = true;
            guard.cancel_tx = Some(cancel_tx);
            guard.phase = UpdaterPhase::Downloading {
                target: target.clone(),
                downloaded_bytes: 0,
                total_bytes: target.asset_size,
            };
        }
        self.changes.notify(Domain::Updater);

        let rt = Arc::clone(self);
        crate::host::async_rt::shared_runtime().spawn(async move {
            let dir = staging_dir(&rt.config.data_dir);
            let progress_rt = Arc::clone(&rt);
            let progress_target = target.clone();
            let download_res = download_and_verify(
                &target.asset_url,
                &target.asset_sha256,
                &dir,
                &target.asset_name,
                cancel_rx,
                move |downloaded_bytes, total_bytes| {
                    let mut guard = progress_rt
                        .updater
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.downloading {
                        guard.phase = UpdaterPhase::Downloading {
                            target: progress_target.clone(),
                            downloaded_bytes,
                            total_bytes,
                        };
                    }
                    drop(guard);
                    progress_rt.changes.notify(Domain::Updater);
                },
            )
            .await;

            {
                let mut guard = rt
                    .updater
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let was_cancelled = guard
                    .cancel_tx
                    .as_ref()
                    .is_some_and(|tx| *tx.borrow());
                guard.downloading = false;
                guard.cancel_tx = None;

                match download_res {
                    Ok(staged_path) => {
                        let hint = rt.updater.install_mode.install_command_hint(&staged_path);
                        let meta = StagedUpdateMeta {
                            target: target.clone(),
                            staged_path: staged_path.clone(),
                            install_command_hint: hint.clone(),
                        };
                        persist_staged_meta(&rt.config.data_dir, &meta);
                        tracing::info!(
                            version = %target.release_version,
                            path = %staged_path.display(),
                            "更新包下载并完成 SHA-256 校验"
                        );
                        guard.phase = UpdaterPhase::ReadyToInstall {
                            target,
                            staged_path,
                            install_command_hint: hint,
                        };
                    }
                    Err(_err) if was_cancelled => {
                        tracing::info!("已取消更新包下载");
                        guard.phase = UpdaterPhase::Available(target);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "下载或校验更新包失败");
                        guard.phase = UpdaterPhase::Error {
                            message: err.to_string(),
                            fallback_url: target.html_url,
                        };
                    }
                }
            }
            rt.changes.notify(Domain::Updater);
        });
    }

    /// 取消正在进行中的更新下载。
    pub(crate) fn cancel_update_download(&self) {
        let mut guard = self
            .updater
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.cancel_tx.as_ref() {
            let _ = tx.send(true);
        }
        if let UpdaterPhase::Downloading { target, .. } = &guard.phase {
            guard.phase = UpdaterPhase::Available(target.clone());
        }
        drop(guard);
        self.changes.notify(Domain::Updater);
    }

    /// 应用已校验就绪的更新包（原地替换并安排重启，或由系统打开安装包）。
    pub(crate) fn apply_ready_update(&self, reopen_ui: bool) -> Result<ApplyAction> {
        let staged_path = {
            let guard = self
                .updater
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &guard.phase {
                UpdaterPhase::ReadyToInstall { staged_path, .. } => staged_path.clone(),
                _ => bail!("尚未下载并校验就绪的更新包"),
            }
        };

        let custom_data_dir = (self.config.data_dir != crate::paths::default_data_directory())
            .then_some(self.config.data_dir.as_path());
        prepare_apply_or_open(
            &staged_path,
            &self.updater.install_mode,
            reopen_ui,
            custom_data_dir,
        )
    }
}
