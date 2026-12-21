//! 平台数据目录与默认设备显示名解析，供 UI、运行时与辅助路径共享。

use std::env;
use std::path::PathBuf;

/// 面向用户展示或发往对端设备的桌面平台名称。
pub const fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}

/// 当本机主机名不可用时向对端广播的兜底设备名称。
pub const fn default_device_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows PC"
    } else {
        "Linux PC"
    }
}

pub(crate) fn device_name_or_default(name: &str) -> &str {
    if name.is_empty() { default_device_name() } else { name }
}

/// 不携带有效识别信息的占位 PC 名称判定。
pub use interconnect_core::sdk::protocol::device_type::is_generic_pc_name;

/// 读取系统主机名，用于生成默认本地设备名称。
pub fn local_hostname() -> Option<String> {
    let variable = if cfg!(target_os = "windows") {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    };
    env::var(variable)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 解析未显式指定 XDG 覆盖目录时桌面端使用的默认数据目录。
pub fn default_data_directory() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(path) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            return path.join("XiaomiInterconnect");
        }
        if let Some(path) = env::var_os("USERPROFILE").map(PathBuf::from) {
            return path.join(".xiaomi-interconnect");
        }
    }
    if let Some(path) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path.join("clipboard-sync");
    }
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".local/share/clipboard-sync")
}
