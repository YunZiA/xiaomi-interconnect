//! 账号隔离的 WLAN 端点与设备元数据缓存；缓存不证明当前会话在线。

use anyhow::Context;
use serde_json::{Map, Value};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
/// 兼顾独立 helper 进程；锁文件不可随账号缓存删除。
fn lock_cache(data_dir: &Path) -> std::io::Result<std::fs::File> {
    let path = data_dir.join("xiaomi");
    std::fs::create_dir_all(&path)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("endpoint-cache.lock"))?;
    file.lock()?;
    Ok(file)
}

fn endpoints_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("ble-wlan-endpoints.json")
}

fn owner_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("account-cache-owner")
}

fn read_owner(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(owner_file_path(data_dir))
        .ok()
        .map(|uid| uid.trim().to_string())
        .filter(|uid| {
            !uid.is_empty()
                && uid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

pub fn account_cache_owner(data_dir: &Path) -> Option<String> {
    let _guard = lock_cache(data_dir).ok()?;
    read_owner(data_dir)
}

fn remove_if_exists(path: PathBuf) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// 更换所有者前先删除旧端点；失败时不发布新的所有者标记。
pub fn set_account_cache_owner(data_dir: &Path, user_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !user_id.is_empty()
            && user_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "非法账号缓存所有者"
    );
    let _guard = lock_cache(data_dir)?;
    if read_owner(data_dir).as_deref() != Some(user_id) {
        remove_if_exists(endpoints_file_path(data_dir))?;
    }
    crate::util::atomic_file::write(&owner_file_path(data_dir), user_id.as_bytes())?;
    Ok(())
}

pub use crate::netbus::peer::{
    discovery_key as device_id_key, same_discovery_id as same_device_id,
};

/// 判断对端 IPv4 与本机是否处于同一 `/24` 网段；`peer_ip` 非法时恒返回 `false`。
pub fn is_same_ipv4_subnet(
    local_ip: Option<Ipv4Addr>,
    peer_ip: &str,
    fallback_when_local_unknown: bool,
) -> bool {
    let Ok(peer) = peer_ip.trim().parse::<Ipv4Addr>() else {
        return false;
    };
    match local_ip {
        Some(local) => local.octets()[..3] == peer.octets()[..3],
        None => fallback_when_local_unknown,
    }
}

/// 删除当前数据目录下的端点缓存文件（账号退登或切换时由账号模块调用）。
pub fn clear_account_endpoints(data_dir: &Path) {
    let _guard = match lock_cache(data_dir) {
        Ok(guard) => guard,
        Err(err) => {
            tracing::warn!(%err, "锁定账号缓存失败");
            return;
        }
    };
    for path in [owner_file_path(data_dir), endpoints_file_path(data_dir)] {
        if let Err(err) = remove_if_exists(path) {
            tracing::warn!(%err, "清理账号设备缓存失败");
        }
    }
}

pub fn load_account_endpoints(
    data_dir: &Path,
    account_uid: Option<&str>,
) -> Option<Map<String, Value>> {
    let uid = account_uid.filter(|uid| !uid.is_empty())?;
    let _guard = lock_cache(data_dir).ok()?;
    if read_owner(data_dir).as_deref() != Some(uid) {
        return None;
    }
    let bytes = std::fs::read(endpoints_file_path(data_dir)).ok()?;
    let source: Map<String, Value> = serde_json::from_slice(&bytes).ok()?;
    let mut result = Map::new();
    let mut ambiguous = std::collections::HashSet::new();
    for (id, value) in source {
        let Some(key) = device_id_key(&id) else {
            continue;
        };
        if value
            .get("device_id")
            .and_then(Value::as_str)
            .is_some_and(|reported| !same_device_id(reported, &key))
        {
            continue;
        }
        if ambiguous.contains(&key) {
            continue;
        }
        if result.contains_key(&key) {
            result.remove(&key);
            ambiguous.insert(key);
        } else {
            result.insert(key, value);
        }
    }
    Some(result)
}

/// 带锁原子更新单台设备的端点/元数据缓存；若指定了 `account_uid` 则先核对账号归属，不匹配时拒绝写入并返回 `Ok(false)`。
pub fn upsert_endpoint_entry(
    data_dir: &Path,
    account_uid: Option<&str>,
    device_id: &str,
    update: impl FnOnce(&mut Map<String, Value>),
) -> anyhow::Result<bool> {
    let Some(key) = device_id_key(device_id) else {
        return Ok(false);
    };
    let _guard = lock_cache(data_dir)?;
    let Some(uid) = account_uid.filter(|uid| !uid.is_empty()) else {
        return Ok(false);
    };
    if read_owner(data_dir).as_deref() != Some(uid) {
        return Ok(false);
    }
    let path = endpoints_file_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("create xiaomi endpoint cache dir")?;
    }
    let mut map = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok())
        .unwrap_or_default();
    let entry = map
        .entry(key.clone())
        .or_insert_with(|| serde_json::json!({ "device_id": key }));
    if !entry.is_object() {
        *entry = serde_json::json!({ "device_id": key });
    }
    if let Some(obj) = entry.as_object_mut() {
        obj.insert("device_id".to_owned(), Value::String(key));
        update(obj);
    }
    let bytes = serde_json::to_vec(&map).context("serialize endpoint cache")?;
    crate::util::atomic_file::write(&path, &bytes).context("commit endpoint cache")?;
    Ok(true)
}

/// 列出当前账号端点缓存中所有合法 8 位十六进制短设备 ID（排除本机 `exclude_short_id`）。
pub fn list_account_short_ids(
    data_dir: &Path,
    account_uid: Option<&str>,
    exclude_short_id: &str,
) -> Vec<String> {
    let Some(map) = load_account_endpoints(data_dir, account_uid) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in map.keys() {
        let clean = key
            .trim()
            .chars()
            .take(8)
            .collect::<String>()
            .to_ascii_uppercase();
        if clean.len() == 8
            && clean != exclude_short_id
            && clean.chars().all(|c| c.is_ascii_hexdigit())
        {
            out.push(clean);
        }
    }
    out
}

/// 从当前账号的缓存端点中按 IP 匹配（或取最新记录）查询设备名称，供独立投屏窗标题兜底使用。
pub fn resolve_cached_device_name_by_ip(
    data_dir: &Path,
    account_uid: Option<&str>,
    source_ip: &str,
) -> Option<String> {
    let map = load_account_endpoints(data_dir, account_uid)?;
    let mut matched_name: Option<(u64, String)> = None;
    let mut fallback_name: Option<(u64, String)> = None;
    for val in map.values() {
        let name = val
            .get("device_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                val.get("market_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let Some(name) = name else {
            continue;
        };
        let ts = val
            .get("updated_at_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ip = val.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        if ip == source_ip
            && matched_name
                .as_ref()
                .is_none_or(|(prev_ts, _)| ts >= *prev_ts)
        {
            matched_name = Some((ts, name.to_string()));
        }
        if fallback_name
            .as_ref()
            .is_none_or(|(prev_ts, _)| ts >= *prev_ts)
        {
            fallback_name = Some((ts, name.to_string()));
        }
    }
    matched_name.or(fallback_name).map(|(_, name)| name)
}

pub fn automatic_cached_type(value: &Value) -> Option<u8> {
    let kind = u8::try_from(value.get("device_type")?.as_u64()?).ok()?;
    crate::device_type::supports_automatic_session_type(u32::from(kind)).then_some(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_scoped_to_owner_and_consistent_device_ids() {
        let dir =
            std::env::temp_dir().join(format!("clipboard-cache-test-{}", uuid::Uuid::new_v4()));
        let xiaomi = dir.join("xiaomi");
        std::fs::create_dir_all(&xiaomi).unwrap();
        std::fs::write(xiaomi.join("account-cache-owner"), "fixture-account-a").unwrap();
        let records = serde_json::json!({
            "aabbccdd": {"device_id": "AABBCCDD", "device_type": 2},
            "11223344": {"device_id": "55667788", "device_type": 1},
            "01020304": {"device_id": "01020304"},
            "05060708": {"device_id": "05060708", "device_type": 4},
            "090a0b0c": {"device_id": "090A0B0C", "device_type": 3}
        });
        std::fs::write(
            xiaomi.join("ble-wlan-endpoints.json"),
            serde_json::to_vec(&records).unwrap(),
        )
        .unwrap();
        assert!(load_account_endpoints(&dir, None).is_none());
        assert!(load_account_endpoints(&dir, Some("fixture-account-b")).is_none());
        let map = load_account_endpoints(&dir, Some("fixture-account-a")).unwrap();
        assert_eq!(automatic_cached_type(map.get("AABBCCDD").unwrap()), Some(2));
        assert_eq!(automatic_cached_type(map.get("05060708").unwrap()), Some(4));
        assert_eq!(automatic_cached_type(map.get("090A0B0C").unwrap()), None);
        assert!(!map.contains_key("11223344"));
        assert_eq!(automatic_cached_type(map.get("01020304").unwrap()), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upsert_enforces_account_owner_and_normalizes_key_atomically() {
        let dir =
            std::env::temp_dir().join(format!("clipboard-cache-upsert-{}", uuid::Uuid::new_v4()));
        let xiaomi = dir.join("xiaomi");
        std::fs::create_dir_all(&xiaomi).unwrap();
        std::fs::write(xiaomi.join("account-cache-owner"), "account-a").unwrap();

        assert!(
            !upsert_endpoint_entry(&dir, Some("account-b"), "aabbccdd", |obj| {
                obj.insert("device_type".into(), serde_json::json!(1));
            })
            .unwrap()
        );
        assert!(load_account_endpoints(&dir, Some("account-a")).is_none());

        assert!(
            upsert_endpoint_entry(&dir, Some("account-a"), "aabbccdd", |obj| {
                obj.insert("device_type".into(), serde_json::json!(1));
                obj.insert("device_name".into(), serde_json::json!("TestPhone"));
            })
            .unwrap()
        );
        let map = load_account_endpoints(&dir, Some("account-a")).unwrap();
        assert_eq!(
            map.get("AABBCCDD")
                .and_then(|v| v.get("device_name"))
                .and_then(Value::as_str),
            Some("TestPhone")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn switching_owner_clears_old_entries_and_rejects_stale_and_anonymous_writers() {
        let dir =
            std::env::temp_dir().join(format!("endpoint-owner-fixture-{}", uuid::Uuid::new_v4()));
        set_account_cache_owner(&dir, "fixture-a").unwrap();
        assert!(upsert_endpoint_entry(&dir, Some("fixture-a"), "1234abcd", |_| {}).unwrap());
        assert!(!upsert_endpoint_entry(&dir, None, "5678abcd", |_| {}).unwrap());
        set_account_cache_owner(&dir, "fixture-a").unwrap();
        assert!(load_account_endpoints(&dir, Some("fixture-a")).is_some());
        set_account_cache_owner(&dir, "fixture-b").unwrap();
        assert!(load_account_endpoints(&dir, Some("fixture-a")).is_none());
        assert!(load_account_endpoints(&dir, Some("fixture-b")).is_none());
        assert!(!upsert_endpoint_entry(&dir, Some("fixture-a"), "1234abcd", |_| {}).unwrap());
        assert!(upsert_endpoint_entry(&dir, Some("fixture-b"), "5678abcd", |_| {}).unwrap());
        clear_account_endpoints(&dir);
        assert!(account_cache_owner(&dir).is_none());
        assert!(!upsert_endpoint_entry(&dir, Some("fixture-b"), "5678abcd", |_| {}).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_ipv4_subnet_handles_known_and_unknown_local_ip() {
        let local = Some(Ipv4Addr::new(192, 168, 31, 10));
        assert!(is_same_ipv4_subnet(local, "192.168.31.88", false));
        assert!(!is_same_ipv4_subnet(local, "192.168.32.88", true));
        assert!(!is_same_ipv4_subnet(local, "not-an-ip", true));
        assert!(!is_same_ipv4_subnet(None, "192.168.31.88", false));
        assert!(is_same_ipv4_subnet(None, "192.168.31.88", true));
        assert!(!is_same_ipv4_subnet(None, "not-an-ip", true));
    }
}
