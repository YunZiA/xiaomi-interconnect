//! Platform data-directory and display-name resolution shared by the UI, the
//! runtime and the inbound helper child process.

use std::env;
use std::path::PathBuf;

/// User-visible desktop platform name for copy shown in the UI or sent to peers.
pub const fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}

/// Fallback device name advertised to peers when the host name is unavailable.
pub const fn default_device_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows PC"
    } else {
        "Linux PC"
    }
}

/// Placeholder PC labels that carry no identifying information.
pub fn is_generic_pc_name(name: &str) -> bool {
    matches!(name.trim(), "Linux PC" | "Windows PC")
}

/// Host name used for the default local device name.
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

/// Resolves the same data directory used by the desktop UI when no explicit
/// XDG override is present.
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
