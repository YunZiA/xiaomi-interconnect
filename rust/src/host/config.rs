use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub device_id: String,
    pub device_name: String,
    pub sync_port: u16,
    pub poll_interval_ms: u64,
    pub max_history: usize,
    #[serde(default = "default_persist_clipboard_history")]
    pub persist_clipboard_history: bool,
    #[serde(default = "default_ttl_seconds")]
    pub ttl_seconds: i64,
    #[serde(default = "default_notifications_enabled")]
    pub notifications_enabled: bool,
    #[serde(default = "default_tray_flash_enabled")]
    pub tray_flash_enabled: bool,
    pub data_dir: PathBuf,
}

pub const DEFAULT_TTL_SECONDS: i64 = 43_200;

fn default_persist_clipboard_history() -> bool {
    true
}

fn default_ttl_seconds() -> i64 {
    DEFAULT_TTL_SECONDS
}

fn default_notifications_enabled() -> bool {
    true
}

fn default_tray_flash_enabled() -> bool {
    true
}

impl AppConfig {
    pub fn load_or_default(data_dir: PathBuf) -> Self {
        protect_directory(&data_dir);
        let config_path = data_dir.join("config.json");
        if let Ok(data) = std::fs::read_to_string(&config_path) {
            if let Ok(mut config) = serde_json::from_str::<AppConfig>(&data) {
                // The caller-selected private data directory is authoritative;
                // a stale or modified config must not redirect credential files.
                config.data_dir = data_dir;
                let _ = config.save();
                return config;
            }
        }

        let config = AppConfig {
            device_id: uuid::Uuid::new_v4().to_string(),
            device_name: hostname(),
            sync_port: 14929, // clipboard-sync compatibility TCP port; Xiaomi mDNS 5353 is UDP discovery only
            poll_interval_ms: 500,
            max_history: 50,
            persist_clipboard_history: true,
            ttl_seconds: DEFAULT_TTL_SECONDS,
            notifications_enabled: true,
            tray_flash_enabled: true,
            data_dir,
        };

        let _ = config.save();
        config
    }

    pub fn save(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        protect_directory(&self.data_dir);
        let path = self.data_dir.join("config.json");
        let temporary = self
            .data_dir
            .join(format!(".config.{}.tmp", uuid::Uuid::new_v4()));
        let json = serde_json::to_vec_pretty(self)?;
        std::fs::write(&temporary, json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("clipboard.db")
    }

    pub fn key_path(&self) -> PathBuf {
        self.data_dir.join("keys")
    }
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "Linux Device".into())
}

fn protect_directory(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_config_defaults_to_persistent_clipboard_history() {
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "device_id": "device",
            "device_name": "Linux PC",
            "sync_port": 14929,
            "poll_interval_ms": 500,
            "max_history": 50,
            "data_dir": "/tmp/clipboard-sync-test"
        }))
        .expect("legacy config should remain readable");

        assert!(config.persist_clipboard_history);
        assert_eq!(config.ttl_seconds, DEFAULT_TTL_SECONDS);
    }
}
