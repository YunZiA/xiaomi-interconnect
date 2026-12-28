//! 工作台实例持有的账号资料缓存；读取仅访问内存，后台刷新按账号去重。

use crate::host::lock_policy::CacheMutex;
use reqwest::header::USER_AGENT;
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};

type Profile = (String, Option<PathBuf>);
/// 第二项表示资料可展示，但头像等部分内容失败，需在冷却后重试。
type ProfileFetch = (Profile, bool);
const PROFILE_RETRY_DELAY: Duration = Duration::from_secs(30);

fn repair_profile_state(state: &mut ProfileState) {
    // 新代次和空账号一起发布，旧异步请求即使迟到也不能填入刚清空的缓存。
    let generation = state.generation.wrapping_add(1);
    *state = ProfileState { generation, ..Default::default() };
}

pub(super) struct ProfileCache {
    state: CacheMutex<ProfileState, fn(&mut ProfileState)>,
}

impl Default for ProfileCache {
    fn default() -> Self {
        Self {
            state: CacheMutex::with_repair(
                ProfileState::default(),
                "账号资料",
                repair_profile_state as fn(&mut ProfileState),
            ),
        }
    }
}

#[derive(Default)]
struct ProfileState {
    user_id: String,
    generation: u64,
    requested: bool,
    retry_after: Option<Instant>,
    value: Option<Profile>,
}

impl ProfileCache {
    fn state(&self) -> std::sync::MutexGuard<'_, ProfileState> {
        self.state.lock()
    }

    pub(super) fn get(&self, uid: &str) -> Profile {
        let state = self.state();
        if state.user_id == uid {
            if let Some(value) = &state.value { return value.clone(); }
        }
        (uid.to_owned(), None)
    }

    pub(super) fn clear(&self) {
        let mut state = self.state();
        if !state.user_id.is_empty() {
            state.generation = state.generation.wrapping_add(1);
            state.user_id.clear();
            state.requested = false;
            state.retry_after = None;
            state.value = None;
        }
    }

    fn begin_request(&self, uid: &str, now: Instant) -> Option<u64> {
        if uid.is_empty() || uid == "未登录" { return None; }
        let mut state = self.state();
        if state.user_id != uid {
            state.generation = state.generation.wrapping_add(1);
            state.user_id = uid.to_string();
            state.requested = false;
            state.retry_after = None;
            state.value = None;
        }
        if state.requested || state.retry_after.is_some_and(|when| now < when) { return None; }
        state.requested = true;
        state.retry_after = None;
        Some(state.generation)
    }

    pub(super) fn request(
        self: &Arc<Self>, data_dir: PathBuf, uid: String,
        on_complete: impl FnOnce() + Send + 'static,
    ) {
        let Some(generation) = self.begin_request(&uid, Instant::now()) else { return; };
        let cache = Arc::downgrade(self);
        crate::host::async_rt::spawn(async move {
            let result = load_profile(&data_dir, &uid).await;
            if let Some(cache) = cache.upgrade() {
                if cache.complete(&uid, generation, result, Instant::now()) {
                    on_complete();
                }
            }
        });
    }

    fn complete(&self, uid: &str, generation: u64, result: anyhow::Result<ProfileFetch>, now: Instant) -> bool {
        let mut state = self.state();
        if state.generation != generation || state.user_id != uid {
            return false;
        }
        match result {
            Ok((value, retry)) => {
                state.value = Some(value);
                state.requested = !retry;
                state.retry_after = retry.then_some(now + PROFILE_RETRY_DELAY);
            }
            Err(error) => {
                tracing::debug!(%error, "账号资料刷新失败，稍后重试");
                state.requested = false;
                state.retry_after = Some(now + PROFILE_RETRY_DELAY);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn poisoned_profile_drops_account_data_and_rejects_old_completion() {
        let cache = ProfileCache::default();
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut state = cache.state.lock();
            state.user_id = "fixture-account".into();
            state.generation = 5;
            state.value = Some(("旧资料".into(), Some(PathBuf::from("fixture-avatar"))));
            panic!("模拟资料更新中断");
        })).is_err());

        assert_eq!(cache.get("fixture-account"), ("fixture-account".into(), None));
        let generation = {
            let mut state = cache.state();
            state.user_id = "fixture-account".into();
            state.requested = true;
            state.generation
        };
        assert!(!cache.complete("fixture-account", 5, Ok((("过期资料".into(), None), false)), Instant::now()));
        assert_eq!(cache.get("fixture-account"), ("fixture-account".into(), None));
        assert!(cache.complete("fixture-account", generation, Ok((("新资料".into(), None), false)), Instant::now()));
        assert_eq!(cache.get("fixture-account"), ("新资料".into(), None));
        assert!(!cache.state.is_poisoned());
    }

    #[test]
    fn failed_refresh_is_retried_only_after_cooldown() {
        let cache = ProfileCache::default();
        let now = Instant::now();
        let generation = cache.begin_request("fixture-account", now).unwrap();
        assert!(cache.begin_request("fixture-account", now).is_none());
        assert!(cache.complete("fixture-account", generation, Err(anyhow::anyhow!("模拟请求失败")), now));
        assert!(cache.begin_request("fixture-account", now + PROFILE_RETRY_DELAY - Duration::from_secs(1)).is_none());
        let retry_generation = cache.begin_request("fixture-account", now + PROFILE_RETRY_DELAY).unwrap();
        assert!(cache.complete("fixture-account", retry_generation, Ok((("已刷新".into(), None), false)), now + PROFILE_RETRY_DELAY));
        assert_eq!(cache.get("fixture-account"), ("已刷新".into(), None));
        assert!(cache.begin_request("fixture-account", now + PROFILE_RETRY_DELAY * 2).is_none());
    }

    #[test]
    fn cached_profile_completion_notifies_observer_without_network() {
        let root = std::env::temp_dir().join(format!("profile-fixture-{}", uuid::Uuid::new_v4()));
        let cache_dir = root.join("xiaomi");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("profile_fixture-account.json"), r#"{"nickname":"测试昵称"}"#).unwrap();
        let avatar = cache_dir.join("avatar_fixture-account.jpg");
        fs::write(&avatar, b"fixture-avatar").unwrap();
        let cache = Arc::new(ProfileCache::default());
        let (tx, rx) = std::sync::mpsc::channel();
        cache.request(root.clone(), "fixture-account".into(), move || { let _ = tx.send(()); });
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(cache.get("fixture-account"), ("测试昵称".into(), Some(avatar)));
        fs::remove_dir_all(root).unwrap();
    }
}

async fn load_profile(data_dir: &Path, user_id: &str) -> anyhow::Result<ProfileFetch> {
    let cache_dir = data_dir.join("xiaomi");
    let meta_path = cache_dir.join(format!("profile_{user_id}.json"));
    let avatar_path = cache_dir.join(format!("avatar_{user_id}.jpg"));
    let cached = {
        let meta_path = meta_path.clone();
        let avatar_path = avatar_path.clone();
        let user_id = user_id.to_string();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Profile>> {
            fs::create_dir_all(&cache_dir)?;
            if meta_path.is_file() && avatar_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&meta_path) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        let nick = val.get("nickname").and_then(Value::as_str).unwrap_or(&user_id).to_owned();
                        return Ok(Some((nick, Some(avatar_path))));
                    }
                }
            }
            Ok(None)
        }).await??
    };
    if let Some(cached) = cached {
        return Ok((cached, false));
    }
    let client = crate::host::tls::client_builder().timeout(Duration::from_secs(8)).build()?;
    let url = format!("https://api.account.xiaomi.com/pass/usersCard?ids={user_id}");
    let resp = client.get(&url).header(USER_AGENT, crate::services::micloud::passport::PASSPORT_UA).send().await?.error_for_status()?;
    let text = resp.text().await?;
    let trimmed = text.trim().strip_prefix("&&&START&&&").unwrap_or(text.trim());
    let val: Value = serde_json::from_str(trimmed)?;
    let item = val.get("data").and_then(|d| d.get("list")).and_then(Value::as_array)
        .and_then(|arr| arr.first()).cloned()
        .ok_or_else(|| anyhow::anyhow!("账号资料响应缺少用户信息"))?;
    let nickname = item.get("miliaoNick").or_else(|| item.get("aliasNick"))
        .and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(user_id).to_owned();
    let icon_url = item.get("miliaoIcon").and_then(Value::as_str).filter(|s| !s.is_empty());
    let expected_avatar = icon_url.is_some();
    let mut avatar_bytes = None;
    if let Some(icon) = icon_url {
        if let Ok(img_resp) = client.get(icon).send().await {
            if img_resp.status().is_success() {
                if let Ok(bytes) = img_resp.bytes().await {
                    if !bytes.is_empty() {
                        avatar_bytes = Some(bytes);
                    }
                }
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        let saved_avatar = avatar_bytes.and_then(|bytes| {
            crate::host::atomic_file::write(&avatar_path, &bytes).is_ok().then_some(avatar_path)
        });
        if let Ok(bytes) = serde_json::to_vec(&json!({ "nickname": nickname })) {
            let _ = crate::host::atomic_file::write(&meta_path, &bytes);
        }
        let retry = expected_avatar && saved_avatar.is_none();
        Ok(((nickname, saved_avatar), retry))
    }).await?
}
