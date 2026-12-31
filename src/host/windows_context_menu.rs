//! Windows 资源管理器右键互传菜单（HKCU 经典右键）与「发送到（SendTo）」快捷方式管理。
//!
//! 本模块是上述两项系统集成的唯一事实源与唯一封装出口：
//! - 经典右键开关以 `HKCU\Software\Classes\*\shell\XiaomiInterconnectMiShare` 是否存在有效
//!   `command` 为准；
//! - `SendTo` 开关以用户 `SendTo` 目录中是否存在本应用托管 `.lnk` 为准；
//! - 不在 `config.json` 中维护平行布尔镜像，避免外部删除或路径移动后发生状态漂移。

use std::path::Path;

use anyhow::Result;

/// HKCU 经典文件右键菜单主键（免管理员权限）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const CONTEXT_MENU_SUBKEY: &str =
    r"Software\Classes\*\shell\XiaomiInterconnectMiShare";
/// HKCU 经典文件右键菜单命令子键。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const CONTEXT_MENU_COMMAND_SUBKEY: &str =
    r"Software\Classes\*\shell\XiaomiInterconnectMiShare\command";
/// 右键与 `SendTo` 唤起主程序时使用的统一参数前缀（`--` 防止文件名与选项标志冲突）。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) const MISHARE_SEND_ARGS: &str = "--mishare-send --";
/// 静态 `command` 动词的多选模式：必须为 `Document`，不可设为需要 COM `DropTarget` 的 `Player`。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) const MULTI_SELECT_MODEL: &str = "Document";
/// 本应用在 Windows `SendTo` 目录中托管的全部语言快捷方式文件名（用于切换语言与卸载时清理）。
#[cfg_attr(not(any(target_os = "windows", test)), allow(unused_imports))]
pub(crate) use crate::i18n::host::ALL_WINDOWS_SENDTO_SHORTCUT_FILES as ALL_SENDTO_SHORTCUT_FILES;

/// 经典右键菜单在注册表中的期望字段集合。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContextMenuRegistrySpec {
    label: String,
    icon: String,
    multi_select_model: &'static str,
    command: String,
}

/// 从注册表读出的现有经典右键菜单字段。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ExistingRegistryValues {
    label: Option<String>,
    icon: Option<String>,
    multi_select_model: Option<String>,
    command: Option<String>,
}

/// 剥离 Windows 扩展路径前缀（`\\?\` / `\\?\UNC\`）并校验路径不含控制字符或双引号。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn normalize_windows_exe_path(exe: &Path) -> Result<String> {
    let raw = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("可执行文件路径不是有效 UTF-8"))?;
    let stripped = if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    let trimmed = stripped.trim();
    anyhow::ensure!(!trimmed.is_empty(), "可执行文件路径为空");
    anyhow::ensure!(
        !trimmed.chars().any(char::is_control),
        "可执行文件路径包含控制字符"
    );
    anyhow::ensure!(
        !trimmed.contains('"'),
        "可执行文件路径包含双引号，无法安全写入命令行"
    );
    Ok(trimmed.to_owned())
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn format_context_menu_command(exe_path: &str) -> String {
    format!("\"{exe_path}\" {MISHARE_SEND_ARGS} \"%1\"")
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn format_context_menu_icon(exe_path: &str) -> String {
    format!("\"{exe_path}\",0")
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn build_context_menu_spec(exe_path: &str, label: &str) -> ContextMenuRegistrySpec {
    ContextMenuRegistrySpec {
        label: label.to_owned(),
        icon: format_context_menu_icon(exe_path),
        multi_select_model: MULTI_SELECT_MODEL,
        command: format_context_menu_command(exe_path),
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn needs_registry_sync(
    existing: &ExistingRegistryValues,
    desired: &ContextMenuRegistrySpec,
) -> bool {
    existing.label.as_deref() != Some(desired.label.as_str())
        || existing.icon.as_deref() != Some(desired.icon.as_str())
        || existing.multi_select_model.as_deref() != Some(desired.multi_select_model)
        || existing.command.as_deref() != Some(desired.command.as_str())
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn current_sendto_shortcut_file() -> &'static str {
    crate::i18n::host::windows_sendto_shortcut_file()
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn stale_sendto_shortcut_files(active: &str) -> impl Iterator<Item = &'static str> + '_ {
    ALL_SENDTO_SHORTCUT_FILES
        .iter()
        .copied()
        .filter(move |name| *name != active)
}

/// 规范化后按 Windows 路径语义（斜杠与 ASCII 大小写不敏感）比较两条路径是否一致。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn paths_equal_windows(a: &str, b: &str) -> bool {
    fn canonical_key(raw: &str) -> String {
        let unified = raw.trim().replace('/', "\\");
        let stripped = if let Some(rest) = unified
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| unified.strip_prefix(r"\\?\unc\"))
        {
            format!(r"\\{rest}")
        } else if let Some(rest) = unified.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            unified
        };
        stripped.trim_end_matches('\\').to_ascii_lowercase()
    }
    canonical_key(a) == canonical_key(b)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn sendto_needs_sync(
    existing_target: Option<&str>,
    existing_args: Option<&str>,
    existing_file: Option<&str>,
    desired_target: &str,
    desired_file: &str,
) -> bool {
    if existing_file != Some(desired_file) {
        return true;
    }
    let Some(target) = existing_target else {
        return true;
    };
    if !paths_equal_windows(target, desired_target) {
        return true;
    }
    existing_args.map(str::trim) != Some(MISHARE_SEND_ARGS)
}

/// 查询当前是否已注册 Windows HKCU 经典文件右键互传菜单。
pub fn is_context_menu_enabled() -> Result<bool> {
    #[cfg(target_os = "windows")]
    {
        imp::is_context_menu_enabled()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(false)
    }
}

/// 开启或关闭 Windows HKCU 经典文件右键互传菜单。
pub fn set_context_menu_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        imp::set_context_menu_enabled(enabled)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        anyhow::bail!("仅 Windows 支持资源管理器右键互传菜单设置")
    }
}

/// 查询当前是否已在 Windows「发送到（SendTo）」目录注册小米互传快捷方式。
pub fn is_sendto_enabled() -> Result<bool> {
    #[cfg(target_os = "windows")]
    {
        imp::is_sendto_enabled()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(false)
    }
}

/// 开启或关闭 Windows「发送到（SendTo）」快捷方式。
pub fn set_sendto_enabled(enabled: bool) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        imp::set_sendto_enabled(enabled)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        anyhow::bail!("仅 Windows 支持「发送到」菜单设置")
    }
}

/// 若右键菜单或 `SendTo` 快捷方式已启用，按当前可执行文件路径与界面语言自动校正。
///
/// 未启用的项目保持关闭，不会替用户擅自注册。
pub fn sync_if_enabled() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        imp::sync_if_enabled()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::path::{Path, PathBuf};

    use anyhow::Context;
    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
        RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_SendTo, IShellLinkW, KF_FLAG_DEFAULT, SHCNE_ASSOCCHANGED, SHCNF_IDLIST,
        SHChangeNotify, SHGetKnownFolderPath, ShellLink,
    };
    use windows::core::{HSTRING, Interface, PCWSTR, PWSTR};

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `RegOpenKeyExW` 或 `RegCreateKeyExW` 成功返回并由本守卫独占，此处仅关闭一次。
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    struct CoTaskMemGuard(PWSTR);

    impl Drop for CoTaskMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 `SHGetKnownFolderPath` 经 COM 任务分配器分配，此处仅释放一次。
                unsafe {
                    CoTaskMemFree(Some(self.0.0 as *const std::ffi::c_void));
                }
            }
        }
    }

    struct CoUninitGuard;

    impl Drop for CoUninitGuard {
        fn drop(&mut self) {
            // SAFETY: 仅在当前线程成功调用 `CoInitializeEx` 返回 `S_OK` 或 `S_FALSE` 时构造本守卫，退出作用域配对释放。
            unsafe {
                CoUninitialize();
            }
        }
    }

    fn to_wide_nul(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn utf16_slice_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn current_exe_normalized() -> Result<String> {
        let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
        normalize_windows_exe_path(&exe)
    }

    fn open_reg_key_read(subkey: &str) -> Result<Option<RegKeyGuard>> {
        let wide = to_wide_nul(subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `wide` 为以 NUL 结尾的有效 UTF-16 切片，`&mut hkey` 为有效输出指针；成功返回的句柄交由 `RegKeyGuard` 托管关闭。
        let err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        err.ok().with_context(|| format!("打开注册表键失败: {subkey}"))?;
        Ok(Some(RegKeyGuard(hkey)))
    }

    fn create_reg_key_write(subkey: &str) -> Result<RegKeyGuard> {
        let wide = to_wide_nul(subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `wide` 为以 NUL 结尾的有效 UTF-16 切片，`&mut hkey` 为有效输出指针；成功返回的句柄交由 `RegKeyGuard` 托管关闭。
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .ok()
            .with_context(|| format!("创建注册表键失败: {subkey}"))?;
        }
        Ok(RegKeyGuard(hkey))
    }

    fn set_reg_sz(key: HKEY, name: &str, value: &str) -> Result<()> {
        let wide_name = to_wide_nul(name);
        let wide_value = to_wide_nul(value);
        // SAFETY: `wide_value` 为已初始化的 `Vec<u16>`，按字节视图切片满足 `u8` 对齐与长度边界要求。
        let bytes = unsafe {
            std::slice::from_raw_parts(
                wide_value.as_ptr() as *const u8,
                wide_value.len() * std::mem::size_of::<u16>(),
            )
        };
        // SAFETY: `key` 为有效已打开注册表句柄，`wide_name` 与 `bytes` 在同步调用期间保持存活。
        unsafe {
            RegSetValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
            .ok()
            .with_context(|| format!("写入注册表值失败: {name}"))?;
        }
        Ok(())
    }

    fn query_reg_sz(key: HKEY, name: &str) -> Result<Option<String>> {
        let wide_name = to_wide_nul(name);
        let mut value_type = REG_VALUE_TYPE(0);
        let mut byte_len = 0u32;
        // SAFETY: `key` 为有效句柄，`wide_name` 为以 NUL 结尾的 UTF-16 切片，首次查询仅传入空数据指针获取所需字节数。
        let err = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut byte_len),
            )
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        err.ok().with_context(|| format!("查询注册表值长度失败: {name}"))?;
        if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
            return Ok(None);
        }
        if byte_len == 0 {
            return Ok(Some(String::new()));
        }
        let mut buf = vec![0u8; byte_len as usize];
        // SAFETY: `buf` 已按上一步返回的 `byte_len` 分配足够空间，同步调用期间独占有效。
        unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buf.as_mut_ptr()),
                Some(&mut byte_len),
            )
            .ok()
            .with_context(|| format!("读取注册表值失败: {name}"))?;
        }
        let valid_len = (byte_len as usize).min(buf.len());
        let units: Vec<u16> = buf[..valid_len]
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        Ok(Some(utf16_slice_to_string(&units)))
    }

    fn read_existing_registry_values() -> Result<Option<ExistingRegistryValues>> {
        let Some(root_key) = open_reg_key_read(CONTEXT_MENU_SUBKEY)? else {
            return Ok(None);
        };
        let command_key = open_reg_key_read(CONTEXT_MENU_COMMAND_SUBKEY)?;
        let command = match command_key {
            Some(ref key) => query_reg_sz(key.0, "")?,
            None => None,
        };
        Ok(Some(ExistingRegistryValues {
            label: query_reg_sz(root_key.0, "")?,
            icon: query_reg_sz(root_key.0, "Icon")?,
            multi_select_model: query_reg_sz(root_key.0, "MultiSelectModel")?,
            command,
        }))
    }

    fn notify_shell_assoc_changed() {
        // SAFETY: `SHChangeNotify` 通知系统刷新外壳关联缓存，空指针参数为 Win32 文档规定用于 `SHCNE_ASSOCCHANGED` 的标准调用。
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
    }

    fn write_context_menu_spec(spec: &ContextMenuRegistrySpec) -> Result<()> {
        let root_key = create_reg_key_write(CONTEXT_MENU_SUBKEY)?;
        set_reg_sz(root_key.0, "", &spec.label)?;
        set_reg_sz(root_key.0, "Icon", &spec.icon)?;
        set_reg_sz(root_key.0, "MultiSelectModel", spec.multi_select_model)?;
        drop(root_key);

        let command_key = create_reg_key_write(CONTEXT_MENU_COMMAND_SUBKEY)?;
        set_reg_sz(command_key.0, "", &spec.command)?;
        drop(command_key);

        notify_shell_assoc_changed();
        Ok(())
    }

    pub(super) fn is_context_menu_enabled() -> Result<bool> {
        let Some(command_key) = open_reg_key_read(CONTEXT_MENU_COMMAND_SUBKEY)? else {
            return Ok(false);
        };
        let command = query_reg_sz(command_key.0, "")?;
        Ok(command.is_some_and(|val| !val.trim().is_empty()))
    }

    pub(super) fn set_context_menu_enabled(enabled: bool) -> Result<()> {
        if enabled {
            let exe = current_exe_normalized()?;
            let spec = build_context_menu_spec(&exe, crate::i18n::host::windows_context_menu_label());
            write_context_menu_spec(&spec)?;
            return Ok(());
        }

        let wide = to_wide_nul(CONTEXT_MENU_SUBKEY);
        // SAFETY: `wide` 为以 NUL 结尾的有效 UTF-16 切片，`RegDeleteTreeW` 递归删除当前用户配置下的指定子树。
        let err = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr())) };
        if err != ERROR_SUCCESS && err != ERROR_FILE_NOT_FOUND {
            err.ok().context("删除 Windows 右键互传菜单注册表项失败")?;
        }
        notify_shell_assoc_changed();
        Ok(())
    }

    /// 在 STA COM 套间下执行回调；若当前线程已初始化为 MTA，则自动切换至独立短线程执行。
    fn with_sta_com<T, F>(f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        // SAFETY: 在当前线程初始化单线程套间（STA），返回值按 Win32 COM 规范分类处理。
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            let _guard = CoUninitGuard;
            return f();
        }
        if hr == RPC_E_CHANGED_MODE {
            return std::thread::Builder::new()
                .name("xi-win-sendto-sta".into())
                .spawn(move || {
                    // SAFETY: 全新托管线程尚未初始化 COM，此处以 STA 初始化并在退出作用域时配对释放。
                    let thread_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                    thread_hr.ok().context("在独立线程初始化 Windows COM STA 失败")?;
                    let _guard = CoUninitGuard;
                    f()
                })
                .context("创建 COM STA 辅助线程失败")?
                .join()
                .map_err(|_| anyhow::anyhow!("COM STA 辅助线程异常退出"))?;
        }
        hr.ok().context("初始化 Windows COM STA 失败")?;
        unreachable!("成功 HRESULT 已在上方分支处理")
    }

    fn sendto_dir() -> Result<PathBuf> {
        // SAFETY: `FOLDERID_SendTo` 为静态有效已知文件夹 GUID，返回指针由 `CoTaskMemGuard` 在作用域结束时释放。
        let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_SendTo, KF_FLAG_DEFAULT, None) }
            .context("无法定位 Windows SendTo 目录")?;
        let _guard = CoTaskMemGuard(raw);
        // SAFETY: `SHGetKnownFolderPath` 成功返回以 NUL 结尾的有效 UTF-16 指针，在 `_guard` 释放前可读。
        let path_str = unsafe { raw.to_string() }.context("解析 SendTo 目录路径失败")?;
        Ok(PathBuf::from(path_str))
    }

    fn create_shortcut_file(lnk_path: PathBuf, exe_path: String, description: String) -> Result<()> {
        with_sta_com(move || {
            // SAFETY: 当前线程处于已初始化的 COM STA，`ShellLink` 为系统内置 CLSID。
            let link: IShellLinkW = unsafe {
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                    .context("创建 IShellLinkW COM 实例失败")?
            };
            let exe_h = HSTRING::from(&exe_path);
            let args_h = HSTRING::from(MISHARE_SEND_ARGS);
            let desc_h = HSTRING::from(&description);
            let work_dir_h = Path::new(&exe_path)
                .parent()
                .and_then(|parent| parent.to_str())
                .map(HSTRING::from);

            // SAFETY: `link` 为有效 COM 接口指针，所有 `HSTRING` 在同步调用期间保持存活。
            unsafe {
                link.SetPath(&exe_h).context("设置快捷方式目标路径失败")?;
                link.SetArguments(&args_h)
                    .context("设置快捷方式参数失败")?;
                link.SetDescription(&desc_h)
                    .context("设置快捷方式描述失败")?;
                link.SetIconLocation(&exe_h, 0)
                    .context("设置快捷方式图标失败")?;
                if let Some(ref work_dir) = work_dir_h {
                    link.SetWorkingDirectory(work_dir)
                        .context("设置快捷方式工作目录失败")?;
                }
            }

            let persist: IPersistFile = link
                .cast()
                .context("将 IShellLinkW 转换为 IPersistFile 失败")?;
            let save_h = HSTRING::from(lnk_path.as_os_str());
            // SAFETY: `persist` 为有效 COM 接口，`save_h` 为以 NUL 结尾的有效路径字符串。
            unsafe {
                persist
                    .Save(&save_h, true)
                    .with_context(|| format!("保存 SendTo 快捷方式失败: {}", lnk_path.display()))?;
            }
            Ok(())
        })
    }

    fn read_shortcut_target_and_args(lnk_path: PathBuf) -> Result<(String, String)> {
        with_sta_com(move || {
            // SAFETY: 当前线程处于已初始化的 COM STA，`ShellLink` 为系统内置 CLSID。
            let link: IShellLinkW = unsafe {
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                    .context("创建 IShellLinkW COM 实例失败")?
            };
            let persist: IPersistFile = link
                .cast()
                .context("将 IShellLinkW 转换为 IPersistFile 失败")?;
            let load_h = HSTRING::from(lnk_path.as_os_str());
            let mut path_buf = vec![0u16; 4096];
            let mut args_buf = vec![0u16; 2048];
            // SAFETY: `persist` 与 `link` 为有效 COM 接口，`path_buf`/`args_buf` 为可写 UTF-16 缓冲区，空 `pfd` 指针符合 Win32 文档要求。
            unsafe {
                persist
                    .Load(&load_h, STGM_READ)
                    .with_context(|| format!("加载 SendTo 快捷方式失败: {}", lnk_path.display()))?;
                link.GetPath(&mut path_buf, std::ptr::null_mut(), 0)
                    .context("读取快捷方式目标路径失败")?;
                link.GetArguments(&mut args_buf)
                    .context("读取快捷方式参数失败")?;
            }
            Ok((
                utf16_slice_to_string(&path_buf),
                utf16_slice_to_string(&args_buf),
            ))
        })
    }

    fn remove_file_if_exists(path: &Path) -> Result<()> {
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err).with_context(|| format!("删除快捷方式失败: {}", path.display()));
            }
        }
        Ok(())
    }

    fn find_existing_sendto_shortcut(dir: &Path) -> Option<&'static str> {
        let active = current_sendto_shortcut_file();
        if dir.join(active).is_file() {
            return Some(active);
        }
        ALL_SENDTO_SHORTCUT_FILES
            .iter()
            .copied()
            .find(|name| dir.join(name).is_file())
    }

    pub(super) fn is_sendto_enabled() -> Result<bool> {
        let dir = sendto_dir()?;
        Ok(find_existing_sendto_shortcut(&dir).is_some())
    }

    pub(super) fn set_sendto_enabled(enabled: bool) -> Result<()> {
        let dir = sendto_dir()?;
        if enabled {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("创建 SendTo 目录失败: {}", dir.display()))?;
            let exe = current_exe_normalized()?;
            let active = current_sendto_shortcut_file();
            let lnk_path = dir.join(active);
            let desc = crate::i18n::host::windows_context_menu_label().to_owned();
            create_shortcut_file(lnk_path, exe, desc)?;
            for stale in stale_sendto_shortcut_files(active) {
                remove_file_if_exists(&dir.join(stale))?;
            }
            return Ok(());
        }

        for name in ALL_SENDTO_SHORTCUT_FILES {
            remove_file_if_exists(&dir.join(name))?;
        }
        Ok(())
    }

    pub(super) fn sync_if_enabled() -> Result<()> {
        let exe = current_exe_normalized()?;

        if let Some(existing) = read_existing_registry_values()? {
            if existing
                .command
                .as_deref()
                .is_some_and(|cmd| !cmd.trim().is_empty())
            {
                let desired =
                    build_context_menu_spec(&exe, crate::i18n::host::windows_context_menu_label());
                if needs_registry_sync(&existing, &desired) {
                    write_context_menu_spec(&desired)?;
                }
            }
        }

        let dir = sendto_dir()?;
        if let Some(existing_file) = find_existing_sendto_shortcut(&dir) {
            let desired_file = current_sendto_shortcut_file();
            let existing_pair = read_shortcut_target_and_args(dir.join(existing_file)).ok();
            let (existing_target, existing_args) = match existing_pair.as_ref() {
                Some((target, args)) => (Some(target.as_str()), Some(args.as_str())),
                None => (None, None),
            };
            let has_stale_duplicates = stale_sendto_shortcut_files(desired_file)
                .any(|stale| dir.join(stale).is_file());
            if has_stale_duplicates
                || sendto_needs_sync(
                    existing_target,
                    existing_args,
                    Some(existing_file),
                    &exe,
                    desired_file,
                )
            {
                set_sendto_enabled(true)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_windows_exe_path_strips_extended_prefixes_and_rejects_unsafe_chars() {
        assert_eq!(
            normalize_windows_exe_path(Path::new(r"\\?\C:\Tools\Xiaomi\xiaomi_interconnect.exe"))
                .unwrap(),
            r"C:\Tools\Xiaomi\xiaomi_interconnect.exe"
        );
        assert_eq!(
            normalize_windows_exe_path(Path::new(
                r"\\?\UNC\fileserver\share\xiaomi_interconnect.exe"
            ))
            .unwrap(),
            r"\\fileserver\share\xiaomi_interconnect.exe"
        );
        assert!(normalize_windows_exe_path(Path::new("")).is_err());
        assert!(normalize_windows_exe_path(Path::new("C:\\bad\npath\\app.exe")).is_err());
        assert!(normalize_windows_exe_path(Path::new(r#"C:\bad"quote\app.exe"#)).is_err());
    }

    #[test]
    fn context_menu_spec_formats_command_icon_and_detects_drift() {
        let exe = r"C:\Apps\Xiaomi Interconnect\xiaomi_interconnect.exe";
        let spec = build_context_menu_spec(exe, "使用小米互传发送");
        assert_eq!(
            spec.command,
            r#""C:\Apps\Xiaomi Interconnect\xiaomi_interconnect.exe" --mishare-send -- "%1""#
        );
        assert_eq!(
            spec.icon,
            r#""C:\Apps\Xiaomi Interconnect\xiaomi_interconnect.exe",0"#
        );
        assert_eq!(spec.multi_select_model, "Document");

        let exact = ExistingRegistryValues {
            label: Some(spec.label.clone()),
            icon: Some(spec.icon.clone()),
            multi_select_model: Some("Document".to_owned()),
            command: Some(spec.command.clone()),
        };
        assert!(!needs_registry_sync(&exact, &spec));

        // 移动目录、切换语言或缺失 MultiSelectModel 均应触发自校正。
        let moved = ExistingRegistryValues {
            command: Some(r#""D:\Old\xiaomi_interconnect.exe" --mishare-send -- "%1""#.to_owned()),
            ..exact.clone()
        };
        assert!(needs_registry_sync(&moved, &spec));

        let lang_changed = ExistingRegistryValues {
            label: Some("Send with Xiaomi MiShare".to_owned()),
            ..exact.clone()
        };
        assert!(needs_registry_sync(&lang_changed, &spec));

        let missing_model = ExistingRegistryValues {
            multi_select_model: None,
            ..exact
        };
        assert!(needs_registry_sync(&missing_model, &spec));
    }

    #[test]
    fn sendto_sync_detects_path_case_language_and_stale_shortcut_cleanup() {
        let desired_exe = r"C:\Users\Demo\Apps\xiaomi_interconnect.exe";
        assert!(!sendto_needs_sync(
            Some(r"\\?\c:/users/demo/apps/xiaomi_interconnect.exe"),
            Some("--mishare-send --"),
            Some("小米互传.lnk"),
            desired_exe,
            "小米互传.lnk",
        ));
        // 目录变化
        assert!(sendto_needs_sync(
            Some(r"D:\Old\xiaomi_interconnect.exe"),
            Some("--mishare-send --"),
            Some("小米互传.lnk"),
            desired_exe,
            "小米互传.lnk",
        ));
        // 参数缺失或变化
        assert!(sendto_needs_sync(
            Some(desired_exe),
            Some(""),
            Some("小米互传.lnk"),
            desired_exe,
            "小米互传.lnk",
        ));
        // 语言切换后文件名变化
        assert!(sendto_needs_sync(
            Some(desired_exe),
            Some("--mishare-send --"),
            Some("小米互传.lnk"),
            desired_exe,
            "Xiaomi MiShare.lnk",
        ));

        let stale_zh: Vec<&str> = stale_sendto_shortcut_files("小米互传.lnk").collect();
        assert_eq!(stale_zh, vec!["Xiaomi MiShare.lnk"]);
        let stale_en: Vec<&str> = stale_sendto_shortcut_files("Xiaomi MiShare.lnk").collect();
        assert_eq!(stale_en, vec!["小米互传.lnk"]);
        assert_eq!(
            current_sendto_shortcut_file(),
            crate::i18n::host::windows_sendto_shortcut_file()
        );
        assert!(ALL_SENDTO_SHORTCUT_FILES.contains(&current_sendto_shortcut_file()));
        assert!(!crate::i18n::host::windows_context_menu_label().is_empty());
    }
}
