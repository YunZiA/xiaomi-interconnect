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

#[cfg(target_os = "windows")]
mod windows {
    use super::*;

    fn launcher() -> Result<auto_launch::AutoLaunch> {
        let exe = std::env::current_exe()?;
        let path = exe.to_str().context("无效的自启动路径")?;
        let quoted = format!("\"{path}\"");
        auto_launch::AutoLaunchBuilder::new()
            .set_app_name("XiaomiInterconnect")
            .set_app_path(&quoted)
            .set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser)
            .set_args(&["--hidden"])
            .build()
            .map_err(Into::into)
    }

    pub(super) fn is_enabled() -> Result<bool> {
        launcher()?.is_enabled().map_err(Into::into)
    }

    pub(super) fn set_enabled(enabled: bool) -> Result<()> {
        let launcher = launcher()?;
        if enabled {
            launcher.enable()?;
        } else {
            launcher.disable()?;
            anyhow::ensure!(
                !launcher.is_enabled()?,
                "仍存在系统级自启动项，请使用管理员权限清理旧版本设置"
            );
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(any(target_os = "macos", unix)), allow(dead_code))]
mod macos {
    use super::*;
    use std::path::{Path, PathBuf};

    const LAUNCH_AGENT_LABEL: &str = "com.xiaomi.interconnect";
    const LAUNCH_AGENT_FILE: &str = "com.xiaomi.interconnect.plist";

    fn launch_agents_dir(home: Option<&Path>) -> Result<PathBuf> {
        let home = home
            .filter(|path| path.is_absolute())
            .context("无法定位 macOS 用户主目录以配置自启动")?;
        Ok(home.join("Library/LaunchAgents"))
    }

    /// 校验并返回无双引号包裹的可执行文件路径（LaunchAgent `ProgramArguments` 直接接收原始路径）。
    fn resolve_launch_executable(exe: &Path) -> Result<String> {
        anyhow::ensure!(exe.is_absolute(), "macOS 自启动可执行路径必须为绝对路径");
        let path = exe.to_str().context("自启动路径不是有效 UTF-8")?;
        anyhow::ensure!(!path.is_empty(), "自启动路径为空");
        anyhow::ensure!(
            !path.chars().any(char::is_control),
            "自启动路径包含控制字符"
        );
        Ok(path.to_owned())
    }

    fn xml_escape(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        for ch in input.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                _ => out.push(ch),
            }
        }
        out
    }

    fn render_launch_agent_plist(exe_path: &str, args: &[&str]) -> String {
        let mut program_args = String::new();
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(exe_path)));
        for arg in args {
            program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
        }
        format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
                "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n",
                "<dict>\n",
                "    <key>Label</key>\n",
                "    <string>{label}</string>\n",
                "    <key>ProgramArguments</key>\n",
                "    <array>\n",
                "{program_args}",
                "    </array>\n",
                "    <key>RunAtLoad</key>\n",
                "    <true/>\n",
                "    <key>KeepAlive</key>\n",
                "    <false/>\n",
                "</dict>\n",
                "</plist>\n"
            ),
            label = LAUNCH_AGENT_LABEL,
            program_args = program_args,
        )
    }

    fn is_enabled_in_dir(dir: &Path) -> bool {
        dir.join(LAUNCH_AGENT_FILE).is_file()
    }

    fn set_enabled_in_dir(dir: &Path, exe: &Path, enabled: bool) -> Result<()> {
        let plist_path = dir.join(LAUNCH_AGENT_FILE);
        if enabled {
            std::fs::create_dir_all(dir)?;
            let exe_path = resolve_launch_executable(exe)?;
            let content = render_launch_agent_plist(&exe_path, &["--hidden"]);
            std::fs::write(&plist_path, content)?;
        } else if let Err(error) = std::fs::remove_file(&plist_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error.into());
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn is_enabled() -> Result<bool> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dir = launch_agents_dir(home.as_deref())?;
        Ok(is_enabled_in_dir(&dir))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_enabled(enabled: bool) -> Result<()> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dir = launch_agents_dir(home.as_deref())?;
        let exe = std::env::current_exe()?;
        set_enabled_in_dir(&dir, &exe, enabled)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(unix)]
        #[test]
        fn resolve_launch_executable_preserves_unquoted_path_and_rejects_invalid() {
            let valid = Path::new("/Applications/Xiaomi Interconnect.app/Contents/MacOS/xiaomi_interconnect");
            let resolved = resolve_launch_executable(valid).unwrap();
            assert_eq!(
                resolved,
                "/Applications/Xiaomi Interconnect.app/Contents/MacOS/xiaomi_interconnect"
            );
            assert!(!resolved.starts_with('"'));
            assert!(!resolved.ends_with('"'));

            assert!(resolve_launch_executable(Path::new("relative/xiaomi_interconnect")).is_err());
            assert!(resolve_launch_executable(Path::new("/tmp/bad\nbin")).is_err());
        }

        #[test]
        fn launch_agent_plist_escapes_xml_and_includes_hidden_flag() {
            let plist = render_launch_agent_plist(
                "/Applications/Xiaomi & Friends.app/Contents/MacOS/xiaomi_interconnect",
                &["--hidden"],
            );
            assert!(plist.contains("<string>com.xiaomi.interconnect</string>"));
            assert!(plist.contains(
                "<string>/Applications/Xiaomi &amp; Friends.app/Contents/MacOS/xiaomi_interconnect</string>"
            ));
            assert!(plist.contains("<string>--hidden</string>"));
            assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        }

        #[cfg(unix)]
        #[test]
        fn launch_agent_enable_and_disable_roundtrip_in_temp_dir() {
            let temp = std::env::temp_dir()
                .join(format!("autostart-macos-test-{}", uuid::Uuid::new_v4()));
            let agents_dir = launch_agents_dir(Some(&temp)).unwrap();
            let fake_exe = Path::new("/example/XiaomiInterconnect.app/Contents/MacOS/xiaomi_interconnect");

            assert!(!is_enabled_in_dir(&agents_dir));
            set_enabled_in_dir(&agents_dir, fake_exe, true).unwrap();
            assert!(is_enabled_in_dir(&agents_dir));
            let content = std::fs::read_to_string(agents_dir.join(LAUNCH_AGENT_FILE)).unwrap();
            assert!(content.contains("--hidden"));
            assert!(content.contains("/example/XiaomiInterconnect.app/Contents/MacOS/xiaomi_interconnect"));

            set_enabled_in_dir(&agents_dir, fake_exe, false).unwrap();
            assert!(!is_enabled_in_dir(&agents_dir));
            // 重复关闭应幂等返回 Ok。
            set_enabled_in_dir(&agents_dir, fake_exe, false).unwrap();

            let _ = std::fs::remove_dir_all(&temp);
        }
    }
}

pub fn is_enabled() -> Result<bool> {
    #[cfg(target_os = "linux")]
    return linux::is_enabled();
    #[cfg(target_os = "windows")]
    return windows::is_enabled();
    #[cfg(target_os = "macos")]
    return macos::is_enabled();
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    anyhow::bail!("当前平台暂不支持开机自启动设置")
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    return linux::set_enabled(enabled);
    #[cfg(target_os = "windows")]
    return windows::set_enabled(enabled);
    #[cfg(target_os = "macos")]
    return macos::set_enabled(enabled);
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = enabled;
        anyhow::bail!("当前平台暂不支持开机自启动设置")
    }
}
