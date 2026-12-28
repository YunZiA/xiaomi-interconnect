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

use super::{request, CloudContentScope, MiCloudAccountClient};
use crate::host::lock_policy::CriticalRwLock;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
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
    /// 每次完整授权重新生成。仅用于区分跨 IPC 的内容代次，不能凭此取得密钥。
    pub(super) authorization_id: u64,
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
pub(super) struct Session {
    operation: tokio::sync::Mutex<()>,
    state: CriticalRwLock<Arc<State>>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            operation: tokio::sync::Mutex::new(()),
            state: CriticalRwLock::new(Arc::new(State::default()), "云内容授权"),
        }
    }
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
    fn state(&self) -> Result<Arc<State>> {
        Ok(self.state.read()?.clone())
    }

    /// 身份、授权或密钥版本发生变化时作废所有已准备的请求，避免重放过期的上传。
    fn replace(&self, old: &Arc<State>, new: State) -> Result<Arc<State>> {
        let mut state = self.state.write()?;
        if !Arc::ptr_eq(&state, old) {
            return Err(required());
        }
        *state = Arc::new(new);
        Ok(state.clone())
    }

    pub(super) fn protected(&self) -> bool {
        // 读取失败时也禁止向普通缓存写入。
        !matches!(self.state().as_deref(), Ok(State::Unknown | State::Plain))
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

    /// 内容操作绑定发起时界面所见的授权，防止旧草稿在保护关闭后被当作普通内容提交。
    pub(crate) async fn require_content_scope(&self, expected: CloudContentScope) -> Result<()> {
        let actual = match self.content_keys().await? {
            Some(keys) => CloudContentScope::Authorized(keys.authorization_id),
            None => CloudContentScope::Plain,
        };
        if actual != expected {
            return Err(required());
        }
        Ok(())
    }

    pub(super) fn checked_keys(&self) -> Result<Option<&Keys>> {
        self.check_account()?;
        let current = self.content_access.e2ee.state().map_err(|_| required())?;
        let state = self.content_state.get().context("尚未检查云服务加密状态")?;
        if matches!(**state, State::Unknown) {
            anyhow::bail!("无法确认云服务加密状态，请稍后重试");
        }
        if !Arc::ptr_eq(state, &current) {
            return Err(required());
        }
        match &**state {
            State::Plain => Ok(None),
            State::Ready(keys) => Ok(Some(keys)),
            _ => Err(required()),
        }
    }

    /// 已解密的结果始终归属发起请求的授权代次。其他请求切回普通模式不能改变其归属。
    pub(super) fn request_protected(&self) -> bool {
        matches!(
            self.content_state.get().map(Arc::as_ref),
            Some(State::Ready(_) | State::Locked)
        ) || self.content_access.protected()
    }

    pub(super) fn lock_content(&self) {
        if let Some(old) = self.content_state.get() {
            let _ = self.content_access.e2ee.replace(old, State::Locked);
        }
    }

    #[cfg(test)]
    pub(super) fn use_plain_fixture(&self) {
        let session = &self.content_access.e2ee;
        let plain = session
            .replace(&session.state().unwrap(), State::Plain)
            .unwrap();
        assert!(self.content_state.set(plain).is_ok());
    }
}
