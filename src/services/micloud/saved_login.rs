//! 登录表单仅缓存账号和记忆选项；密码存入独立的系统密钥环条目。

use crate::host::credential_vault::{system_secret_store, SecretStore, SystemSecretStore};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

static LOGIN_STORE_LOCK: Mutex<()> = Mutex::new(());

fn metadata_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi/saved_login.json")
}

fn read_metadata(data_dir: &Path) -> Value {
    fs::read(metadata_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn metadata_fields(value: &Value) -> (String, bool) {
    let account = value
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let remember = value
        .get("remember")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (account, remember)
}

fn store(data_dir: &Path) -> SystemSecretStore {
    let config = crate::host::config::AppConfig::load_readonly(data_dir);
    system_secret_store(&format!("saved-login:{}", config.device_id), data_dir)
}

fn write_metadata(data_dir: &Path, account: &str, remember: bool) -> Result<()> {
    let path = metadata_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_vec(&json!({"account": account, "remember": remember}))?;
    crate::host::atomic_file::write(&path, &text)?;
    Ok(())
}

pub fn load_saved_login_metadata(data_dir: &Path) -> (String, bool) {
    metadata_fields(&read_metadata(data_dir))
}

fn migrate_locked(data_dir: &Path, value: &Value) -> Result<()> {
    let (account, remember) = metadata_fields(value);
    let Some(legacy) = value.get("password") else {
        return Ok(());
    };
    let secret = legacy.as_str().unwrap_or("");
    // 即使密钥环不可用，也不再保留旧明文；用户可重新输入。
    let migrated = if remember && !secret.is_empty() {
        store(data_dir).store(&json!({"account": account, "password": secret}).to_string())
    } else {
        Ok(())
    };
    write_metadata(data_dir, &account, remember && migrated.is_ok())?;
    migrated
}

pub fn migrate_saved_login(data_dir: &Path) -> Result<()> {
    let _lock = LOGIN_STORE_LOCK.lock().unwrap();
    migrate_locked(data_dir, &read_metadata(data_dir))
}

pub fn load_saved_login_credentials(data_dir: &Path) -> (String, String, bool) {
    let _lock = LOGIN_STORE_LOCK.lock().unwrap();
    let _ = migrate_locked(data_dir, &read_metadata(data_dir));
    let (account, remember) = metadata_fields(&read_metadata(data_dir));
    let secret = if remember {
        store(data_dir)
            .lookup()
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(|value| value.get("account").and_then(Value::as_str) == Some(account.as_str()))
            .and_then(|value| {
                value
                    .get("password")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    (account, secret, remember)
}

pub fn save_login_credentials(
    data_dir: &Path,
    account: &str,
    password: &str,
    remember: bool,
) -> Result<()> {
    let _lock = LOGIN_STORE_LOCK.lock().unwrap();
    let result = if remember && !password.is_empty() {
        store(data_dir).store(&json!({"account": account, "password": password}).to_string())
    } else {
        store(data_dir).clear()
    };
    write_metadata(data_dir, account, remember && result.is_ok())?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_login_metadata_respects_injected_data_directory() {
        let root =
            std::env::temp_dir().join(format!("saved-login-fixture-{}", uuid::Uuid::new_v4()));
        let a = root.join("a");
        let b = root.join("b");
        write_metadata(&a, "fixture-account", false).unwrap();
        assert_eq!(
            load_saved_login_metadata(&a),
            ("fixture-account".into(), false)
        );
        assert_eq!(load_saved_login_metadata(&b), (String::new(), true));
        let _ = std::fs::remove_dir_all(root);
    }
}
