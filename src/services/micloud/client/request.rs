//! 云服务鉴权请求、错误重试与重定向。

use super::*;

impl MiCloudAccountClient {
    pub(super) fn build_http_client(timeout_secs: u64) -> anyhow::Result<reqwest::Client> {
        crate::tls::client_builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("构建小米云 HTTP 客户端失败")
    }

    /// 发送 `sid=micloud` AES-CBC 加密签名请求，自动处理：
    /// - 401 Token 过期重刷
    /// - HTTP / JSON `308` 跨数据中心重定向 (`redirectUrl` / `redirectHost`)
    /// - `code == 80005` (`E2EE_STATE_MISMATCH`) 自动翻转 `X-E2EE-STATUS` 重试
    pub async fn micloud_request(
        &self,
        method: &str,
        default_host: &str,
        path_or_url: &str,
        params: &BTreeMap<String, String>,
    ) -> anyhow::Result<Value> {
        // 跨机房重定向需由本客户端重新签名，不能由 HTTP 客户端自动跟随。
        let client = crate::tls::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?;
        let mut current_url =
            if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
                path_or_url.to_string()
            } else {
                format!("{default_host}{path_or_url}")
            };

        let mut force_refresh = false;
        for _attempt in 0..4 {
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.data_dir,
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_MICLOUD,
                force_refresh,
                self.cache_gate.as_ref(),
            )
            .await?;
            force_refresh = false;

            let parsed_url =
                reqwest::Url::parse(&current_url).context("解析小米云请求 URL 失败")?;
            let pathname = parsed_url.path().to_string();
            let signed_params =
                micloud_prepare_params(method, &pathname, params, &sid_tok.ssecurity)?;

            let cookie = format!(
                "userId={}; cUserId={}; serviceToken={}",
                sid_tok.user_id, sid_tok.c_user_id, sid_tok.service_token
            );
            let sent_e2ee = self.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire);
            let e2ee_hdr = if sent_e2ee { "true" } else { "false" };

            let req_builder = if method.eq_ignore_ascii_case("GET") {
                client.get(signed_get_url(parsed_url.clone(), &signed_params))
            } else {
                client
                    .post(parsed_url.clone())
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&signed_params)
            };

            let resp = req_builder
                .header(USER_AGENT, PASSPORT_UA)
                .header(COOKIE, cookie)
                .header("X-XIAOMI-SUPPORT-REDIRECT", "true")
                .header("X-E2EE", "1.0.0.0")
                .header("X-E2EE-STATUS", e2ee_hdr)
                .send()
                .await
                .with_context(|| format!("小米云请求失败: {method} {pathname}"))?;

            let status = resp.status();
            if status.as_u16() == 308 {
                if let Some(location) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    current_url = checked_cloud_redirect(&parsed_url, location)?.to_string();
                    continue;
                }
            }
            let raw_text = resp.text().await.unwrap_or_default();

            if status.as_u16() == 401 {
                invalidate_cached_cloud_sid(&self.data_dir, &self.user_id, SID_MICLOUD);
                force_refresh = true;
                continue;
            }

            let decrypted = match micloud_decrypt_response(&raw_text, &sid_tok.ssecurity) {
                Ok(plain) => plain,
                Err(_) => raw_text.clone(),
            };
            let cleaned = decrypted
                .trim()
                .strip_prefix("@json:")
                .unwrap_or(decrypted.trim());

            let json_val: Value = serde_json::from_str(cleaned).with_context(|| {
                format!(
                    "解析小米云响应 JSON 失败 (HTTP {}): {}",
                    status.as_u16(),
                    cleaned.chars().take(160).collect::<String>()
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
                    current_url = checked_cloud_redirect(&parsed_url, redirect_url)?.to_string();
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
                    let mut redirected = checked_cloud_redirect(&parsed_url, &host_prefix)?;
                    redirected.set_path(&pathname);
                    redirected.set_query(parsed_url.query());
                    current_url = redirected.to_string();
                    continue;
                }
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
                continue;
            }

            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知云端错误");
                bail!("小米云接口返回错误 ({desc}, code={code})");
            }

            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        bail!("小米云请求超过最大重试次数: {method} {path_or_url}")
    }

    /// 发送 `sid=i.mi.com` 请求（用于查找设备与 E2EE 密钥服务）
    pub async fn imicom_request(
        &self,
        method: &str,
        path_or_url: &str,
        query: &BTreeMap<String, String>,
        post_form: Option<&BTreeMap<String, String>>,
    ) -> anyhow::Result<Value> {
        let client = Self::build_http_client(20)?;
        let mut current_url =
            if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
                path_or_url.to_string()
            } else {
                format!("{HOST_IMICOM}{path_or_url}")
            };

        let mut force_refresh = false;
        for _attempt in 0..4 {
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.data_dir,
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_IMICOM,
                force_refresh,
                self.cache_gate.as_ref(),
            )
            .await?;
            force_refresh = false;

            let mut parsed_url =
                reqwest::Url::parse(&current_url).context("解析 i.mi.com URL 失败")?;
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
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let json_val: Value = serde_json::from_str(text.trim()).with_context(|| {
                format!(
                    "解析 i.mi.com JSON 失败 (HTTP {}): {}",
                    status.as_u16(),
                    text.chars().take(160).collect::<String>()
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
                            current_url = format!("https://{host}{pathname}");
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
                    current_url = format!("https://{redirect_host}{pathname}");
                    continue;
                }
            }

            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                bail!("i.mi.com 接口错误 ({desc}, code={code})");
            }

            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        bail!("i.mi.com 请求超过最大重试次数: {method} {path_or_url}")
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
