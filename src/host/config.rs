use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use super::device_profile::{DeviceMode, NetworkDirectSettings, TransferSettings};
use super::notification_preferences::NotificationPreferences;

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
    #[serde(flatten)]
    pub(crate) notification_preferences: NotificationPreferences,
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
    #[serde(default)]
    pub device_mode: DeviceMode,
    /// 按设备身份持久化的单源网络与直连配置（`WifiDirectMode` + `NetworkAdvancedSettings`）。
    #[serde(default)]
    pub network_direct: NetworkDirectSettings,
    /// 跨端剪贴板同步开关（收口至单一 `AppConfig` 持久化）。
    #[serde(default = "default_clipboard_sync_enabled")]
    pub clipboard_sync_enabled: bool,
    /// 小米互传自定义接收目录（`None` 时按系统下载目录解析）。
    #[serde(default)]
    pub mishare_save_dir: Option<String>,
    /// 自动更新通道覆盖（`None` 时按当前二进制构建通道自动推断）。
    #[serde(default)]
    pub update_channel: Option<super::updater::UpdateChannel>,
    /// 是否启用后台自动检查 GitHub 新版本。
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// 是否启用后台静默下载并校验更新包（`None` 时跟随当前通道默认策略）。
    #[serde(default)]
    pub auto_download_updates: Option<bool>,
    /// 用户主动忽略的远端构建标识（不再在侧栏展示未读红点或后台自动下载）。
    #[serde(default)]
    pub ignored_update_build_id: Option<String>,
    /// 界面显示语言偏好（`system` 跟随系统、`zh-CN` 简体中文、`en-US` 英文）。
    #[serde(default)]
    pub language: crate::i18n::LanguagePreference,
    pub data_dir: PathBuf,
}

/// 单次配置读取的实时值，供独立协议线程读取而不触发初始化。
pub struct LiveSettings {
    pub device_name: String,
    pub trusted_device_type: i32,
    pub notification_relay_enabled: bool,
    pub mirror_relay_enabled: bool,
}

pub const DEFAULT_TTL_SECONDS: i64 = 43_200;
/// 剪贴板历史条目上限默认常量（全仓唯一源）。
pub const DEFAULT_MAX_HISTORY: usize = 50;

fn default_persist_clipboard_history() -> bool {
    true
}

fn default_ttl_seconds() -> i64 {
    DEFAULT_TTL_SECONDS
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

fn default_clipboard_sync_enabled() -> bool {
    true
}

fn default_auto_check_updates() -> bool {
    true
}

const MAX_DEVICE_NAME_BYTES: usize = 64;

#[derive(Default)]
struct Migration {
    save: bool,
    // 只删除已成功导入的旧文件，单独迁移设备身份绝不能清除未读取的配置。
    imported: Vec<&'static str>,
}

impl AppConfig {
    fn parse_readonly(data_dir: &std::path::Path) -> (Self, Migration) {
        let config_path = data_dir.join("config.json");
        if let Ok(data) = std::fs::read_to_string(&config_path) {
            if let Ok(mut raw_val) = serde_json::from_str::<serde_json::Value>(&data) {
                // 未知身份或损坏的偏好不能导致整个配置被丢弃、重生成设备 ID。
                if raw_val.get("device_mode").is_some_and(|v| serde_json::from_value::<DeviceMode>(v.clone()).is_err()) {
                    raw_val["device_mode"] = serde_json::json!(DeviceMode::default());
                    raw_val["cross_device_flow_enabled"] = false.into();
                }
                if raw_val.get("network_direct").is_some_and(|v| !v.is_object()) {
                    raw_val["network_direct"] =
                        serde_json::json!(NetworkDirectSettings::all_lan_only_fallback());
                }
                if raw_val
                    .get("language")
                    .is_some_and(|v| serde_json::from_value::<crate::i18n::LanguagePreference>(v.clone()).is_err())
                {
                    raw_val["language"] = serde_json::json!(crate::i18n::LanguagePreference::default());
                }
                if let Ok(mut config) = serde_json::from_value::<AppConfig>(raw_val.clone()) {
                    // 调用方指定的私有数据目录为权威目录，避免陈旧配置重定向凭据路径。
                    config.data_dir = data_dir.to_path_buf();
                    let mut migration = Migration::default();
                    if raw_val.get("network_direct").is_none() {
                        if let Some(legacy_val) = raw_val.get("transfer_settings") {
                            config.network_direct = if legacy_val.is_object() {
                                serde_json::from_value::<TransferSettings>(legacy_val.clone())
                                    .map(|legacy| NetworkDirectSettings::migrate_from_legacy(&legacy))
                                    .unwrap_or_else(|_| NetworkDirectSettings::all_lan_only_fallback())
                            } else {
                                NetworkDirectSettings::all_lan_only_fallback()
                            };
                            migration.save = true;
                        }
                    }
                    if raw_val.get("device_mode").is_none() && raw_val.get("spoof_as_pad").is_some() {
                        if raw_val["spoof_as_pad"] == true {
                            config.device_mode = DeviceMode::XiaomiPad;
                        }
                        migration.save = true;
                    }
                    if raw_val.get("clipboard_sync_enabled").is_none() {
                        if let Ok(raw) =
                            std::fs::read_to_string(data_dir.join("clipboard_sync_enabled.txt"))
                        {
                            let t = raw.trim();
                            config.clipboard_sync_enabled =
                                !(t == "0" || t.eq_ignore_ascii_case("false"));
                            migration.imported.push("clipboard_sync_enabled.txt");
                        }
                    }
                    if raw_val.get("mishare_save_dir").is_none() {
                        if let Ok(raw) =
                            std::fs::read_to_string(data_dir.join("mishare_save_dir.txt"))
                        {
                            let t = raw.trim();
                            if !t.is_empty() {
                                config.mishare_save_dir = Some(t.to_owned());
                                migration.imported.push("mishare_save_dir.txt");
                            }
                        }
                    }
                    migration.save |= !migration.imported.is_empty();
                    return (config, migration);
                }
            }
        }

        let mut clipboard_sync_enabled = true;
        if let Ok(raw) = std::fs::read_to_string(data_dir.join("clipboard_sync_enabled.txt")) {
            let t = raw.trim();
            clipboard_sync_enabled = !(t == "0" || t.eq_ignore_ascii_case("false"));
        }
        let mishare_save_dir = std::fs::read_to_string(data_dir.join("mishare_save_dir.txt"))
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|s| !s.is_empty());

        let config = AppConfig {
            device_id: uuid::Uuid::new_v4().to_string(),
            device_name: hostname(),
            sync_port: 14929, // 兼容端口；小米 mDNS 5353 仅作 UDP 发现
            poll_interval_ms: 500,
            max_history: DEFAULT_MAX_HISTORY,
            persist_clipboard_history: true,
            ttl_seconds: DEFAULT_TTL_SECONDS,
            notification_preferences: NotificationPreferences::default(),
            tray_flash_enabled: true,
            cross_device_flow_enabled: true,
            notification_relay_enabled: true,
            mirror_relay_enabled: true,
            device_mode: DeviceMode::default(),
            network_direct: NetworkDirectSettings::default(),
            clipboard_sync_enabled,
            mishare_save_dir,
            update_channel: None,
            auto_check_updates: true,
            auto_download_updates: None,
            ignored_update_build_id: None,
            language: crate::i18n::LanguagePreference::default(),
            data_dir: data_dir.to_path_buf(),
        };
        (config, Migration { save: true, ..Default::default() })
    }

    /// 只读加载配置（不创建目录也不写盘），供只读辅助组件与单元测试使用。
    pub fn load_readonly(data_dir: &std::path::Path) -> Self {
        Self::parse_readonly(data_dir).0
    }

    pub fn load_or_default(data_dir: PathBuf) -> Self {
        protect_directory(&data_dir);
        let (config, migration) = Self::parse_readonly(&data_dir);
        if migration.save && config.save().is_ok() {
            for name in migration.imported {
                let _ = std::fs::remove_file(data_dir.join(name));
            }
        }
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

    /// 一次读取磁盘上的热配置，保留启动配置作为缺失字段的回退。
    pub fn current_settings(&self) -> LiveSettings {
        let raw = std::fs::read(self.data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let field = |name: &str| raw.as_ref().and_then(|value| value.get(name));
        LiveSettings {
            device_name: field("device_name")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| self.device_name.clone()),
            trusted_device_type: field("device_mode")
                .and_then(|value| serde_json::from_value::<DeviceMode>(value.clone()).ok())
                .or_else(|| field("spoof_as_pad")?.as_bool().map(|pad| {
                    if pad { DeviceMode::XiaomiPad } else { DeviceMode::XiaomiPc }
                }))
                .unwrap_or(self.device_mode).device_type() as i32,
            notification_relay_enabled: field("notification_relay_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(self.notification_relay_enabled),
            mirror_relay_enabled: field("mirror_relay_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(self.mirror_relay_enabled),
        }
    }

    pub fn resolved_download_dir(&self) -> PathBuf {
        resolve_configured_download_dir(self.mishare_save_dir.clone())
    }

    pub fn save(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        protect_directory(&self.data_dir);
        crate::host::atomic_file::write(
            &self.data_dir.join("config.json"),
            &serde_json::to_vec_pretty(self)?,
        )?;
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("clipboard.db")
    }
}

/// 系统默认下载目录探测（仅作 `mishare_save_dir` 未配置时的回退）。
pub fn default_system_download_dir() -> PathBuf {
    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(dl) = user_dirs.download_dir() {
            if dl.is_dir() || std::fs::create_dir_all(dl).is_ok() {
                return dl.to_path_buf();
            }
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR").map(PathBuf::from) {
        if xdg.is_dir() {
            return xdg;
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let zh = home.join("下载");
        if zh.is_dir() {
            return zh;
        }
        let en = home.join("Downloads");
        if en.is_dir() {
            return en;
        }
    }
    std::env::temp_dir()
}


pub(crate) fn resolve_configured_download_dir(custom: Option<String>) -> PathBuf {
    if let Some(trimmed) = custom
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(trimmed);
        if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
    }
    default_system_download_dir()
}


#[cfg(test)]
mod tests {
    use super::{AppConfig, DeviceMode};
    use crate::host::device_profile::{
        derive_legacy_preferences, migrate_legacy_preferences, NetworkAdvancedSettings,
        TransferPreferences, WifiDirectMode,
    };
    use crate::host::notification_preferences::NotificationCategory;

    #[test]
    fn notification_preferences_preserve_legacy_keys_and_isolate_invalid_values() {
        use NotificationCategory::{Clipboard, MiShare, PhoneNotification, RingFind};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = AppConfig::load_or_default(dir.path().to_owned());
        config.cross_device_flow_enabled = false;
        config.notification_preferences.enabled = false;
        let mut legacy = serde_json::to_value(&config).unwrap();
        assert_eq!(legacy["notifications_enabled"], false);
        assert!(legacy.get("notification_preferences").is_none());
        let keys = [
            ("clipboard_notification_enabled", Clipboard),
            ("mishare_notification_enabled", MiShare),
            ("phone_notification_enabled", PhoneNotification),
            ("ringfind_notification_enabled", RingFind),
        ];
        for (key, _) in keys {
            assert_eq!(
                legacy.as_object_mut().unwrap().remove(key),
                Some(true.into())
            );
        }
        std::fs::write(&path, legacy.to_string()).unwrap();
        let loaded = AppConfig::load_or_default(dir.path().to_owned());
        assert_eq!(
            loaded.notification_preferences,
            config.notification_preferences
        );

        let mut missing_master = legacy.clone();
        missing_master
            .as_object_mut()
            .unwrap()
            .remove("notifications_enabled");
        let restored: AppConfig = serde_json::from_value(missing_master).unwrap();
        assert_eq!(restored.notification_preferences, Default::default());
        let mut invalid_master = legacy.clone();
        invalid_master["notifications_enabled"] = serde_json::Value::Null;
        let restored: AppConfig = serde_json::from_value(invalid_master).unwrap();
        assert_eq!(
            restored.notification_preferences,
            config.notification_preferences
        );

        for (key, category) in keys {
            for invalid in [serde_json::Value::Null, "false".into(), 1.into()] {
                let mut damaged = legacy.clone();
                damaged[key] = invalid;
                let bytes = serde_json::to_vec(&damaged).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                let restored = AppConfig::load_or_default(dir.path().to_owned());
                assert_eq!(restored.device_id, config.device_id);
                assert!(!restored.cross_device_flow_enabled);
                let mut expected = config.notification_preferences;
                expected.set(category, false);
                assert_eq!(restored.notification_preferences, expected, "{key}");
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn migration_preserves_unrelated_settings_and_legacy_files() {
        let root = std::env::temp_dir().join(format!("fixture-mode-{}", uuid::Uuid::new_v4()));
        let mut config = AppConfig::load_or_default(root.clone());
        config.mishare_save_dir = Some("fixture-downloads".into());
        let path = root.join("config.json");
        let mut json = serde_json::to_value(&config).unwrap();
        json.as_object_mut().unwrap().remove("device_mode");
        json["spoof_as_pad"] = true.into();
        std::fs::write(&path, json.to_string()).unwrap();
        let legacy = root.join("mishare_save_dir.txt");
        std::fs::write(&legacy, "fixture-ignore").unwrap();
        assert_eq!(AppConfig::load_readonly(&root).device_mode, DeviceMode::XiaomiPad);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), json.to_string());
        let mut migrated = AppConfig::load_or_default(root.clone());
        assert_eq!(migrated.device_id, config.device_id);
        assert_eq!(migrated.current_settings().trusted_device_type, 2);
        assert_eq!(migrated.mishare_save_dir, config.mishare_save_dir);
        assert!(legacy.exists());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("spoof_as_pad"));
        migrated.device_mode = DeviceMode::MacBook;
        migrated
            .network_direct
            .set_wifi_direct_mode(DeviceMode::XiaomiPc, WifiDirectMode::AllowSwitch);
        migrated
            .network_direct
            .set_wifi_direct_mode(DeviceMode::MacBook, WifiDirectMode::LanOnly);
        migrated.save().unwrap();
        assert_eq!(config.current_settings().trusted_device_type, 14);
        let loaded = AppConfig::load_readonly(&root);
        assert_eq!(
            loaded.network_direct.wifi_direct_mode(DeviceMode::XiaomiPc),
            WifiDirectMode::AllowSwitch
        );
        assert_eq!(
            loaded.network_direct.wifi_direct_mode(DeviceMode::MacBook),
            WifiDirectMode::LanOnly
        );
        json["device_mode"] = "macbook".into();
        json.as_object_mut().unwrap().remove("network_direct");
        json["transfer_settings"] = serde_json::json!({
            "macbook": {"allow_cross_network": true}
        });
        std::fs::write(&path, json.to_string()).unwrap();
        let damaged = AppConfig::load_readonly(&root);
        assert_eq!(damaged.device_id, config.device_id);
        assert_eq!(damaged.device_mode, DeviceMode::MacBook);
        assert_eq!(
            damaged.network_direct.wifi_direct_mode(damaged.device_mode),
            WifiDirectMode::LanOnly
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lossless_four_branch_migration_from_legacy_transfer_settings() {
        // 1. 纯函数四分支映射核验（§10.2）
        assert_eq!(
            migrate_legacy_preferences(None),
            (
                WifiDirectMode::ConcurrentOnly,
                NetworkAdvancedSettings::default()
            )
        );
        assert_eq!(
            migrate_legacy_preferences(Some(TransferPreferences {
                prefer_lan: false,
                prevent_wifi_switch: false,
                allow_cross_network: false,
            })),
            (
                WifiDirectMode::LanOnly,
                NetworkAdvancedSettings {
                    prefer_lan_when_concurrent: false,
                    ..NetworkAdvancedSettings::default()
                }
            )
        );
        assert_eq!(
            migrate_legacy_preferences(Some(TransferPreferences {
                prefer_lan: true,
                prevent_wifi_switch: true,
                allow_cross_network: true,
            })),
            (
                WifiDirectMode::ConcurrentOnly,
                NetworkAdvancedSettings {
                    prefer_lan_when_concurrent: true,
                    ..NetworkAdvancedSettings::default()
                }
            )
        );
        assert_eq!(
            migrate_legacy_preferences(Some(TransferPreferences {
                prefer_lan: false,
                prevent_wifi_switch: false,
                allow_cross_network: true,
            })),
            (
                WifiDirectMode::AllowSwitch,
                NetworkAdvancedSettings {
                    prefer_lan_when_concurrent: false,
                    ..NetworkAdvancedSettings::default()
                }
            )
        );

        // 2. 单向派生与逆向迁移语义一致
        for mode in [
            WifiDirectMode::LanOnly,
            WifiDirectMode::ConcurrentOnly,
            WifiDirectMode::AllowSwitch,
        ] {
            for prefer_lan in [true, false] {
                let adv = NetworkAdvancedSettings {
                    prefer_lan_when_concurrent: prefer_lan,
                    ..NetworkAdvancedSettings::default()
                };
                let derived = derive_legacy_preferences(mode, adv);
                let (migrated_mode, migrated_adv) = migrate_legacy_preferences(Some(derived));
                assert_eq!(migrated_mode, mode);
                assert_eq!(migrated_adv.prefer_lan_when_concurrent, prefer_lan);
            }
        }

        // 3. config.json 落盘迁移：load_readonly 绝不写盘，load_or_default 迁移后落盘且保留各身份语义
        let root = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-legacy-direct-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_json = serde_json::json!({
            "device_id": "test-legacy-id",
            "device_name": "测试主机",
            "sync_port": 14929,
            "poll_interval_ms": 500,
            "max_history": 50,
            "device_mode": "xiaomi_pc",
            "transfer_settings": {
                "pc": { "prefer_lan": false, "prevent_wifi_switch": false, "allow_cross_network": true },
                "macbook": { "prefer_lan": true, "prevent_wifi_switch": true, "allow_cross_network": false },
                "pad": { "prefer_lan": false, "prevent_wifi_switch": true, "allow_cross_network": true }
            },
            "data_dir": root
        });
        let config_path = root.join("config.json");
        let raw_before = serde_json::to_string_pretty(&legacy_json).unwrap();
        std::fs::write(&config_path, &raw_before).unwrap();

        let ro = AppConfig::load_readonly(&root);
        assert_eq!(
            ro.network_direct.wifi_direct_mode(DeviceMode::XiaomiPc),
            WifiDirectMode::AllowSwitch
        );
        assert!(!ro.network_direct.network_advanced(DeviceMode::XiaomiPc).prefer_lan_when_concurrent);
        assert_eq!(
            ro.network_direct.wifi_direct_mode(DeviceMode::MacBook),
            WifiDirectMode::LanOnly
        );
        assert!(ro.network_direct.network_advanced(DeviceMode::MacBook).prefer_lan_when_concurrent);
        assert_eq!(
            ro.network_direct.wifi_direct_mode(DeviceMode::XiaomiPad),
            WifiDirectMode::ConcurrentOnly
        );
        assert!(!ro.network_direct.network_advanced(DeviceMode::XiaomiPad).prefer_lan_when_concurrent);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            raw_before,
            "load_readonly 绝不能写盘"
        );

        let migrated = AppConfig::load_or_default(root.clone());
        assert_eq!(migrated.device_id, "test-legacy-id");
        let saved_after = std::fs::read_to_string(&config_path).unwrap();
        assert!(saved_after.contains("network_direct"));
        assert!(!saved_after.contains("transfer_settings"));
        std::fs::remove_dir_all(root).unwrap();
    }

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
            AppConfig::validate_device_name(&"x".repeat(64))
                .unwrap()
                .len(),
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
        assert_eq!(config.current_settings().device_name, "旧名称");

        config.device_name = "新名称".to_owned();
        config.save().unwrap();
        assert_eq!(config.current_settings().device_name, "新名称");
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

        let live = config.current_settings();
        assert!(!live.notification_relay_enabled);
        assert!(!live.mirror_relay_enabled);

        let reloaded = AppConfig::load_or_default(data_dir.clone());
        assert!(!reloaded.cross_device_flow_enabled);
        assert!(!reloaded.notification_relay_enabled);
        assert!(!reloaded.mirror_relay_enabled);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn legacy_txt_migrates_once_and_load_readonly_never_writes_disk() {
        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-migrate-test-{}",
            uuid::Uuid::new_v4()
        ));
        // load_readonly 对空目录绝不创建目录或 config.json
        let readonly = AppConfig::load_readonly(&data_dir);
        assert!(readonly.clipboard_sync_enabled);
        assert!(!data_dir.exists());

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
        std::fs::write(data_dir.join("clipboard_sync_enabled.txt"), "0").unwrap();
        let custom_dl = data_dir.join("custom_dl");
        std::fs::write(
            data_dir.join("mishare_save_dir.txt"),
            custom_dl.to_string_lossy().as_bytes(),
        )
        .unwrap();

        let migrated = AppConfig::load_or_default(data_dir.clone());
        assert!(!migrated.clipboard_sync_enabled);
        assert_eq!(
            migrated.mishare_save_dir.as_deref(),
            Some(custom_dl.to_string_lossy().as_ref())
        );
        // 迁移后旧 txt 已移除，且再次 load_or_default 不会覆写 config.json
        assert!(!data_dir.join("clipboard_sync_enabled.txt").exists());
        assert!(!data_dir.join("mishare_save_dir.txt").exists());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn language_preference_defaults_to_system_falls_back_on_corrupt_value_and_roundtrips() {
        use crate::i18n::LanguagePreference;

        let data_dir = std::env::temp_dir().join(format!(
            "xiaomi-interconnect-lang-config-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let legacy_json = serde_json::json!({
            "device_id": "test-lang-dev-id",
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
        assert_eq!(config.language, LanguagePreference::System);

        config.language = LanguagePreference::EnUs;
        config.save().unwrap();
        let reloaded = AppConfig::load_readonly(&data_dir);
        assert_eq!(reloaded.language, LanguagePreference::EnUs);
        assert_eq!(reloaded.device_id, "test-lang-dev-id");

        // 损坏的 language 字段必须优雅回退为 System 且保留原有 device_id。
        let mut corrupt = serde_json::to_value(&reloaded).unwrap();
        corrupt["language"] = serde_json::json!("xx-INVALID");
        std::fs::write(
            data_dir.join("config.json"),
            serde_json::to_vec_pretty(&corrupt).unwrap(),
        )
        .unwrap();
        let recovered = AppConfig::load_readonly(&data_dir);
        assert_eq!(recovered.language, LanguagePreference::System);
        assert_eq!(recovered.device_id, "test-lang-dev-id");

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
