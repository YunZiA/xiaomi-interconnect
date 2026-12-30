//! Linux 按安装来源选择更新格式。原地更新先检查 ELF 架构，再替换当前可执行文件。

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use super::{is_dir_writable, PlatformInstallMode};

/// 先识别可原地更新的便携包。系统包共用二进制和安装位置，不能根据发行版或已安装的包管理器推断格式。
pub(super) fn detect_install_mode(
    exe: Option<&Path>,
    appimage: Option<PathBuf>,
) -> PlatformInstallMode {
    if let Some(appimage_path) = appimage {
        if appimage_path.is_file() && appimage_path.parent().is_some_and(is_dir_writable) {
            return PlatformInstallMode::LinuxAppImage { appimage_path };
        }
    }
    let Some(dir) = exe.and_then(Path::parent) else {
        return PlatformInstallMode::LinuxSystemDeb;
    };
    let is_system_dir = ["/opt", "/usr", "/bin", "/sbin"]
        .iter()
        .any(|prefix| dir.starts_with(prefix));
    if !is_system_dir
        && (dir.join("uninstall.sh").is_file() || dir.to_string_lossy().contains("/.local/opt/"))
        && is_dir_writable(dir)
        && dir.parent().is_some_and(is_dir_writable)
    {
        return PlatformInstallMode::LinuxUserTarball {
            install_dir: dir.to_path_buf(),
        };
    }
    if dir.join("data/installed-by-rpm").is_file() {
        PlatformInstallMode::LinuxSystemRpm
    } else {
        PlatformInstallMode::LinuxSystemDeb
    }
}

/// 发布目标均使用小端 ELF64。按 ELF gABI 4.3 第 2 章和附录 A 读取
/// `e_machine`，避免同一构建的其他架构包通过文件名和摘要检查后被安装。
pub(super) fn verify_elf(path: &Path, platform: &str) -> Result<()> {
    let machine = match platform {
        "linux-amd64" => 62,
        "linux-arm64" => 183,
        "linux-riscv64" => 243,
        "linux-loong64" => 258,
        _ => bail!("不支持在当前架构上原地更新"),
    };
    let mut header = [0u8; 64];
    File::open(path)?
        .read_exact(&mut header)
        .context("更新包中的 ELF 文件头不完整")?;
    ensure!(
        header.starts_with(b"\x7fELF\x02\x01"),
        "更新包中的主程序不是小端 ELF64 文件"
    );
    ensure!(
        u16::from_le_bytes([header[18], header[19]]) == machine,
        "更新包中的主程序架构与 {platform} 不匹配"
    );
    Ok(())
}

/// 只提交已校验的同目录副本。复制或校验失败时临时文件自动清理，保留原程序。
#[cfg(unix)]
pub(super) fn replace_appimage(source: &Path, destination: &Path, platform: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let parent = destination.parent().context("无法解析 AppImage 所在目录")?;
    let mut pending =
        tempfile::NamedTempFile::new_in(parent).context("创建 AppImage 临时文件失败")?;
    std::io::copy(&mut File::open(source)?, &mut pending).context("复制新 AppImage 失败")?;
    verify_elf(pending.path(), platform)?;
    pending
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o755))
        .context("赋予新 AppImage 执行权限失败")?;
    pending
        .persist(destination)
        .context("原子替换 AppImage 失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_marker_distinguishes_system_packages_without_overriding_portable_installs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("fixture");
        let exe = dir.join("xiaomi_interconnect");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let detect = || detect_install_mode(Some(&exe), None);
        assert_eq!(detect(), PlatformInstallMode::LinuxSystemDeb);
        std::fs::write(dir.join("data/installed-by-rpm"), b"").unwrap();
        assert_eq!(detect(), PlatformInstallMode::LinuxSystemRpm);
        assert_eq!(
            detect().capability(),
            crate::host::updater::InstallCapability::OpenDownloadedPackage
        );
        std::fs::write(dir.join("uninstall.sh"), b"").unwrap();
        assert!(matches!(
            detect(),
            PlatformInstallMode::LinuxUserTarball { .. }
        ));
        let image = dir.join("fixture.AppImage");
        std::fs::write(&image, b"").unwrap();
        assert!(matches!(
            detect_install_mode(Some(&exe), Some(image)),
            PlatformInstallMode::LinuxAppImage { .. }
        ));
    }

    fn header(machine: u16) -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes
    }

    #[test]
    fn linux_targets_require_matching_little_endian_elf64() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("fixture");
        for (platform, machine) in [
            ("linux-amd64", 62),
            ("linux-arm64", 183),
            ("linux-riscv64", 243),
            ("linux-loong64", 258),
        ] {
            std::fs::write(&file, header(machine)).unwrap();
            verify_elf(&file, platform).unwrap();
            assert!(verify_elf(&file, "unknown").is_err());
        }
        for (offset, value) in [(0, 0), (4, 1), (5, 2)] {
            let mut bytes = header(183);
            bytes[offset] = value;
            std::fs::write(&file, bytes).unwrap();
            assert!(verify_elf(&file, "linux-arm64").is_err());
        }
        std::fs::write(&file, &header(183)[..20]).unwrap();
        assert!(verify_elf(&file, "linux-arm64").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn wrong_architecture_does_not_replace_appimage() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("installed.AppImage");
        let staged = tmp.path().join("staged.AppImage");
        std::fs::write(&installed, b"original").unwrap();
        std::fs::write(&staged, header(62)).unwrap();
        assert!(replace_appimage(&staged, &installed, "linux-arm64").is_err());
        assert_eq!(std::fs::read(&installed).unwrap(), b"original");
        assert_eq!(tmp.path().read_dir().unwrap().count(), 2);

        std::fs::write(&staged, header(183)).unwrap();
        replace_appimage(&staged, &installed, "linux-arm64").unwrap();
        assert_eq!(std::fs::read(&installed).unwrap(), header(183));
    }

    #[cfg(unix)]
    #[test]
    fn wrong_architecture_in_tarball_preserves_installed_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("installed");
        let bundle = tmp.path().join("release/bundle");
        let archive = tmp.path().join("fixture-linux-arm64.tar.gz");
        std::fs::create_dir(&installed).unwrap();
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(installed.join("xiaomi_interconnect"), b"original").unwrap();
        std::fs::write(bundle.join("xiaomi_interconnect"), header(62)).unwrap();
        let status = std::process::Command::new("tar")
            .current_dir(tmp.path())
            .arg("-czf")
            .arg(&archive)
            .arg("release")
            .status()
            .unwrap();
        assert!(status.success());

        let result = super::super::apply_linux_tarball_update(
            &archive,
            &installed,
            "linux-arm64",
            false,
            None,
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("linux-arm64"));
        assert_eq!(
            std::fs::read(installed.join("xiaomi_interconnect")).unwrap(),
            b"original"
        );
    }
}
