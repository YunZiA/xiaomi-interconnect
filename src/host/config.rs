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
    /// 跨设备流转总开关：控制本地设备发现、广播与全部互联服务（剪贴板/互传/通知/投屏/响铃等）的启停。
    #[serde(default = "default_cross_device_flow_enabled")]
    pub cross_device_flow_enabled: bool,
    /// 跨设备通知流转分项开关：控制是否向手机协商密钥并接收局域网与云端通知流转。
    #[serde(default = "default_notification_relay_enabled")]
    pub notification_relay_enabled: bool,
    /// 投屏与应用流转分项开关：控制是否对外宣告投屏能力及允许本机与手机之间的屏幕镜像/应用流转。
    #[serde(default = "default_mirror_relay_enabled")]
    pub mirror_relay_enabled: bool,
    /// 是否在 `TrustedDeviceInfoFrame` 中向手机上报为平板（`device_type = 2`），
    /// 关闭时上报为标准电脑（`device_type = 4`）。
    #[serde(default)]
    pub spoof_as_pad: bool,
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

fn default_cross_device_flow_enabled() -> bool {
    true
}

fn default_notification_relay_enabled() -> bool {
    true
}

fn default_mirror_relay_enabled() -> bool {
    true
}

/// 当 `spoof_as_pad` 发生切换或进程刚启动时，接下来的若干次 BLE `00150323` 同步
/// 会先发送 `build_device_offline_notify` 再发送 `build_device_info_sync`，
/// 强制手机端 `libmicontinuity.so` 的 `DevRepo` 驱逐旧缓存并更新 `device_type`。
static PENDING_DEVICE_TYPE_EVICT_COUNT: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(3);

pub fn request_device_type_cache_evict() {
    PENDING_DEVICE_TYPE_EVICT_COUNT.store(3, std::sync::atomic::Ordering::Release);
}

pub fn has_pending_device_type_cache_evict() -> bool {
    PENDING_DEVICE_TYPE_EVICT_COUNT.load(std::sync::atomic::Ordering::Acquire) > 0
}

pub fn take_pending_device_type_cache_evict() -> bool {
    let mut cur = PENDING_DEVICE_TYPE_EVICT_COUNT.load(std::sync::atomic::Ordering::Acquire);
    while cur > 0 {
        match PENDING_DEVICE_TYPE_EVICT_COUNT.compare_exchange_weak(
            cur,
            cur - 1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

const MAX_DEVICE_NAME_BYTES: usize = 64;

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
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            spoof_as_pad: false,
            data_dir,
        };

        let _ = config.save();
        config
    }

    /// 验证并规范化本机名称；名称必须非空、无控制字符且不超过 64 字节。
    pub fn validate_device_name(device_name: &str) -> anyhow::Result<String> {
        let name = device_name.trim();
        if name.is_empty()
            || name.len() > MAX_DEVICE_NAME_BYTES
            || name.chars().any(char::is_control)
        {
            anyhow::bail!("本机名称不能为空、不能含控制字符且最多为 64 字节");
        }
        Ok(name.to_owned())
    }

    /// 从磁盘读取最新名称，使独立运行的 Xiaomi 广播线程无需重启即可跟进设置。
    pub fn current_device_name(&self) -> String {
        std::fs::read(self.data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|config| config.get("device_name")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| self.device_name.clone())
    }

    /// 返回当前应上报给手机 `TrustedDeviceInfoFrame` 的 `device_type`（`2` = 平板，`4` = 电脑）。
    pub fn current_trusted_device_type(&self) -> i32 {
        let spoof = std::fs::read(self.data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|config| config.get("spoof_as_pad")?.as_bool())
            .unwrap_or(self.spoof_as_pad);
        if spoof { 2 } else { 4 }
    }

    /// 从磁盘读取最新的跨设备通知流转开关状态。
    pub fn current_notification_relay_enabled(&self) -> bool {
        std::fs::read(self.data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|config| config.get("notification_relay_enabled")?.as_bool())
            .unwrap_or(self.notification_relay_enabled)
    }

    /// 从磁盘读取最新的投屏与应用流转开关状态。
    pub fn current_mirror_relay_enabled(&self) -> bool {
        std::fs::read(self.data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|config| config.get("mirror_relay_enabled")?.as_bool())
            .unwrap_or(self.mirror_relay_enabled)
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

/// 解析小米互传当前生效的接收保存目录（由宿主配置层对外统一暴露，避免 UI 直接依赖底层协议模块）。
pub fn resolve_download_dir() -> PathBuf {
    crate::continuity::channel_rpc::resolve_download_dir()
}

/// 更新小米互传的接收保存目录。
pub fn set_download_dir(path: &std::path::Path) -> anyhow::Result<()> {
    crate::continuity::channel_rpc::set_download_dir(path)
}

/// 查询跨端剪贴板同步开关当前状态。
pub fn is_cross_device_clipboard_sync_enabled() -> bool {
    crate::continuity::channel_rpc::is_cross_device_clipboard_sync_enabled()
}

/// 更新跨端剪贴板同步开关状态。
pub fn set_cross_device_clipboard_sync_enabled(enabled: bool) -> anyhow::Result<()> {
    crate::continuity::channel_rpc::set_cross_device_clipboard_sync_enabled(enabled)
}

#[cfg(test)]
mod tests {
    use super::AppConfig;

    #[test]
    fn validates_local_device_name_boundaries() {
        assert_eq!(
            AppConfig::validate_device_name("  我的电脑  ").unwrap(),
            "我的电脑"
        );
        assert!(AppConfig::validate_device_name("  ").is_err());
        assert!(AppConfig::validate_device_name("设备\n名称").is_err());
        assert!(AppConfig::validate_device_name(&"名".repeat(22)).is_err());
        assert_eq!(
            AppConfig::validate_device_name(&"x".repeat(64)).unwrap().len(),
            64
        );
        assert!(AppConfig::validate_device_name(&"x".repeat(65)).is_err());
    }

    #[test]
    fn reads_device_name_again_after_configuration_changes() {
        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-config-test-{}",
            uuid::Uuid::new_v4()
        ));
        let mut config = AppConfig::load_or_default(data_dir.clone());
        config.device_name = "旧名称".to_owned();
        config.save().unwrap();
        assert_eq!(config.current_device_name(), "旧名称");

        config.device_name = "新名称".to_owned();
        config.save().unwrap();
        assert_eq!(config.current_device_name(), "新名称");
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn flow_switches_default_enabled_for_legacy_config_and_persist_updates() {
        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-flow-config-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let legacy_json = serde_json::json!({
            "device_id": "test-dev-id",
            "device_name": "测试主机",
            "sync_port": 14929,
            "poll_interval_ms": 500,
            "max_history": 50,
            "data_dir": data_dir
        });
        std::fs::write(
            data_dir.join("config.json"),
            serde_json::to_vec_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        let mut config = AppConfig::load_or_default(data_dir.clone());
        assert!(config.cross_device_flow_enabled);
        assert!(config.notification_relay_enabled);
        assert!(config.mirror_relay_enabled);

        config.cross_device_flow_enabled = false;
        config.notification_relay_enabled = false;
        config.mirror_relay_enabled = false;
        config.save().unwrap();

        assert!(!config.current_notification_relay_enabled());
        assert!(!config.current_mirror_relay_enabled());

        let reloaded = AppConfig::load_or_default(data_dir.clone());
        assert!(!reloaded.cross_device_flow_enabled);
        assert!(!reloaded.notification_relay_enabled);
        assert!(!reloaded.mirror_relay_enabled);
        std::fs::remove_dir_all(data_dir).unwrap();
    }
}

fn hostname() -> String {
    if let Some(name) = crate::paths::local_hostname() {
        return name;
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::paths::default_device_name().into())
}

fn protect_directory(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
}

