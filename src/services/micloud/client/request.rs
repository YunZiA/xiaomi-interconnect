//! 云服务鉴权请求、错误重试与重定向。

use super::*;
use std::fmt;

/// 映射到脱敏日志 `Reason::from_code` 的云同步错误类别，不携带任何敏感原文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloudSyncReason {
    Authentication,
    Timeout,
    Transport,
    Unavailable,
    /// 云端明确拒绝访问端到端加密的内容（11008），与可重试的状态不匹配（80005）分开处理。
    E2eeRequired,
    /// 当前记录无法无损改写，保留授权并向用户说明具体限制。
    EditUnsupported,
    Unsupported,
    InvalidState,
    Internal,
}

impl CloudSyncReason {
    pub(super) fn as_log_code(self) -> &'static str {
        match self {
            Self::Authentication => "authentication_failed",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Unavailable => "service_unavailable",
            Self::E2eeRequired | Self::EditUnsupported | Self::Unsupported => "not_supported",
            Self::InvalidState => "invalid_state",
            Self::Internal => "internal",
        }
    }
}

#[derive(Debug)]
struct CloudTaggedError {
    reason: CloudSyncReason,
    message: String,
    source: Option<anyhow::Error>,
}

impl fmt::Display for CloudTaggedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            if let Some(source) = &self.source {
                return fmt::Display::fmt(source, f);
            }
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for CloudTaggedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|e| e.as_ref() as &(dyn std::error::Error + 'static))
    }
}

/// 只向应用层提供本地生成的端到端加密提示，丢弃请求上下文和其他接口的原始错误。
pub(crate) fn cloud_e2ee_notice(error: &anyhow::Error) -> Option<&str> {
    let tagged = error.downcast_ref::<CloudTaggedError>()?;
    (tagged.reason == CloudSyncReason::E2eeRequired).then_some(&tagged.message)
}

/// 只透传客户端为复合记录生成的编辑提示，其他错误继续由应用层脱敏。
pub(crate) fn cloud_edit_notice(error: &anyhow::Error) -> Option<&str> {
    let tagged = error.downcast_ref::<CloudTaggedError>()?;
    (tagged.reason == CloudSyncReason::EditUnsupported).then_some(&tagged.message)
}

fn e2ee_rejection(content: Option<&content_access::ContentWrites>) -> anyhow::Error {
    if let Some(access) = content {
        access.deny();
    }
    tagged_cloud_error(
        CloudSyncReason::E2eeRequired,
        "小米云已开启端到端加密，请通过可信设备验证（11008）",
    )
}

pub(super) fn tagged_cloud_error(
    reason: CloudSyncReason,
    message: impl Into<String>,
) -> anyhow::Error {
    anyhow::Error::new(CloudTaggedError {
        reason,
        message: message.into(),
        source: None,
    })
}

pub(super) fn tag_cloud_error(reason: CloudSyncReason, err: anyhow::Error) -> anyhow::Error {
    if err.chain().any(|cause| cause.is::<CloudTaggedError>()) {
        return err;
    }
    let classified = classify_cloud_error(&err);
    let final_reason = if classified == CloudSyncReason::Internal {
        reason
    } else {
        classified
    };
    anyhow::Error::new(CloudTaggedError {
        reason: final_reason,
        message: String::new(),
        source: Some(err),
    })
}

pub(super) fn classify_cloud_error(err: &anyhow::Error) -> CloudSyncReason {
    for cause in err.chain() {
        if let Some(tagged) = cause.downcast_ref::<CloudTaggedError>() {
            return tagged.reason;
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_timeout() {
                return CloudSyncReason::Timeout;
            }
            if let Some(status) = req_err.status() {
                if matches!(status.as_u16(), 401 | 403) {
                    return CloudSyncReason::Authentication;
                }
                if status.is_server_error() {
                    return CloudSyncReason::Unavailable;
                }
            }
            if req_err.is_connect() || req_err.is_request() || req_err.is_body() {
                return CloudSyncReason::Transport;
            }
        }
    }
    CloudSyncReason::Internal
}

fn extract_extra_query(
    url: &reqwest::Url,
    params: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut extra = BTreeMap::new();
    for (k, v) in url.query_pairs() {
        if k != "signature" && !params.contains_key(k.as_ref()) {
            extra.insert(k.into_owned(), v.into_owned());
        }
    }
    extra
}

fn strip_signed_query_for_post(
    mut url: reqwest::Url,
    params: &BTreeMap<String, String>,
) -> reqwest::Url {
    if url.query().is_none() {
        return url;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .into_owned()
        .filter(|(k, _)| k != "signature" && !params.contains_key(k))
        .collect();
    url.set_query(None);
    if !kept.is_empty() {
        url.query_pairs_mut().extend_pairs(kept);
    }
    url
}

impl MiCloudAccountClient {
    pub(super) fn build_http_client(timeout_secs: u64) -> anyhow::Result<reqwest::Client> {
        crate::host::tls::client_builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("构建小米云 HTTP 客户端失败")
    }

    /// 发送 `sid=micloud` AES-CBC 加密签名请求，自动处理：
    /// - 401 Token 过期重刷
    /// - HTTP (`301/302/307/308`) 与 JSON `308` 跨数据中心重定向 (`redirectUrl` / `redirectHost`)
    /// - `code == 80005` 仅普通读取按需切换 `X-E2EE-STATUS`，内容写入不得切换后重放
    /// - `code == 11008` 表示端到端加密限制，直接返回错误，不切换请求头（见仓库问题 #11）
    ///
    /// 普通账号沿用 PC 2.0.2.524 的兼容行为，授权后才按 4.0.5 携带两个加密头。
    pub async fn micloud_request(
        &self,
        method: &str,
        default_host: &str,
        path_or_url: &str,
        params: &BTreeMap<String, String>,
    ) -> anyhow::Result<Value> {
        // 跨机房重定向需由本客户端重新签名，不能由 HTTP 客户端自动跟随。
        let client = crate::host::tls::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?;
        let mut current_url =
            if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
                path_or_url.to_string()
            } else {
                format!("{default_host}{path_or_url}")
            };

        let content = self.content_access.for_request(path_or_url);
        let write = content.filter(|_| !method.eq_ignore_ascii_case("GET"));
        let protected = content.is_some() && self.content_keys().await?.is_some();
        if protected && write.is_some() {
            self.validate_content_write(path_or_url, params)?;
        }
        let mut force_refresh = false;
        let mut last_retry_reason = CloudSyncReason::Unavailable;
        for _attempt in 0..4 {
            if let Some(access) = write.filter(|_| !protected) {
                access.check()?;
            }
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.data_dir,
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_MICLOUD,
                force_refresh,
                self.cache_gate.as_ref(),
            )
            .await
            .map_err(|err| tag_cloud_error(CloudSyncReason::Authentication, err))?;
            force_refresh = false;

            let parsed_url = reqwest::Url::parse(&current_url)
                .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err.into()))
                .context("解析小米云请求 URL 失败")?;
            let pathname = parsed_url.path().to_string();
            let extra_query = extract_extra_query(&parsed_url, params);
            let signed_params = micloud_prepare_params_with_extra_query(
                method,
                &pathname,
                params,
                &extra_query,
                &sid_tok.ssecurity,
            )
            .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err))?;

            let cookie = format!(
                "userId={}; cUserId={}; serviceToken={}",
                sid_tok.user_id, sid_tok.c_user_id, sid_tok.service_token
            );
            let sent_e2ee = self.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire);

            let mut req_builder = if method.eq_ignore_ascii_case("GET") {
                client.get(signed_get_url(parsed_url.clone(), &signed_params))
            } else {
                client
                    .post(strip_signed_query_for_post(parsed_url.clone(), params))
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&signed_params)
            }
            .header(USER_AGENT, PASSPORT_UA)
            .header(COOKIE, cookie)
            .header("X-XIAOMI-SUPPORT-REDIRECT", "true");

            if protected {
                req_builder = req_builder
                    .header("X-E2EE", "1.0.0.0")
                    .header("X-E2EE-STATUS", "true");
            } else if sent_e2ee {
                req_builder = req_builder.header("X-E2EE-STATUS", "true");
            }

            // 获取凭据期间，另一个同步请求可能刚刚收到 11008。
            if content.is_some() {
                self.checked_keys()?;
            }
            if let Some(access) = write.filter(|_| !protected) {
                access.check()?;
            }
            let resp = req_builder
                .send()
                .await
                .with_context(|| format!("小米云请求失败: {method} {pathname}"))?;

            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 307 | 308) {
                if let Some(location) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    current_url = checked_cloud_redirect(&parsed_url, location)
                        .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err))?
                        .to_string();
                    last_retry_reason = CloudSyncReason::Unavailable;
                    continue;
                }
            }
            let raw_text = resp.text().await.unwrap_or_default();

            if status.as_u16() == 401 {
                invalidate_cached_cloud_sid(&self.data_dir, &self.user_id, SID_MICLOUD);
                force_refresh = true;
                last_retry_reason = CloudSyncReason::Authentication;
                continue;
            }

            let json_val =
                decode_micloud_response_json(status.as_u16(), &raw_text, &sid_tok.ssecurity)
                    .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err))?;

            let code = json_val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code == 308 {
                if let Some(redirect_url) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    current_url = checked_cloud_redirect(&parsed_url, redirect_url)
                        .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err))?
                        .to_string();
                    last_retry_reason = CloudSyncReason::Unavailable;
                    continue;
                }
                if let Some(redirect_host) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectHost"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let host_prefix = if redirect_host.starts_with("http://")
                        || redirect_host.starts_with("https://")
                    {
                        redirect_host.to_string()
                    } else {
                        format!("https://{redirect_host}")
                    };
                    let mut redirected = checked_cloud_redirect(&parsed_url, &host_prefix)
                        .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err))?;
                    redirected.set_path(&pathname);
                    redirected.set_query(parsed_url.query());
                    current_url = redirected.to_string();
                    last_retry_reason = CloudSyncReason::Unavailable;
                    continue;
                }
            }

            if content.is_some()
                && (code == 11009
                    || (code == 80005 && (protected || write.is_some()))
                    || (protected && code == 11008))
            {
                self.lock_content();
                return Err(tagged_cloud_error(
                    CloudSyncReason::E2eeRequired,
                    "云服务加密状态已变化，请重新同步并验证可信设备",
                ));
            }
            if code == 11008 {
                return Err(e2ee_rejection(content));
            }

            // 云端 E2EE 状态不匹配（80005）。
            if code == 80005 {
                // 多个并发请求可能同时收到同一状态的拒绝，只允许第一个纠正该状态。
                let _ = self.e2ee_enabled.compare_exchange(
                    sent_e2ee,
                    !sent_e2ee,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                );
                last_retry_reason = CloudSyncReason::Unsupported;
                continue;
            }

            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知云端错误");
                let reason = if matches!(status.as_u16(), 401 | 403) {
                    CloudSyncReason::Authentication
                } else {
                    CloudSyncReason::Unavailable
                };
                return Err(tagged_cloud_error(
                    reason,
                    format!("小米云接口返回错误 ({desc}, code={code})"),
                ));
            }

            if content.is_some() {
                self.checked_keys()?;
            }
            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        Err(tagged_cloud_error(
            last_retry_reason,
            format!("小米云请求超过最大重试次数: {method} {path_or_url}"),
        ))
    }

    /// 发送 `sid=i.mi.com` 请求，用于查找设备和笔记附件。附件上传与笔记正文共用写入限制。
    pub async fn imicom_request(
        &self,
        method: &str,
        path_or_url: &str,
        query: &BTreeMap<String, String>,
        post_form: Option<&BTreeMap<String, String>>,
    ) -> anyhow::Result<Value> {
        let client = crate::host::tls::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?;
        let mut current_url =
            if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
                path_or_url.to_string()
            } else {
                format!("{HOST_IMICOM}{path_or_url}")
            };
        #[cfg(test)]
        if let Some(addr) = self
            .keybag_loopback
            .filter(|_| path_or_url.starts_with("/mic/keybag/"))
        {
            assert!(addr.ip().is_loopback());
            current_url = format!("http://{addr}{path_or_url}");
        }

        let write = self
            .content_access
            .for_request(path_or_url)
            .filter(|_| method.eq_ignore_ascii_case("POST"));
        let mut force_refresh = false;
        let mut last_retry_reason = CloudSyncReason::Unavailable;
        for _attempt in 0..4 {
            if let Some(access) = write {
                access.check()?;
            }
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.data_dir,
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_IMICOM,
                force_refresh,
                self.cache_gate.as_ref(),
            )
            .await
            .map_err(|err| tag_cloud_error(CloudSyncReason::Authentication, err))?;
            force_refresh = false;

            let mut parsed_url = reqwest::Url::parse(&current_url)
                .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err.into()))
                .context("解析 i.mi.com URL 失败")?;
            let pathname = parsed_url.path().to_string();
            if !query.is_empty() {
                let mut qp = parsed_url.query_pairs_mut();
                for (k, v) in query {
                    qp.append_pair(k, v);
                }
            }

            let cookie = format!(
                "userId={}; serviceToken={}",
                sid_tok.user_id, sid_tok.service_token
            );

            let base = parsed_url.clone();
            let req_builder = if method.eq_ignore_ascii_case("POST") {
                let mut form_map = post_form.cloned().unwrap_or_default();
                form_map.insert("serviceToken".to_string(), sid_tok.service_token.clone());
                client
                    .post(parsed_url)
                    .header(
                        CONTENT_TYPE,
                        "application/x-www-form-urlencoded; charset=UTF-8",
                    )
                    .form(&form_map)
            } else {
                client.get(parsed_url)
            };

            if let Some(access) = write {
                anyhow::ensure!(self.checked_keys()?.is_none(), "加密附件不能走普通上传接口");
                access.check()?;
            }
            self.check_account()?;
            let resp = req_builder
                .header(USER_AGENT, PASSPORT_UA)
                .header(COOKIE, cookie)
                .send()
                .await
                .with_context(|| format!("请求 i.mi.com 失败: {method} {pathname}"))?;

            let status = resp.status();
            if status.as_u16() == 401 {
                invalidate_cached_cloud_sid(&self.data_dir, &self.user_id, SID_IMICOM);
                force_refresh = true;
                last_retry_reason = CloudSyncReason::Authentication;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let json_val: Value = serde_json::from_str(text.trim())
                .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err.into()))
                .with_context(|| {
                    format!(
                        "解析 i.mi.com JSON 失败 (HTTP {}, len={})",
                        status.as_u16(),
                        text.len()
                    )
                })?;

            let code = json_val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code == 308 {
                if let Some(redirect_url) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Ok(target) = reqwest::Url::parse(redirect_url) {
                        if let Some(host) = target.host_str() {
                            current_url = checked_cloud_redirect(
                                &base,
                                &format!("https://{host}{pathname}"),
                            )?
                            .to_string();
                            last_retry_reason = CloudSyncReason::Unavailable;
                            continue;
                        }
                    }
                }
                if let Some(redirect_host) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectHost"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    current_url = checked_cloud_redirect(
                        &base,
                        &format!("https://{redirect_host}{pathname}"),
                    )?
                    .to_string();
                    last_retry_reason = CloudSyncReason::Unavailable;
                    continue;
                }
            }

            if matches!(code, 11009 | 80005) && write.is_some() {
                self.lock_content();
                return Err(tagged_cloud_error(
                    CloudSyncReason::E2eeRequired,
                    "附件加密状态已变化，请重新同步",
                ));
            }
            if code == 11008 && write.is_some() {
                return Err(e2ee_rejection(write));
            }
            if pathname.starts_with("/mic/keybag/") && (!status.is_success() || code != 0) {
                bail!("可信设备授权请求失败（{code}）");
            }
            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                let reason = if matches!(status.as_u16(), 401 | 403) {
                    CloudSyncReason::Authentication
                } else {
                    CloudSyncReason::Unavailable
                };
                return Err(tagged_cloud_error(
                    reason,
                    format!("i.mi.com 接口错误 ({desc}, code={code})"),
                ));
            }

            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        Err(tagged_cloud_error(
            last_retry_reason,
            format!("i.mi.com 请求超过最大重试次数: {method} {path_or_url}"),
        ))
    }
}

/// 308 返回的 URL 可能携带上一轮已签名参数，必须先替换而非追加。
pub(super) fn signed_get_url(
    mut url: reqwest::Url,
    signed: &BTreeMap<String, String>,
) -> reqwest::Url {
    let remaining: Vec<_> = url
        .query_pairs()
        .into_owned()
        .filter(|(key, _)| !signed.contains_key(key))
        .collect();
    url.set_query(None);
    url.query_pairs_mut()
        .extend_pairs(remaining)
        .extend_pairs(signed);
    url
}

pub(super) fn checked_cloud_redirect(
    base: &reqwest::Url,
    location: &str,
) -> anyhow::Result<reqwest::Url> {
    let mut url = base.join(location)?;
    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|_| anyhow::anyhow!("无效的小米云重定向协议"))?;
    }
    let trusted = url.host_str().is_some_and(|host| {
        ["xiaomi.com", "xiaomi.net", "mi.com", "miui.com"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    });
    anyhow::ensure!(
        url.scheme() == "https" && trusted,
        "拒绝非小米云 HTTPS 重定向"
    );
    Ok(url)
}
