//! 可信设备验证码只用于首个业务。其余业务和历史版本用同次验证签发的短期令牌获取。

use super::{
    number,
    ticket::{Exchange, Proof},
    Business, Keys, MiCloudAccountClient, State, Versions,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use zeroize::Zeroizing;

/// 每个业务单独计数。游标为已收到的最小版本，首次令牌请求用 0 表示从最新版本开始。
#[derive(Default)]
struct KeyHistory {
    keys: Versions,
    total: Option<u64>,
}

impl KeyHistory {
    fn cursor(&self) -> u64 {
        self.keys.keys().next().copied().unwrap_or(0)
    }

    fn append(&mut self, response: &Value, page: Versions) -> Result<()> {
        if let Some(count) = response.get("totalAppKeyCnt") {
            let count = number(count)?;
            ensure!(self.total.is_none_or(|n| n == count), "业务密钥总数已变化");
            self.total = Some(count);
        }
        let total = self.total.context("授权响应缺少业务密钥总数")?;
        let cursor = self.cursor();
        let newest = page.keys().next_back().context("历史密钥分页为空")?;
        ensure!(cursor == 0 || *newest < cursor, "历史密钥游标未前进");
        ensure!(
            (self.keys.len() + page.len()) as u64 <= total,
            "业务密钥超出总数"
        );
        self.keys.extend(page);
        ensure!(self.cursor() > 1 || self.complete(), "历史密钥不完整");
        Ok(())
    }

    fn complete(&self) -> bool {
        self.total == Some(self.keys.len() as u64)
    }
}

#[test]
fn rejects_missing_inconsistent_or_unreachable_counts_and_stalled_pages() {
    let page = |v| Versions::from([(v, super::Secret::new(vec![0; 32]))]);
    let mut history = KeyHistory::default();
    assert!(history.append(&json!({}), page(3)).is_err());
    history
        .append(&json!({"totalAppKeyCnt":"2"}), page(3))
        .unwrap();
    assert!(!history.complete());
    assert!(history
        .append(&json!({"totalAppKeyCnt":1}), page(2))
        .is_err());
    assert!(history.append(&json!({}), Versions::new()).is_err());
    assert!(history.append(&json!({}), page(3)).is_err());
    history.append(&json!({}), page(2)).unwrap();
    assert!(history.complete());
    assert!(history.append(&json!({}), page(1)).is_err());
    assert!(KeyHistory::default()
        .append(&json!({"totalAppKeyCnt":2}), page(1))
        .is_err());
}

fn enabled_version(info: &Value) -> Result<Option<u64>> {
    match info["e2eeStatus"].as_str() {
        Some("open") => {
            let version = number(&info["maxAppkey"]["appKeyVersion"])?;
            ensure!(version > 0, "缺少云密钥版本");
            Ok(Some(version))
        }
        Some("close" | "closed" | "off") => Ok(None),
        _ => anyhow::bail!("未知的高级数据保护状态"),
    }
}

#[test]
fn only_explicit_status_can_enable_writes() {
    assert_eq!(
        enabled_version(&json!({"e2eeStatus":"close"})).unwrap(),
        None
    );
    assert_eq!(
        enabled_version(&json!({"e2eeStatus":"open","maxAppkey":{"appKeyVersion":"7"}})).unwrap(),
        Some(7)
    );
    for status in [
        json!({}),
        json!({"e2eeStatus":"unknown"}),
        json!({"e2eeStatus":"open"}),
    ] {
        assert!(enabled_version(&status).is_err());
    }
}

impl MiCloudAccountClient {
    async fn enc_info(&self) -> Result<Value> {
        self.check_account()?;
        self.imicom_request(
            "GET",
            "/mic/keybag/v1/getEncInfo",
            &BTreeMap::from([
                ("hsid".into(), "2".into()),
                ("appId".into(), "micloud".into()),
            ]),
            None,
        )
        .await
    }

    async fn keybag_post(&self, action: &str, body: Value) -> Result<Value> {
        self.check_account()?;
        self.imicom_request(
            "POST",
            &format!("/mic/keybag/v1/{action}"),
            &BTreeMap::new(),
            Some(&BTreeMap::from([("data".into(), body.to_string())])),
        )
        .await
    }

    pub(super) async fn refresh_protection(&self) -> Result<Arc<State>> {
        let session = &self.content_access.e2ee;
        let _guard = session.operation.lock().await;
        let old = session.state()?;
        let version = enabled_version(&self.enc_info().await?)?;
        self.check_account()?;
        match (&*old, version) {
            (State::Plain, None) | (State::Locked, Some(_)) => Ok(old),
            (State::Ready(keys), Some(v)) if keys.current(v) => Ok(old),
            (_, Some(_)) => session.replace(&old, State::Locked),
            (_, None) => session.replace(&old, State::Plain),
        }
    }

    /// 仅取可显示的机型名称，不向界面传递设备标识。列表查询失败不影响已发出的验证码。
    async fn trust_models(&self) -> Result<Vec<String>> {
        let params = BTreeMap::from([
            ("local".into(), "zh_CN".into()),
            ("hsid".into(), "2".into()),
        ]);
        let data = self
            .imicom_request("GET", "/mic/keybag/v1/getUserTrustDevices", &params, None)
            .await?;
        Ok(data["deviceInfoList"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|device| device["modelInfo"]["modelName"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .take(3)
            .map(|s| s.chars().take(40).collect())
            .collect())
    }

    /// 只在用户主动点击时推送，刷新快照和自动重试均不得触发验证码。
    pub(crate) async fn send_cloud_code(&self) -> Result<Vec<String>> {
        let session = &self.content_access.e2ee;
        let _guard = session.operation.lock().await;
        session.state()?;
        ensure!(
            enabled_version(&self.enc_info().await?)?.is_some(),
            "请重新同步云服务状态"
        );
        let push = self.keybag_post(
            "keybagCaptchaPush",
            json!({
                "hsid": 2, "from": "pc", "requestDeviceType": "pc", "deviceName": "i.mi.com",
                "devId": "", "udevId": "", "captchaActionType": "micloud"
            }),
        );
        let (sent, models) = tokio::join!(
            push,
            tokio::time::timeout(std::time::Duration::from_secs(4), self.trust_models())
        );
        sent?;
        Ok(models.ok().and_then(Result::ok).unwrap_or_default())
    }

    async fn by_token(
        &self,
        exchange: &Exchange,
        business: Business,
        token: &str,
        mut history: KeyHistory,
    ) -> Result<Versions> {
        if history.complete() {
            return Ok(history.keys);
        }
        for _ in 0..20 {
            let info = self.enc_info().await?;
            ensure!(enabled_version(&info)?.is_some(), "加密状态已变化");
            let body = exchange.request(
                &info,
                business.namespace(),
                Proof::Token(token, history.cursor()),
            )?;
            let response = self.keybag_post("getAppkeyByToken", body).await?;
            let page = exchange.open(&response, "appkeyTicket")?;
            history.append(&response, page.keys)?;
            if history.complete() {
                return Ok(history.keys);
            }
        }
        anyhow::bail!("历史密钥分页过多")
    }

    /// 两个业务全部成功且账号、密钥版本都未变化时才发布。验证码、临时私钥和令牌不落盘。
    pub(crate) async fn verify_cloud_code(&self, code: Zeroizing<String>) -> Result<()> {
        ensure!(
            code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()),
            "请输入六位数字验证码"
        );
        let session = &self.content_access.e2ee;
        let _guard = session.operation.lock().await;
        let before = session.state()?;
        let uid = self.user_id.parse::<u64>()?;
        self.check_account()?;
        let exchange = tokio::task::spawn_blocking(move || Exchange::new(uid)).await??;
        let info = self.enc_info().await?;
        let version = enabled_version(&info)?.context("未开启高级数据保护")?;
        let body = exchange.request(&info, Business::Gallery.namespace(), Proof::Captcha(&code))?;
        drop(code);
        let response = self.keybag_post("getAppkeyTokenByCaptcha", body).await?;
        let first = exchange.open(&response, "tokenAppkeyTicket")?;
        let token = first.token;
        ensure!(!token.is_empty(), "授权响应缺少令牌");
        let mut history = KeyHistory::default();
        history.append(&response, first.keys)?;
        let gallery = self
            .by_token(&exchange, Business::Gallery, &token, history)
            .await?;
        let micloud = self
            .by_token(&exchange, Business::Micloud, &token, KeyHistory::default())
            .await?;
        let keys = Keys {
            authorization_id: rand::random(),
            gallery,
            micloud,
        };
        ensure!(
            keys.current(version) && enabled_version(&self.enc_info().await?)? == Some(version),
            "密钥版本已变化"
        );
        self.check_account()?;
        session.replace(&before, State::Ready(keys))?;
        Ok(())
    }
}
