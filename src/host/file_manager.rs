//! Reveals files and folders in the platform file manager.
//!
//! The UI previously spawned `xdg-open` directly, which silently did nothing
//! on Windows because that binary does not exist there. Every reveal action
//! goes through [`open_path`] so failure is reported instead of swallowed.

use std::path::Path;
use std::process::Command;

/// Opens `path` in the OS file manager (directories) or with the default
/// application (files).
pub fn open_path(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();

    #[cfg(target_os = "windows")]
    {
        Command::new("explorer").arg(path).spawn().map(|_| ())
    }

    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Command::new("open")
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
    }
}
