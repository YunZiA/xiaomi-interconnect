//! 平台开机自启动设置，与安装包使用相同的入口。

use anyhow::{Context, Result};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{env, fs, path::{Path, PathBuf}};

    const ENTRY: &str = "com.xiaomi.interconnect.desktop";
    const LEGACY_ENTRIES: &[&str] = &["XiaomiInterconnect.desktop", "clipboard-sync.desktop"];

    fn config_dir() -> Result<PathBuf> {
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(PathBuf::from).map(|home| home.join(".config")))
            .context("无法定位用户自启动配置目录")?;
        Ok(config.join("autostart"))
    }

    fn launch_path() -> Result<PathBuf> {
        if let Some(path) = env::var_os("APPIMAGE").map(PathBuf::from) {
            anyhow::ensure!(path.is_absolute() && path.is_file(), "AppImage 原文件已不存在");
            return Ok(path);
        }
        let exe = env::current_exe()?;
        anyhow::ensure!(!exe.components().any(|part| part.as_os_str().to_string_lossy().starts_with(".mount_")),
            "无法定位 AppImage 原文件，不能使用临时挂载路径设置自启动");
        Ok(exe)
    }

    fn quote_exec(path: &Path) -> Result<String> {
        let path = path.to_str().context("自启动路径不是有效 UTF-8")?;
        anyhow::ensure!(!path.chars().any(char::is_control), "自启动路径包含控制字符");
        // Desktop Entry 先解析值转义，再解析 Exec 参数；百分号还需避免字段代码展开。
        let mut quoted = String::from("\"");
        for ch in path.chars() {
            match ch {
                '\\' => quoted.push_str("\\\\\\\\"),
                '"' | '`' | '$' => {
                    quoted.push_str("\\\\");
                    quoted.push(ch);
                }
                '%' => quoted.push_str("%%"),
                _ => quoted.push(ch),
            }
        }
        quoted.push('"');
        Ok(quoted)
    }

    fn entry_enabled(path: &Path) -> bool {
        fs::read_to_string(path).is_ok_and(|text| {
            !text.lines().any(|line| matches!(line.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false"))
        })
    }

    pub(super) fn is_enabled() -> Result<bool> {
        let dir = config_dir()?;
        Ok(std::iter::once(ENTRY).chain(LEGACY_ENTRIES.iter().copied()).any(|name| entry_enabled(&dir.join(name))))
    }

    pub(super) fn set_enabled(enabled: bool) -> Result<()> {
        let dir = config_dir()?;
        if enabled {
            fs::create_dir_all(&dir)?;
            let exec = format!("{} --hidden", quote_exec(&launch_path()?)?);
            let text = include_str!("../../assets/desktop/autostart.desktop.in")
                .replace("@EXEC@", &exec).replace("@ICON@", "xiaomi-interconnect");
            fs::write(dir.join(ENTRY), text)?;
        }
        for name in LEGACY_ENTRIES.iter().copied().chain((!enabled).then_some(ENTRY)) {
            if let Err(error) = fs::remove_file(dir.join(name)) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn exec_quotes_spaces_and_field_codes() {
            assert_eq!(quote_exec(Path::new("/example/mock app%/client")).unwrap(), "\"/example/mock app%%/client\"");
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn launcher() -> Result<auto_launch::AutoLaunch> {
    let exe = std::env::current_exe()?;
    let path = exe.to_str().context("无效的自启动路径")?;
    let quoted = format!("\"{path}\"");
    auto_launch::AutoLaunchBuilder::new()
        .set_app_name("XiaomiInterconnect")
        .set_app_path(&quoted)
        .set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser)
        .set_args(&["--hidden"])
        .build().map_err(Into::into)
}

pub fn is_enabled() -> Result<bool> {
    #[cfg(target_os = "linux")]
    return linux::is_enabled();
    #[cfg(not(target_os = "linux"))]
    return launcher()?.is_enabled().map_err(Into::into);
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    return linux::set_enabled(enabled);
    #[cfg(not(target_os = "linux"))]
    {
        let launcher = launcher()?;
        if enabled {
            launcher.enable()?;
        } else {
            launcher.disable()?;
            anyhow::ensure!(!launcher.is_enabled()?, "仍存在系统级自启动项，请使用管理员权限清理旧版本设置");
        }
        Ok(())
    }
}
