//! 云服务四页共用一个可信设备安全验证弹窗与验证码输入框。退登、关闭异常提示或验证通过即清空状态。

use super::CloudStore;
use crate::application_api::CloudAuthorization;
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{App, AppContext, Context, Entity, FocusHandle, Focusable};

#[derive(Default)]
pub(super) struct Verification {
    pub(super) modal_open: bool,
    pub(super) busy: bool,
    pub(super) pending_focus: bool,
    pub(super) hint: Option<(String, bool)>,
    input: Option<Entity<TextInput>>,
}

impl CloudStore {
    #[cfg(all(test, debug_assertions))]
    pub(crate) fn seed_auth_notice_for_test(&mut self, cx: &mut Context<Self>) {
        self.error = Some(super::CloudSyncNotice {
            message: tr(
                "云服务已开启端到端加密。请使用可信手机收到的验证码授权本次登录，继续同步笔记。",
                "End-to-end encryption is on. Enter the code sent to your trusted phone to sync Notes.",
            )
            .to_owned(),
            can_retry: false,
            needs_authorization: true,
            toast: String::new(),
        });
        self.show_code_input(cx);
        cx.notify();
    }

    pub(crate) fn is_auth_modal_open(&self) -> bool {
        self.auth.modal_open && self.error.as_ref().is_some_and(|n| n.needs_authorization)
    }

    pub(crate) fn open_auth_modal(&mut self, cx: &mut Context<Self>) {
        if !self.error.as_ref().is_some_and(|n| n.needs_authorization) {
            return;
        }
        self.auth.modal_open = true;
        if self.auth.input.is_some() {
            self.auth.pending_focus = true;
        }
        cx.notify();
    }

    /// 仅收起验证弹窗，保留云端异常横幅与已下发的验证码输入框，便于用户稍后继续输入。
    pub(crate) fn close_auth_modal(&mut self, cx: &mut Context<Self>) {
        if !self.auth.modal_open && !self.auth.pending_focus {
            return;
        }
        self.auth.modal_open = false;
        self.auth.pending_focus = false;
        cx.notify();
    }

    pub(crate) fn auth_hint(&self) -> Option<(&str, bool)> {
        self.auth
            .hint
            .as_ref()
            .map(|(message, is_error)| (message.as_str(), *is_error))
    }

    pub(crate) fn take_pending_auth_focus(&mut self, cx: &App) -> Option<FocusHandle> {
        if !std::mem::take(&mut self.auth.pending_focus) {
            return None;
        }
        self.auth
            .input
            .as_ref()
            .map(|input| input.read(cx).focus_handle(cx))
    }

    pub(crate) fn verification_input(&self) -> Option<Entity<TextInput>> {
        self.auth.input.clone()
    }

    pub(crate) fn verifying(&self) -> bool {
        self.auth.busy
    }

    pub(super) fn show_code_input(&mut self, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("6 位数字验证码", "6-digit code"), true)
                .with_tab_index(1)
        });
        cx.subscribe(&input, |store, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Submitted(_)) {
                store.authorize(true, cx);
            }
        })
        .detach();
        self.auth.input = Some(input);
        self.auth.pending_focus = true;
    }

    /// 同一次授权期间不并发重发验证码或拉取快照。
    pub(crate) fn authorize(&mut self, verify: bool, cx: &mut Context<Self>) {
        self.align_account(cx);
        if self.auth.busy
            || self.syncing
            || !self.error.as_ref().is_some_and(|n| n.needs_authorization)
        {
            return;
        }
        let session = self.session(cx);
        if !session.is_current() {
            return;
        }
        let action = if verify {
            let Some(input) = &self.auth.input else {
                return;
            };
            let code = input.read(cx).text();
            if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
                self.feedback.update(cx, |bus, cx| {
                    bus.toast(
                        tr("请输入六位数字验证码", "Enter the 6-digit code.").into(),
                        cx,
                    )
                });
                return;
            }
            CloudAuthorization::Verify(code)
        } else {
            CloudAuthorization::Send
        };
        self.auth.input = None;
        self.auth.busy = true;
        self.auth.pending_focus = false;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = session.authorize(action).await;
            let _ = this.update(cx, |store, cx| {
                if !session.is_current() || !store.auth.busy {
                    return;
                }
                store.auth.busy = false;
                if verify && result.is_ok() {
                    store.auth = Default::default();
                    store.sync_all(cx);
                    return;
                }
                let show_input = verify || result.is_ok();
                let is_error = result.is_err();
                let hint = match (verify, result) {
                    (false, Ok(models)) if !models.is_empty() => match current_locale() {
                        Locale::ZhCn => {
                            format!("验证码已发送，请查看 {} 上的通知。", models.join("、"))
                        }
                        Locale::EnUs => format!(
                            "Check the notification on {} for your code.",
                            models.join(", ")
                        ),
                    },
                    (false, Ok(_)) => tr(
                        "验证码已发送，请查看可信设备上的通知。",
                        "Check your trusted device for the verification code.",
                    )
                    .into(),
                    (false, Err(_)) => tr(
                        "发送失败，请确认可信设备在线，稍后重试。",
                        "Could not send the code. Check that your trusted device is online and try again.",
                    )
                    .into(),
                    (true, _) => tr(
                        "验证未完成，请检查验证码和网络，或重新发送。",
                        "Check your code and connection or request a new code.",
                    )
                    .into(),
                };
                store.auth.hint = Some((hint, is_error));
                if show_input {
                    store.show_code_input(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}
