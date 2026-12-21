//! 在平台文件管理器中定位并打开文件或目录。
//!
//! 所有打开动作统一经由 [`open_path`] 派发，确保跨平台路由一致且错误可被上层感知。

use std::path::Path;
use std::process::Command;

/// 使用系统文件管理器打开目录，或用系统默认应用打开文件。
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
