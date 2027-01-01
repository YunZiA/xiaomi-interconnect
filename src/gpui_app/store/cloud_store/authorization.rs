//! 云服务四页共用一个可信设备安全验证弹窗与验证码输入框。退登、关闭异常提示或验证通过即清空状态。

use super::CloudStore;
use crate::application_api::CloudAuthorization;
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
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
            message: tr!(cloud::verify_encryption).to_owned(),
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
            TextInput::new_localized(cx, || tr!(cloud::verification_code_hint), true)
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
                        tr!(cloud::enter_the_6_digit_code).into(),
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
                    (false, Ok(models)) if !models.is_empty() => tr!(
                        cloud::code_sent_to_devices,
                        models.join(tr!(common::list_separator))
                    ),
                    (false, Ok(_)) => tr!(cloud::code_sent).into(),
                    (false, Err(_)) => tr!(cloud::send_code_failed).into(),
                    (true, _) => tr!(cloud::verify_failed).into(),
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
