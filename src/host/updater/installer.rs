//! 全平台安装形态探测、更新包匹配、原地原子替换与重启拉起逻辑。

#[cfg(any(target_os = "linux", test))]
mod linux;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::fetch::classify_asset_name;
use super::{ApplyAction, InstallCapability, StagedUpdateMeta, UpdateAssetSpec};

/// 当前运行进程所处的安装形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformInstallMode {
    /// macOS 可写 `.app` Bundle（如 `/Applications/XiaomiInterconnect.app`），拉 `.zip` 原地替换重启。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacOsAppBundle { bundle_dir: PathBuf },
    /// macOS 只读卷 / AppTranslocation / 无写权限，拉 `.dmg` 交由系统打开。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacOsManualDmg,
    /// Windows 可写便携目录，拉 `.zip` 提取 `.exe` 同卷改名替换并重启。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WindowsPortableExe { exe_path: PathBuf },
    /// Windows 只读目录（如 `C:\Program Files`），拉 `.zip` 打开所在目录。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WindowsManualZip,
    /// Linux 可写 AppImage，拉 `.AppImage` 原地原子覆盖并重启。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LinuxAppImage { appimage_path: PathBuf },
    /// Linux 用户态目录（如 `~/.local/opt/xiaomi-interconnect`），拉 `.tar.gz` 原子交换并重启。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LinuxUserTarball { install_dir: PathBuf },
    /// Linux 旧版系统安装没有格式标记，沿用 DEB 更新。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LinuxSystemDeb,
    /// RPM 与 DEB 安装路径相同，按安装目录中的 RPM 标记区分。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LinuxSystemRpm,
}

impl PlatformInstallMode {
    /// 返回是否支持应用内自动替换并重启。
    pub fn capability(&self) -> InstallCapability {
        match self {
            Self::MacOsAppBundle { .. }
            | Self::WindowsPortableExe { .. }
            | Self::LinuxAppImage { .. }
            | Self::LinuxUserTarball { .. } => InstallCapability::InAppRestart,
            Self::MacOsManualDmg
            | Self::WindowsManualZip
            | Self::LinuxSystemDeb
            | Self::LinuxSystemRpm => InstallCapability::OpenDownloadedPackage,
        }
    }

    /// 原地更新必须匹配安装器实际读取的格式，不能仅凭平台相同回退到其他包。
    fn compatible_kinds(&self) -> &'static [&'static str] {
        match self {
            Self::MacOsAppBundle { .. }
            | Self::WindowsPortableExe { .. }
            | Self::WindowsManualZip => &["zip"],
            Self::MacOsManualDmg => &["dmg", "zip"],
            Self::LinuxAppImage { .. } => &["appimage"],
            Self::LinuxUserTarball { .. } => &["tar.gz"],
            Self::LinuxSystemDeb => &["deb"],
            Self::LinuxSystemRpm => &["rpm"],
        }
    }

    /// 暂存元数据不含独立的平台和格式字段，按与发布清单相同的文件名规则校验。
    pub(crate) fn accepts_asset(&self, platform: &str, name: &str) -> bool {
        classify_asset_name(name).is_some_and(|(target, kind)| {
            target == platform && self.compatible_kinds().contains(&kind)
        })
    }

    /// 清单声明与文件名必须一致。没有兼容格式时由设置页引导用户手动安装。
    pub(crate) fn select_best_asset<'a>(
        &self,
        platform: &str,
        assets: &'a [UpdateAssetSpec],
    ) -> Option<&'a UpdateAssetSpec> {
        self.compatible_kinds().iter().find_map(|&kind| {
            assets.iter().find(|asset| {
                asset.platform == platform
                    && asset.kind == kind
                    && classify_asset_name(&asset.name) == Some((platform, kind))
            })
        })
    }

    /// 只为格式匹配且路径能安全复制到终端的系统包提供安装命令。
    pub fn install_command_hint(&self, staged_path: &Path) -> Option<String> {
        let command = match (self, staged_path.extension()?.to_str()?) {
            (Self::LinuxSystemDeb, "deb") => "sudo dpkg -i",
            (Self::LinuxSystemRpm, "rpm") => "sudo dnf install",
            _ => return None,
        };
        let path = staged_path.to_str()?;
        if path.chars().any(char::is_control) {
            return None;
        }
        // 暂存目录可由用户指定。单引号内的路径不展开变量或命令替换。
        Some(format!("{command} '{}'", path.replace('\'', "'\\''")))
    }
}

/// 返回与 `update-manifest.json` 对齐的当前编译平台标识。
pub const fn detect_platform_target() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(target_os = "windows")]
    {
        "windows-x64"
    }
    #[cfg(target_os = "linux")]
    {
        if cfg!(target_arch = "x86_64") {
            "linux-amd64"
        } else if cfg!(target_arch = "aarch64") {
            "linux-arm64"
        } else if cfg!(target_arch = "loongarch64") {
            "linux-loong64"
        } else if cfg!(target_arch = "riscv64") {
            "linux-riscv64"
        } else {
            "unknown"
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        "unknown"
    }
}

/// 测试目录是否对当前进程可写（创建并立即删除探针文件，兼容 Windows ACL 与 Unix 权限）。
fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".xi-write-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 探测当前进程的安装形态。
pub fn detect_install_mode() -> PlatformInstallMode {
    let current_exe = std::env::current_exe().ok();

    #[cfg(target_os = "macos")]
    {
        if let Some(exe) = current_exe {
            if let Some(bundle_dir) = find_macos_app_bundle(&exe) {
                let raw = bundle_dir.to_string_lossy();
                let is_readonly_mount =
                    raw.starts_with("/Volumes/") || raw.contains("/AppTranslocation/");
                if !is_readonly_mount
                    && bundle_dir.parent().is_some_and(is_dir_writable)
                    && is_dir_writable(&bundle_dir)
                {
                    return PlatformInstallMode::MacOsAppBundle { bundle_dir };
                }
            }
        }
        PlatformInstallMode::MacOsManualDmg
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(exe) = current_exe {
            if exe.parent().is_some_and(is_dir_writable) {
                return PlatformInstallMode::WindowsPortableExe { exe_path: exe };
            }
        }
        PlatformInstallMode::WindowsManualZip
    }

    #[cfg(target_os = "linux")]
    {
        linux::detect_install_mode(
            current_exe.as_deref(),
            std::env::var_os("APPIMAGE").map(PathBuf::from),
        )
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = current_exe;
        PlatformInstallMode::LinuxSystemDeb
    }
}

#[cfg(any(target_os = "macos", test))]
fn find_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|e| e.to_str()) == Some("app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

/// 应用已下载并通过 `SHA-256` 校验的暂存更新包，或调用系统打开安装包。
pub fn prepare_apply_or_open(
    staged_path: &Path,
    mode: &PlatformInstallMode,
    reopen_ui: bool,
    custom_data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    if !staged_path.is_file() {
        bail!("更新安装包已不存在，请重新下载");
    }

    match mode {
        PlatformInstallMode::MacOsManualDmg
        | PlatformInstallMode::LinuxSystemDeb
        | PlatformInstallMode::LinuxSystemRpm => {
            crate::host::file_manager::open_path(staged_path).context("调用系统打开安装包失败")?;
            Ok(ApplyAction::OpenedExternal(staged_path.to_path_buf()))
        }
        PlatformInstallMode::WindowsManualZip => {
            let target = staged_path.parent().unwrap_or(staged_path);
            crate::host::file_manager::open_path(target).context("打开更新包所在目录失败")?;
            Ok(ApplyAction::OpenedExternal(staged_path.to_path_buf()))
        }
        PlatformInstallMode::MacOsAppBundle { bundle_dir } => {
            #[cfg(target_os = "macos")]
            {
                apply_macos_bundle_update(staged_path, bundle_dir, reopen_ui, custom_data_dir)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (bundle_dir, reopen_ui, custom_data_dir);
                bail!("当前系统不支持 macOS Bundle 更新")
            }
        }
        PlatformInstallMode::WindowsPortableExe { exe_path } => {
            #[cfg(target_os = "windows")]
            {
                apply_windows_portable_update(staged_path, exe_path, reopen_ui, custom_data_dir)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (exe_path, reopen_ui, custom_data_dir);
                bail!("当前系统不支持 Windows 便携版更新")
            }
        }
        PlatformInstallMode::LinuxAppImage { appimage_path } => {
            #[cfg(target_os = "linux")]
            {
                apply_linux_appimage_update(staged_path, appimage_path, reopen_ui, custom_data_dir)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (appimage_path, reopen_ui, custom_data_dir);
                bail!("当前系统不支持 Linux AppImage 更新")
            }
        }
        PlatformInstallMode::LinuxUserTarball { install_dir } => {
            #[cfg(target_os = "linux")]
            {
                apply_linux_tarball_update(
                    staged_path,
                    install_dir,
                    detect_platform_target(),
                    reopen_ui,
                    custom_data_dir,
                )
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (install_dir, reopen_ui, custom_data_dir);
                bail!("当前系统不支持 Linux 用户归档更新")
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_macos_bundle_update(
    staged_zip: &Path,
    target_app: &Path,
    reopen_ui: bool,
    custom_data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    use std::process::{Command, Stdio};

    let staging_root = staged_zip.parent().context("无法解析更新暂存目录")?;
    let unpack_dir = staging_root.join(format!("unpacked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unpack_dir);
    std::fs::create_dir_all(&unpack_dir).context("创建 macOS 解压目录失败")?;

    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(staged_zip)
        .arg(&unpack_dir)
        .status()
        .context("调用 ditto 解压更新包失败")?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("ditto 解压更新包失败（退出码 {:?}）", status.code());
    }

    let staged_app = unpack_dir.join("XiaomiInterconnect.app");
    let staged_bin = staged_app.join("Contents/MacOS/xiaomi_interconnect");
    if !staged_bin.is_file() {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("更新包中缺少 XiaomiInterconnect.app 主可执行文件");
    }

    // 清除可能残留的隔离属性，并用 codesign 校验新包完整性后再进入替换阶段。
    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&staged_app)
        .status();
    let verify = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&staged_app)
        .status()
        .context("调用 codesign 校验新应用包失败")?;
    if !verify.success() {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("新应用包签名完整性校验未通过，已中止替换");
    }

    let script_path = staging_root.join("apply_macos_update.sh");
    let script_body = r#"#!/bin/sh
set -eu
OLD_PID="$1"
STAGED_APP="$2"
TARGET_APP="$3"
REOPEN_UI="$4"
CUSTOM_DATA_DIR="$5"

# 等待旧守护进程优雅退出并释放单实例锁（最多 15 秒）
i=0
while [ "$i" -lt 150 ]; do
  if ! kill -0 "$OLD_PID" 2>/dev/null; then
    break
  fi
  sleep 0.1
  i=$((i + 1))
done

BACKUP_APP="${TARGET_APP}.bak-$$"
rm -rf "$BACKUP_APP"
mv "$TARGET_APP" "$BACKUP_APP"
if ! mv "$STAGED_APP" "$TARGET_APP"; then
  mv "$BACKUP_APP" "$TARGET_APP" 2>/dev/null || true
  exit 1
fi
rm -rf "$BACKUP_APP"

LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [ -x "$LSREGISTER" ]; then
  "$LSREGISTER" -f "$TARGET_APP" >/dev/null 2>&1 || true
fi
APPEX="$TARGET_APP/Contents/PlugIns/XiaomiInterconnectFinderSync.appex"
if [ -d "$APPEX" ] && command -v pluginkit >/dev/null 2>&1; then
  pluginkit -a "$APPEX" >/dev/null 2>&1 || true
  pluginkit -e use -i "com.xiaomi.interconnect.finder-sync" >/dev/null 2>&1 || true
fi

if [ "$REOPEN_UI" = "1" ] && [ -z "$CUSTOM_DATA_DIR" ]; then
  /usr/bin/open "$TARGET_APP" >/dev/null 2>&1 || true
else
  BIN="$TARGET_APP/Contents/MacOS/xiaomi_interconnect"
  if [ -n "$CUSTOM_DATA_DIR" ]; then
    if [ "$REOPEN_UI" = "1" ]; then
      "$BIN" --after-update --data-dir "$CUSTOM_DATA_DIR" >/dev/null 2>&1 &
    else
      "$BIN" --daemon --after-update --data-dir "$CUSTOM_DATA_DIR" >/dev/null 2>&1 &
    fi
  else
    "$BIN" --daemon --after-update >/dev/null 2>&1 &
  fi
fi
"#;
    std::fs::write(&script_path, script_body).context("写入 macOS 更新辅助脚本失败")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
    }

    let custom_arg = custom_data_dir
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Command::new("/bin/sh")
        .arg(&script_path)
        .arg(std::process::id().to_string())
        .arg(&staged_app)
        .arg(target_app)
        .arg(if reopen_ui { "1" } else { "0" })
        .arg(custom_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("拉起 macOS 更新替换脚本失败")?;

    Ok(ApplyAction::RestartScheduled)
}

#[cfg(target_os = "windows")]
fn apply_windows_portable_update(
    staged_zip: &Path,
    exe_path: &Path,
    reopen_ui: bool,
    custom_data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe_dir = exe_path
        .parent()
        .context("无法解析 Windows 可执行文件目录")?;
    let new_exe = exe_dir.join("xiaomi_interconnect.exe.new");
    let old_exe = exe_dir.join("xiaomi_interconnect.exe.old");
    let _ = std::fs::remove_file(&new_exe);

    super::zip_extract::extract_named_file_from_zip(
        staged_zip,
        "xiaomi_interconnect.exe",
        &new_exe,
    )?;

    // 校验 PE 魔数 MZ，确保提取出的文件为有效可执行体。
    let mut magic = [0u8; 2];
    std::fs::File::open(&new_exe)?.read_exact(&mut magic)?;
    if &magic != b"MZ" {
        let _ = std::fs::remove_file(&new_exe);
        bail!("更新包内的 xiaomi_interconnect.exe 不是有效的 Windows 可执行文件");
    }

    let _ = std::fs::remove_file(&old_exe);
    std::fs::rename(exe_path, &old_exe).context("移开当前运行中的可执行文件失败")?;
    if let Err(err) = std::fs::rename(&new_exe, exe_path) {
        let _ = std::fs::rename(&old_exe, exe_path);
        let _ = std::fs::remove_file(&new_exe);
        bail!("替换为新版本可执行文件失败（已回滚）: {err}");
    }

    let mut cmd = Command::new(exe_path);
    cmd.arg("--after-update");
    if !reopen_ui {
        cmd.arg("--daemon");
    }
    if let Some(dir) = custom_data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("拉起新版本进程失败")?;

    Ok(ApplyAction::RestartScheduled)
}

#[cfg(target_os = "linux")]
fn apply_linux_appimage_update(
    staged_file: &Path,
    target_appimage: &Path,
    reopen_ui: bool,
    custom_data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    use std::process::{Command, Stdio};

    linux::replace_appimage(staged_file, target_appimage, detect_platform_target())?;

    let mut cmd = Command::new(target_appimage);
    cmd.arg("--after-update");
    if !reopen_ui {
        cmd.arg("--daemon");
    }
    if let Some(dir) = custom_data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("拉起新版本 AppImage 失败")?;

    Ok(ApplyAction::RestartScheduled)
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn apply_linux_tarball_update(
    staged_tarball: &Path,
    install_dir: &Path,
    platform: &str,
    reopen_ui: bool,
    custom_data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let staging_root = staged_tarball.parent().context("无法解析更新暂存目录")?;
    let unpack_dir = staging_root.join(format!("unpacked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unpack_dir);
    std::fs::create_dir_all(&unpack_dir).context("创建 Linux 解压目录失败")?;

    let status = Command::new("tar")
        .args(["-xzf"])
        .arg(staged_tarball)
        .arg("-C")
        .arg(&unpack_dir)
        .status()
        .context("调用 tar 解压更新包失败")?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("tar 解压更新包失败（退出码 {:?}）", status.code());
    }

    // 定位归档中的 `<release-dir>/bundle` 目录。
    let mut bundle_src = None;
    for entry in std::fs::read_dir(&unpack_dir)? {
        let candidate = entry?.path().join("bundle");
        if candidate.join("xiaomi_interconnect").is_file() {
            bundle_src = Some(candidate);
            break;
        }
    }
    let Some(bundle_src) = bundle_src else {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("更新归档中未找到有效的 bundle/xiaomi_interconnect");
    };

    let bin_src = bundle_src.join("xiaomi_interconnect");
    if let Err(err) = linux::verify_elf(&bin_src, platform) {
        let _ = std::fs::remove_dir_all(&unpack_dir);
        return Err(err.context("归档内的主程序与当前平台不兼容"));
    }
    std::fs::set_permissions(&bin_src, std::fs::Permissions::from_mode(0o755))?;

    let parent = install_dir.parent().context("无法解析用户安装目录父路径")?;
    let new_dir = parent.join(format!(
        "{}.new-{}",
        install_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("xiaomi-interconnect"),
        std::process::id()
    ));
    let bak_dir = parent.join(format!(
        "{}.bak-{}",
        install_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("xiaomi-interconnect"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&new_dir);
    let _ = std::fs::remove_dir_all(&bak_dir);

    let cp_status = Command::new("cp")
        .args(["-a"])
        .arg(&bundle_src)
        .arg(&new_dir)
        .status()
        .context("复制新版本目录失败")?;
    if !cp_status.success() {
        let _ = std::fs::remove_dir_all(&new_dir);
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("准备新版本安装目录失败");
    }
    // 保留旧目录中的 uninstall.sh（若新包外层存在则覆盖之）。
    if let Some(uninstall) = bundle_src.parent().map(|p| p.join("uninstall.sh")) {
        if uninstall.is_file() {
            let _ = std::fs::copy(&uninstall, new_dir.join("uninstall.sh"));
            let _ = std::fs::set_permissions(
                new_dir.join("uninstall.sh"),
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }

    std::fs::rename(install_dir, &bak_dir).context("备份旧安装目录失败")?;
    if let Err(err) = std::fs::rename(&new_dir, install_dir) {
        let _ = std::fs::rename(&bak_dir, install_dir);
        let _ = std::fs::remove_dir_all(&new_dir);
        let _ = std::fs::remove_dir_all(&unpack_dir);
        bail!("切换新版本安装目录失败（已回滚）: {err}");
    }
    let _ = std::fs::remove_dir_all(&bak_dir);
    let _ = std::fs::remove_dir_all(&unpack_dir);

    let new_exe = install_dir.join("xiaomi_interconnect");
    let mut cmd = Command::new(&new_exe);
    cmd.arg("--after-update");
    if !reopen_ui {
        cmd.arg("--daemon");
    }
    if let Some(dir) = custom_data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("拉起新版本守护进程失败")?;

    Ok(ApplyAction::RestartScheduled)
}

/// 清理已生效更新遗留的 `.exe.old` 备份与暂存包。
pub fn cleanup_after_update(data_dir: &Path, current_build_id: &str) {
    #[cfg(target_os = "windows")]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let old = dir.join("xiaomi_interconnect.exe.old");
            if old.exists() {
                let _ = std::fs::remove_file(old);
            }
        }
    }

    let staging = super::staging_dir(data_dir);
    let meta_path = staging.join("staged-meta.json");
    if let Ok(raw) = std::fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<StagedUpdateMeta>(&raw) {
            if meta.target.build_id == current_build_id {
                let _ = std::fs::remove_dir_all(&staging);
            }
        }
    }
}

#[cfg(test)]
mod tests;
