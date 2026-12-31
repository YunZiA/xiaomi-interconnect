//! 桌面界面持久化偏好（`ui_prefs.json`）与 Windows 图形兼容模式单源模块。
//!
//! 统一收口 `theme_mode` 与 `compat_render`（Windows 下禁用 DirectComposition）的原子读写，
//! 供 `main.rs` 早期单线程启动、`daemon` 托盘菜单与 `gpui_app::theme` 共享，避免双份镜像或互相覆盖。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::host::lock_policy::LatchMutex;

/// 界面偏好配置文件名（位于应用数据目录下）。
pub(crate) const UI_PREFS_FILE_NAME: &str = "ui_prefs.json";

/// 官方 `gpui_platform_windows` 读取的 DirectComposition 禁用开关环境变量名（`"1"` 或 `"true"` 生效）。
pub(crate) const GPUI_DISABLE_DIRECT_COMPOSITION_ENV: &str = "GPUI_DISABLE_DIRECT_COMPOSITION";

/// 进程内串行化读改写 `ui_prefs.json` 的互斥锁，防止并发更新丢失字段。
static UI_PREFS_LOCK: LatchMutex<()> = LatchMutex::new(());

/// 存储在 `<data_dir>/ui_prefs.json` 中的桌面界面偏好。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UiPrefs {
    /// 主题模式键值（`"system"` / `"light"` / `"dark"`）。
    #[serde(default)]
    pub(crate) theme_mode: String,
    /// Windows 图形兼容模式：启用时在 GPUI 初始化前设置 `GPUI_DISABLE_DIRECT_COMPOSITION=1`，
    /// 退回传统 HWND SwapChain 呈现路径以规避部分驱动或覆盖层工具下的 DirectComposition 异常。
    #[serde(default)]
    pub(crate) compat_render: bool,
}

/// 启动期解析 Windows 图形兼容模式环境变量的决策结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) enum CompatRenderDecision {
    /// 外部已显式设置 `GPUI_DISABLE_DIRECT_COMPOSITION`，保持原值不覆盖（含显式开启或关闭）。
    PreserveExistingEnv,
    /// 由命令行 `--compat-render` 或持久化偏好触发，应写入 `GPUI_DISABLE_DIRECT_COMPOSITION=1`。
    EnableViaEnv { from_cli: bool },
    /// 未启用兼容模式，保持默认 DirectComposition 呈现路径。
    DefaultDirectComposition,
}

/// 返回指定数据目录下 `ui_prefs.json` 的完整路径。
pub(crate) fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(UI_PREFS_FILE_NAME)
}

/// 读取 `<data_dir>/ui_prefs.json`；文件不存在或格式损坏时安全回退为默认值。
pub(crate) fn load(data_dir: &Path) -> UiPrefs {
    fs::read(path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UiPrefs>(&bytes).ok())
        .unwrap_or_default()
}

/// 原子化读改写 `<data_dir>/ui_prefs.json`，保留未修改字段不丢失。
pub(crate) fn update(
    data_dir: &Path,
    mutate: impl FnOnce(&mut UiPrefs),
) -> anyhow::Result<UiPrefs> {
    UI_PREFS_LOCK.with(|()| {
        let mut prefs = load(data_dir);
        mutate(&mut prefs);
        let payload = serde_json::to_vec_pretty(&prefs)?;
        crate::host::atomic_file::write(&path(data_dir), &payload)?;
        Ok(prefs)
    })
}

/// 仅更新 `theme_mode` 字段并原子落盘，完整保留 `compat_render` 等其他字段。
pub(crate) fn set_theme_mode_key(data_dir: &Path, key: &str) -> anyhow::Result<()> {
    update(data_dir, |prefs| {
        prefs.theme_mode = key.to_string();
    })?;
    Ok(())
}

/// 仅更新 `compat_render` 字段并原子落盘，完整保留 `theme_mode` 等其他字段。
pub(crate) fn set_compat_render(data_dir: &Path, enabled: bool) -> anyhow::Result<()> {
    update(data_dir, |prefs| {
        prefs.compat_render = enabled;
    })?;
    Ok(())
}

/// 根据命令行参数、持久化偏好与现有环境变量，决策是否需要写入 `GPUI_DISABLE_DIRECT_COMPOSITION=1`。
///
/// 优先级：`--compat-render` 命令行参数 > 外部显式环境变量 > `ui_prefs.json` 持久化开关 > 默认 DirectComposition。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn resolve_compat_render_decision(
    cli_compat: bool,
    pref_compat: bool,
    existing_env: Option<&str>,
) -> CompatRenderDecision {
    if cli_compat {
        return CompatRenderDecision::EnableViaEnv { from_cli: true };
    }
    if existing_env.is_some_and(|value| !value.trim().is_empty()) {
        return CompatRenderDecision::PreserveExistingEnv;
    }
    if pref_compat {
        return CompatRenderDecision::EnableViaEnv { from_cli: false };
    }
    CompatRenderDecision::DefaultDirectComposition
}

/// 在 Windows GPUI 子进程（`--ui` / `--mishare-confirm`）最早期单线程阶段应用图形兼容模式环境变量。
///
/// 严禁在后台守护进程或已派生多线程后调用，避免跨线程修改环境变量，并保证关闭托盘开关后重启 `--ui`
/// 不会从守护进程继承过期的 `GPUI_DISABLE_DIRECT_COMPOSITION=1`。
#[cfg(target_os = "windows")]
pub(crate) fn apply_windows_compat_render_env(
    cli_compat: bool,
    data_dir: &Path,
) -> CompatRenderDecision {
    let existing_env = std::env::var(GPUI_DISABLE_DIRECT_COMPOSITION_ENV).ok();
    let pref_compat = if cli_compat {
        false
    } else {
        load(data_dir).compat_render
    };
    let decision = resolve_compat_render_decision(cli_compat, pref_compat, existing_env.as_deref());
    if matches!(decision, CompatRenderDecision::EnableViaEnv { .. }) {
        std::env::set_var(GPUI_DISABLE_DIRECT_COMPOSITION_ENV, "1");
    }
    decision
}

/// 查询当前进程环境变量是否已禁用 DirectComposition（与上游 `gpui_platform_windows` 判定一致）。
pub(crate) fn is_direct_composition_disabled_in_env() -> bool {
    std::env::var(GPUI_DISABLE_DIRECT_COMPOSITION_ENV)
        .is_ok_and(|value| value == "true" || value == "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("xi-ui-prefs-{tag}-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn ui_prefs_roundtrip_and_non_clobbering_updates() {
        let dir = temp_dir("roundtrip");
        assert_eq!(load(&dir), UiPrefs::default());

        set_theme_mode_key(&dir, "dark").expect("写入主题模式");
        assert_eq!(
            load(&dir),
            UiPrefs {
                theme_mode: "dark".to_string(),
                compat_render: false,
            }
        );

        // 更新兼容模式开关不得覆盖已保存的主题模式。
        set_compat_render(&dir, true).expect("开启兼容模式");
        assert_eq!(
            load(&dir),
            UiPrefs {
                theme_mode: "dark".to_string(),
                compat_render: true,
            }
        );

        // 再次更新主题模式不得覆盖已保存的兼容模式开关。
        set_theme_mode_key(&dir, "light").expect("切换浅色主题");
        assert_eq!(
            load(&dir),
            UiPrefs {
                theme_mode: "light".to_string(),
                compat_render: true,
            }
        );

        set_compat_render(&dir, false).expect("关闭兼容模式");
        assert_eq!(
            load(&dir),
            UiPrefs {
                theme_mode: "light".to_string(),
                compat_render: false,
            }
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_prefs_falls_back_to_default_on_corrupted_file() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).expect("创建测试目录");
        fs::write(path(&dir), b"{not-valid-json").expect("写入损坏文件");
        assert_eq!(load(&dir), UiPrefs::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_compat_render_decision_covers_all_precedence_cases() {
        assert_eq!(
            resolve_compat_render_decision(true, false, None),
            CompatRenderDecision::EnableViaEnv { from_cli: true }
        );
        assert_eq!(
            resolve_compat_render_decision(true, false, Some("0")),
            CompatRenderDecision::EnableViaEnv { from_cli: true }
        );
        assert_eq!(
            resolve_compat_render_decision(false, true, None),
            CompatRenderDecision::EnableViaEnv { from_cli: false }
        );
        assert_eq!(
            resolve_compat_render_decision(false, true, Some("")),
            CompatRenderDecision::EnableViaEnv { from_cli: false }
        );
        assert_eq!(
            resolve_compat_render_decision(false, true, Some("0")),
            CompatRenderDecision::PreserveExistingEnv
        );
        assert_eq!(
            resolve_compat_render_decision(false, false, Some("1")),
            CompatRenderDecision::PreserveExistingEnv
        );
        assert_eq!(
            resolve_compat_render_decision(false, false, None),
            CompatRenderDecision::DefaultDirectComposition
        );
    }
}
