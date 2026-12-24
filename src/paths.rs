//! 平台数据目录与默认设备显示名解析，供 UI、运行时与辅助路径共享。

use std::env;
use std::path::{Path, PathBuf};

/// 面向用户展示或发往对端设备的桌面平台名称。
pub const fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

/// 当本机主机名不可用时向对端广播的兜底设备名称。
pub const fn default_device_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows PC"
    } else if cfg!(target_os = "macos") {
        "macOS PC"
    } else {
        "Linux PC"
    }
}

pub(crate) fn device_name_or_default(name: &str) -> &str {
    if name.is_empty() { default_device_name() } else { name }
}

/// 不携带有效识别信息的占位 PC 名称判定。
pub use interconnect_core::sdk::protocol::device_type::is_generic_pc_name;

/// 规范化主机名：去除首尾空白并裁掉 Bonjour/mDNS 尾随的 `.local` 后缀。
fn normalize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let stripped = if bytes.len() >= 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".local") {
        trimmed[..trimmed.len() - 6].trim_end()
    } else {
        trimmed
    };
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_owned())
    }
}

#[cfg(unix)]
fn unix_gethostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` 指向有效可写内存，长度为 `buf.len()`；返回 0 时写入以 NUL 结尾的主机名。
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = String::from_utf8_lossy(&buf[..len]);
    normalize_hostname(&raw)
}

/// 读取系统主机名，用于生成默认本地设备名称。
pub fn local_hostname() -> Option<String> {
    let variable = if cfg!(target_os = "windows") {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    };
    if let Some(name) = env::var(variable).ok().and_then(|v| normalize_hostname(&v)) {
        return Some(name);
    }
    #[cfg(unix)]
    {
        return unix_gethostname();
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 按 macOS 规则解析默认数据目录：若显式提供绝对路径 `XDG_DATA_HOME` 仍优先遵循（兼容测试覆盖）。
#[cfg(any(target_os = "macos", all(test, unix)))]
fn resolve_macos_data_directory(xdg_data_home: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let Some(path) = xdg_data_home.filter(|path| path.is_absolute()) {
        return path.join("clipboard-sync");
    }
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        return home.join("Library/Application Support/XiaomiInterconnect");
    }
    PathBuf::from("/tmp/XiaomiInterconnect")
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
    #[cfg(target_os = "macos")]
    {
        let xdg = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let home = env::var_os("HOME").map(PathBuf::from);
        return resolve_macos_data_directory(xdg.as_deref(), home.as_deref());
    }
    #[cfg(not(target_os = "macos"))]
    {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_hostname_trims_whitespace_and_mdns_local_suffix() {
        assert_eq!(
            normalize_hostname("  demo-macbook.local  ").as_deref(),
            Some("demo-macbook")
        );
        assert_eq!(
            normalize_hostname("DemoHost.LOCAL").as_deref(),
            Some("DemoHost")
        );
        assert_eq!(
            normalize_hostname("workstation").as_deref(),
            Some("workstation")
        );
        assert_eq!(normalize_hostname(".local"), None);
        assert_eq!(normalize_hostname("   "), None);
    }

    #[test]
    fn normalize_hostname_handles_unicode_and_chinese_hostnames_without_panicking() {
        assert_eq!(normalize_hostname("我的Mac").as_deref(), Some("我的Mac"));
        assert_eq!(normalize_hostname("我的PC").as_deref(), Some("我的PC"));
        assert_eq!(
            normalize_hostname("小明的电脑.local").as_deref(),
            Some("小明的电脑")
        );
        assert_eq!(
            normalize_hostname("测试机.LOCAL").as_deref(),
            Some("测试机")
        );
        assert_eq!(normalize_hostname("电脑").as_deref(), Some("电脑"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_macos_data_directory_honors_absolute_xdg_then_app_support_then_tmp() {
        assert_eq!(
            resolve_macos_data_directory(
                Some(Path::new("/example/xdg-data")),
                Some(Path::new("/Users/demo")),
            ),
            PathBuf::from("/example/xdg-data/clipboard-sync")
        );
        assert_eq!(
            resolve_macos_data_directory(
                Some(Path::new("relative/xdg")),
                Some(Path::new("/Users/demo")),
            ),
            PathBuf::from("/Users/demo/Library/Application Support/XiaomiInterconnect")
        );
        assert_eq!(
            resolve_macos_data_directory(None, None),
            PathBuf::from("/tmp/XiaomiInterconnect")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_platform_defaults_and_hostname_fallback() {
        assert_eq!(platform_name(), "macOS");
        assert_eq!(default_device_name(), "macOS PC");
        if let Some(host) = local_hostname() {
            assert!(!host.is_empty());
            assert!(!host.to_ascii_lowercase().ends_with(".local"));
        }
    }
}
