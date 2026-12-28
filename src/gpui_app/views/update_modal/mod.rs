//! 工作台共享的更新弹窗。下载由后台持有，关闭弹窗只结束本次提示和重启确认。

mod layout;

use std::collections::HashSet;

use gpui::{Context, FocusHandle, Window};

use crate::application_api::{events::Domain, InstallCapability, UpdaterPhase, UpdaterView};
use crate::gpui_app::store::{ConfirmGuard, Confirmable, ViewServices};
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};

pub(crate) struct UpdateModal {
    services: ViewServices,
    confirm: ConfirmGuard,
    trap_focus: FocusHandle,
    /// 只在当前工作台存续期间去重。「忽略此版本」另由后台持久化。
    shown_builds: HashSet<String>,
    applying: bool,
}

impl_page_services!(UpdateModal);
impl WorkspacePage for UpdateModal {}

#[cfg(all(test, debug_assertions))]
pub(crate) fn sample_target() -> crate::application_api::AvailableUpdate {
    use crate::application_api::{
        AvailableUpdate, NoteCategoryGroup, UpdateAvailabilityKind, UpdateChannel, VersionNoteBlock,
    };
    AvailableUpdate {
        channel: UpdateChannel::Release,
        availability: UpdateAvailabilityKind::Upgrade,
        release_version: "0.2.0".into(),
        base_version: "0.2.0".into(),
        build_id: "example-build".into(),
        git_sha: "example".into(),
        published_at: "2026-12-26 00:00:00 UTC".into(),
        html_url: "https://example.invalid/releases".into(),
        release_notes: vec![VersionNoteBlock {
            version_label: "v0.2.0".into(),
            groups: vec![NoteCategoryGroup {
                category: "新增".into(),
                items: vec!["支持全平台自动更新".into()],
            }],
            omitted_count: 0,
        }],
        asset_name: "example-update.zip".into(),
        asset_url: "https://example.invalid/update.zip".into(),
        asset_sha256: "a".repeat(64),
        asset_size: 18_432_000,
        capability: InstallCapability::InAppRestart,
    }
}

impl UpdateModal {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        services.observe_domains(&[Domain::Updater, Domain::Mirror, Domain::Transfer], cx);
        Self {
            services,
            confirm: Default::default(),
            trap_focus: cx.focus_handle(),
            shown_builds: HashSet::new(),
            applying: false,
        }
    }

    /// 返回更新弹窗模态焦点陷阱句柄，供工作台在打开弹窗时聚焦。
    pub(crate) fn trap_focus(&self) -> FocusHandle {
        self.trap_focus.clone()
    }

    /// 后台静默下载期间不抢焦点，安装包就绪后再提示。手动查看不受去重限制。
    pub(crate) fn should_prompt(&self, updater: &UpdaterView) -> bool {
        updater.has_unread_badge()
            && updater
                .phase
                .target()
                .is_some_and(|target| !self.shown_builds.contains(&target.build_id))
    }

    fn ignore(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.snapshot(cx);
        let Some(target) = snapshot.updater.phase.target() else {
            return;
        };
        let build_id = target.build_id.clone();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.updater().ignore_build(Some(build_id.clone())).await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    if this
                        .snapshot(cx)
                        .updater
                        .phase
                        .target()
                        .is_some_and(|current| current.build_id == build_id)
                    {
                        cx.emit(PageEvent::CloseUpdate);
                    }
                    this.show_toast(crate::i18n::tr("已忽略该版本提醒", "Version skipped"), cx);
                }
                Err(err) => {
                    let msg = match crate::i18n::current_locale() {
                        crate::i18n::Locale::ZhCn => format!("忽略版本失败：{err}"),
                        crate::i18n::Locale::EnUs => format!("Failed to skip version: {err}"),
                    };
                    this.show_toast(msg, cx);
                }
            });
        })
        .detach();
    }

    fn download(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            if let Err(err) = client.updater().start_download().await {
                let _ = this.update(cx, |this, cx| {
                    let msg = match crate::i18n::current_locale() {
                        crate::i18n::Locale::ZhCn => format!("启动下载失败：{err}"),
                        crate::i18n::Locale::EnUs => format!("Failed to start download: {err}"),
                    };
                    this.show_toast(msg, cx);
                });
            }
        })
        .detach();
    }

    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            if let Err(err) = client.updater().cancel_download().await {
                let _ = this.update(cx, |this, cx| {
                    let msg = match crate::i18n::current_locale() {
                        crate::i18n::Locale::ZhCn => format!("取消下载失败：{err}"),
                        crate::i18n::Locale::EnUs => format!("Failed to cancel download: {err}"),
                    };
                    this.show_toast(msg, cx);
                });
            }
        })
        .detach();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self.snapshot(cx);
        let UpdaterPhase::ReadyToInstall { target, .. } = &snapshot.updater.phase else {
            return;
        };
        if self.applying {
            return;
        }
        // 点击时重新读取正在进行的任务，避免弹窗展示后才开始的投屏或互传被直接中断。
        if target.capability == InstallCapability::InAppRestart
            && (snapshot.mirror_active
                || snapshot
                    .transfers
                    .iter()
                    .any(|task| !task.is_complete && !task.failed))
            && !self.request_confirm(target.build_id.clone(), cx)
        {
            return;
        }
        self.applying = true;
        cx.notify();
        let client = self.client.clone();
        let win_handle = window.window_handle();
        cx.spawn(
            async move |this, cx| match client.updater().apply_ready(true).await {
                Ok(outcome) if outcome.restarting => {
                    cx.update(|cx| {
                        let _ = win_handle.update(cx, |_, window, _| window.remove_window());
                        cx.quit();
                    });
                }
                result => {
                    let _ = this.update(cx, |this, cx| {
                        this.applying = false;
                        match result {
                            Ok(_) => {
                                cx.emit(PageEvent::CloseUpdate);
                                this.show_toast(
                                    crate::i18n::tr("已打开安装包", "Installer opened"),
                                    cx,
                                );
                            }
                            Err(err) => {
                                let msg = match crate::i18n::current_locale() {
                                    crate::i18n::Locale::ZhCn => format!("启动更新失败：{err}"),
                                    crate::i18n::Locale::EnUs => {
                                        format!("Failed to start update: {err}")
                                    }
                                };
                                this.show_toast(msg, cx);
                            }
                        }
                        cx.notify();
                    });
                }
            },
        )
        .detach();
    }
}
