//! 业务按身份分配，配置保存设备类型而非主副位置。缺省项优先使用主身份。
//! 开放的组合数量由设置层限制，运行时按业务解析目标，不能因目标不可用而改投另一身份。

use super::DeviceMode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Business {
    Clipboard,
    Send,
    Receive,
    RemoteFile,
    Mirror,
    Notification,
    Ring,
    Hotspot,
}

impl Business {
    pub const ALL: [Self; 8] = [
        Self::Clipboard, Self::Send, Self::Receive, Self::RemoteFile,
        Self::Mirror, Self::Notification, Self::Ring, Self::Hotspot,
    ];
}

/// 具名字段保持旧配置可读。新业务缺省交给首个支持它的身份。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityPlan {
    pub secondary: Option<DeviceMode>,
    clipboard: Option<DeviceMode>,
    send: Option<DeviceMode>,
    receive: Option<DeviceMode>,
    remote_file: Option<DeviceMode>,
    mirror: Option<DeviceMode>,
    notification: Option<DeviceMode>,
    ring: Option<DeviceMode>,
    hotspot: Option<DeviceMode>,
}

impl IdentityPlan {
    pub fn supports(mode: DeviceMode, business: Business) -> bool {
        mode != DeviceMode::OtherPc || matches!(business,
            Business::Send | Business::Receive | Business::Clipboard | Business::RemoteFile)
    }

    /// 默认保留主身份已有业务。只把主身份不具备的业务交给副身份。
    pub fn pair(_primary: DeviceMode, secondary: DeviceMode) -> Self {
        Self { secondary: Some(secondary), ..Self::default() }
    }

    /// 配置层目前只开放一个副身份。装配和业务归属使用同一份有序清单。
    pub(crate) fn additional_modes(self) -> impl Iterator<Item = DeviceMode> {
        self.secondary.into_iter()
    }

    fn slot(&mut self, business: Business) -> &mut Option<DeviceMode> {
        match business {
            Business::Clipboard => &mut self.clipboard,
            Business::Send => &mut self.send,
            Business::Receive => &mut self.receive,
            Business::RemoteFile => &mut self.remote_file,
            Business::Mirror => &mut self.mirror,
            Business::Notification => &mut self.notification,
            Business::Ring => &mut self.ring,
            Business::Hotspot => &mut self.hotspot,
        }
    }

    pub fn assign(&mut self, business: Business, owner: DeviceMode) {
        *self.slot(business) = Some(owner);
    }

    pub fn owner(mut self, primary: DeviceMode, business: Business) -> Option<DeviceMode> {
        let selected = *self.slot(business);
        std::iter::once(primary).chain(self.additional_modes())
            .find(|&mode| selected.is_none_or(|id| mode == id) && Self::supports(mode, business))
    }

    /// 每次读盘和提交时都校验，旧版本客户端也不能绕过身份或业务限制。
    pub(crate) fn validate(mut self, primary: DeviceMode) -> anyhow::Result<()> {
        anyhow::ensure!(primary != DeviceMode::XiaomiPad && self.secondary != Some(DeviceMode::XiaomiPad),
            "小米平板与小米电脑共用档案，不支持自定义组合");
        anyhow::ensure!(self.secondary != Some(primary), "主副身份不能相同");
        for business in Business::ALL {
            anyhow::ensure!(self.slot(business).is_none() || self.owner(primary, business).is_some(),
                "业务被分配给未启用或不支持该业务的身份");
        }
        Ok(())
    }
}
