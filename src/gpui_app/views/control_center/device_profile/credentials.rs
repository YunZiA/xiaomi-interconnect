//! 证书按账号和设备类型复用。确认仅对发起选择的主副身份栏有效，签发后仍由用户选择身份。

use super::{ControlCenterModal, DeviceMode, DeviceProfileState, IdentityCredentials, ThemePalette};
use crate::gpui_app::{
    components::{tokens::FONT_CAPTION, ui_button, ButtonSize, ButtonVariant},
    store::Confirmable,
};
use crate::i18n::tr;
use gpui::{div, prelude::*, px, Context, Div};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Primary,
    Secondary,
}

#[derive(Clone, Copy)]
enum Enrolment {
    MacBook,
    OtherPc,
}

impl Enrolment {
    fn key(self, generation: u64, slot: Slot) -> String {
        let kind = match self {
            Self::MacBook => "macbook",
            Self::OtherPc => "other-pc",
        };
        let role = match slot {
            Slot::Primary => "primary",
            Slot::Secondary => "secondary",
        };
        format!("{kind}-enrol-{role}-{generation}")
    }

    fn status(self, profile: DeviceProfileState) -> IdentityCredentials {
        match self {
            Self::MacBook => profile.macbook_credentials,
            Self::OtherPc => profile.other_pc_credentials,
        }
    }
}

impl ControlCenterModal {
    /// 点击缺少证书的身份只展开确认行，重复点击身份选项也不会提交申请。
    pub(super) fn check_identity_credentials(
        &mut self,
        mode: DeviceMode,
        slot: Slot,
        current: DeviceProfileState,
        cx: &mut Context<Self>,
    ) -> bool {
        let identity = match mode {
            DeviceMode::OtherPc => Enrolment::OtherPc,
            DeviceMode::MacBook => Enrolment::MacBook,
            DeviceMode::XiaomiPc if slot == Slot::Secondary => {
                if matches!(current.pc_credentials, IdentityCredentials::Ready | IdentityCredentials::Present) {
                    return true;
                }
                self.show_toast(tr(
                    "请先将小米电脑设为主身份并完成认证",
                    "Select Xiaomi PC as primary and verify it first.",
                ), cx);
                return false;
            }
            DeviceMode::XiaomiPc | DeviceMode::XiaomiPad => return true,
        };
        match identity.status(current) {
            IdentityCredentials::SignedOut => {
                self.show_toast(tr("请先登录小米账号", "Sign in to your Xiaomi Account first"), cx);
            }
            IdentityCredentials::Missing => {
                let key = identity.key(self.client.account().generation(), slot);
                if !self.confirm.is_confirming(&key) {
                    self.request_confirm(key, cx);
                }
            }
            IdentityCredentials::Invalid => {
                self.show_toast(tr(
                    "独立证书或设备档案无效，请检查当前账号的身份配置",
                    "Check this account’s device profile and certificate.",
                ), cx);
            }
            IdentityCredentials::Present | IdentityCredentials::Ready => return true,
        }
        false
    }

    pub(super) fn identity_enrolment_row(
        &self,
        profile: DeviceProfileState,
        slot: Slot,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if !self.snapshot(cx).logged_in {
            return None;
        }
        let generation = self.client.account().generation();
        let identity = match [Enrolment::OtherPc, Enrolment::MacBook].into_iter()
            .find(|identity| self.confirm.is_confirming(&identity.key(generation, slot)))
        {
            Some(identity) => identity,
            None if slot == Slot::Secondary => return None,
            None if [Enrolment::OtherPc, Enrolment::MacBook].into_iter().any(|identity| {
                self.confirm.is_confirming(&identity.key(generation, Slot::Secondary))
            }) => return None,
            None if profile.mode == DeviceMode::OtherPc => Enrolment::OtherPc,
            None => Enrolment::MacBook,
        };
        if identity.status(profile) != IdentityCredentials::Missing {
            return None;
        }
        let key = identity.key(generation, slot);
        let confirming = self.confirm.is_confirming(&key);
        let (id, selector, description) = match identity {
            Enrolment::MacBook => ("ctrl-enrol-macbook", "settings-enrol-macbook", if confirming {
                tr(
                    "将用当前账号向小米申请新的 MacBook 证书，保留电脑证书。",
                    "Request a new MacBook certificate from Xiaomi and keep your PC certificate.",
                )
            } else {
                tr("首次使用 MacBook 需单独申请证书。", "MacBook requires a separate certificate.")
            }),
            Enrolment::OtherPc => ("ctrl-enrol-other-pc", "settings-enrol-other-pc", if confirming {
                tr(
                    "将用当前账号向小米申请「其他电脑」证书。保留当前身份和局域网接收设置。",
                    "Request an Other PC certificate from Xiaomi. Your identity and LAN receiver settings will stay unchanged.",
                )
            } else {
                tr("当前账号缺少「其他电脑」证书。", "This account needs an Other PC certificate.")
            }),
        };
        let label = if confirming {
            tr("确认向小米申请", "Confirm Request")
        } else {
            tr("申请独立证书", "Request Certificate")
        };
        Some(div().w_full().flex().items_center().justify_between().gap_2().py_1()
            .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION))
                .text_color(palette.text_secondary).child(description))
            .child(ui_button(id, label,
                if confirming { ButtonVariant::AccentTint } else { ButtonVariant::Subtle },
                ButtonSize::Sm, palette)
                .debug_selector(move || selector.into())
                .on_click(cx.listener(move |view, event: &gpui::ClickEvent, _, cx| {
                    // 确认说明必须已绘制，首次点击后的连击不能直接触发网络申请。
                    let current = view.snapshot(cx).device_profile;
                    if event.click_count() > 1 || view.setting_in_progress
                        || view.client.account().generation() != generation || current.mode != profile.mode
                        || current.custom_identities != profile.custom_identities
                        || current.identity_plan != profile.identity_plan
                        || identity.status(current) != IdentityCredentials::Missing
                        || confirming != view.confirm.is_confirming(&key)
                        || !view.request_confirm(key.clone(), cx)
                    {
                        return;
                    }
                    view.show_toast(tr("正在申请设备证书", "Requesting device certificate"), cx);
                    view.update_setting(
                        |_| {},
                        move |client| async move {
                            match identity {
                                Enrolment::MacBook => client.settings().enrol_new_macbook(generation).await,
                                Enrolment::OtherPc => client.settings().enrol_other_pc(generation).await,
                            }
                        },
                        Some(match identity {
                            Enrolment::MacBook => tr("MacBook 独立证书已就绪", "MacBook certificate is ready"),
                            Enrolment::OtherPc => tr("其他电脑证书已就绪", "Other PC certificate is ready"),
                        }),
                        tr("申请独立证书失败", "Failed to request certificate"),
                        cx,
                    );
                }))))
    }
}
