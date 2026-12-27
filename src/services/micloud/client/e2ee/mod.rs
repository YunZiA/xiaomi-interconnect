//! 小米云高级数据保护。参考小米互联服务 4.0.5 所带 MiCloud E2EE SDK 2.0.0。
//! 只有可信设备验证成功、两个业务的密钥版本都齐备后，才允许本次登录会话访问密文。

mod authorization;
#[cfg(test)]
mod authorization_tests;
mod records;
#[cfg(test)]
mod tests;
mod ticket;
pub(super) use records::Record;

use super::{request, MiCloudAccountClient};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use zeroize::Zeroizing;

type Secret = Zeroizing<Vec<u8>>;
type Versions = BTreeMap<u64, Secret>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Business {
    Gallery,
    Micloud,
}

impl Business {
    fn namespace(self) -> &'static str {
        match self {
            Self::Gallery => "gallery",
            Self::Micloud => "micloud",
        }
    }
}

pub(super) struct Keys {
    gallery: Versions,
    micloud: Versions,
}

impl Keys {
    fn versions(&self, business: Business) -> &Versions {
        match business {
            Business::Gallery => &self.gallery,
            Business::Micloud => &self.micloud,
        }
    }

    fn current(&self, version: u64) -> bool {
        self.gallery.keys().next_back() == Some(&version)
            && self.micloud.keys().next_back() == Some(&version)
    }
}

fn decode(value: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .context("端到端加密字段编码错误")
}

fn number(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .context("端到端加密数字字段无效")
}

fn required() -> anyhow::Error {
    request::tagged_cloud_error(
        request::CloudSyncReason::E2eeRequired,
        "请通过可信设备验证后同步端到端加密内容",
    )
}

/// 每个账号代次独享，密钥不进入快照、调试输出或持久化凭据。
#[derive(Default)]
pub(super) struct Session {
    operation: tokio::sync::Mutex<()>,
    state: RwLock<Arc<State>>,
}

#[derive(Default)]
pub(super) enum State {
    #[default]
    Unknown,
    Plain,
    Locked,
    Ready(Keys),
}

impl Session {
    fn state(&self) -> Arc<State> {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 身份、授权或密钥版本发生变化时作废所有已准备的请求，避免重放过期的上传。
    fn replace(&self, old: &Arc<State>, new: State) -> Result<Arc<State>> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !Arc::ptr_eq(&state, old) {
            return Err(required());
        }
        *state = Arc::new(new);
        Ok(state.clone())
    }

    pub(super) fn protected(&self) -> bool {
        matches!(&*self.state(), State::Locked | State::Ready(_))
    }
}

impl MiCloudAccountClient {
    pub(super) fn check_account(&self) -> Result<()> {
        ensure!(
            self.cache_gate.as_ref().is_none_or(|gate| gate(&mut || {})),
            "登录会话已切换"
        );
        Ok(())
    }

    /// 同一业务调用的分页、分块及重试共用一次状态检查。查询失败时不推测账号处于普通模式。
    pub(super) async fn content_keys(&self) -> Result<Option<&Keys>> {
        self.content_state
            .get_or_init(|| async { self.refresh_protection().await.unwrap_or_default() })
            .await;
        self.checked_keys()
    }

    pub(super) fn checked_keys(&self) -> Result<Option<&Keys>> {
        self.check_account()?;
        let state = self.content_state.get().context("尚未检查云服务加密状态")?;
        if matches!(**state, State::Unknown) {
            anyhow::bail!("无法确认云服务加密状态，请稍后重试");
        }
        if !Arc::ptr_eq(state, &self.content_access.e2ee.state()) {
            return Err(required());
        }
        match &**state {
            State::Plain => Ok(None),
            State::Ready(keys) => Ok(Some(keys)),
            _ => Err(required()),
        }
    }

    pub(super) fn lock_content(&self) {
        if let Some(old) = self.content_state.get() {
            let _ = self.content_access.e2ee.replace(old, State::Locked);
        }
    }

    #[cfg(test)]
    pub(super) fn use_plain_fixture(&self) {
        let session = &self.content_access.e2ee;
        let plain = session.replace(&session.state(), State::Plain).unwrap();
        assert!(self.content_state.set(plain).is_ok());
    }
}
