use super::*;

#[test]
fn finds_macos_bundle_root_from_executable_path() {
    let exe = Path::new("/Applications/XiaomiInterconnect.app/Contents/MacOS/xiaomi_interconnect");
    assert_eq!(
        find_macos_app_bundle(exe),
        Some(PathBuf::from("/Applications/XiaomiInterconnect.app"))
    );
    assert_eq!(
        find_macos_app_bundle(Path::new("/tmp/target/debug/xiaomi_interconnect")),
        None
    );
}

#[test]
fn linux_system_packages_offer_only_the_matching_quoted_command() {
    let deb = PlatformInstallMode::LinuxSystemDeb;
    let rpm = PlatformInstallMode::LinuxSystemRpm;
    let deb_path = Path::new("/tmp/fixture.deb");
    let rpm_path = Path::new("/tmp/fixture's $dir/update.rpm");
    assert_eq!(
        deb.install_command_hint(deb_path).as_deref(),
        Some("sudo dpkg -i '/tmp/fixture.deb'")
    );
    assert_eq!(
        rpm.install_command_hint(rpm_path).as_deref(),
        Some(r"sudo dnf install '/tmp/fixture'\''s $dir/update.rpm'")
    );
    assert!(deb.install_command_hint(rpm_path).is_none());
    assert!(rpm.install_command_hint(deb_path).is_none());
    assert!(rpm.install_command_hint(Path::new("a\nb.rpm")).is_none());
}

fn asset(platform: &str, kind: &str) -> UpdateAssetSpec {
    let extension = if kind == "appimage" { "AppImage" } else { kind };
    UpdateAssetSpec {
        name: format!("xiaomi-interconnect-1.2.3-{platform}.{extension}"),
        platform: platform.into(),
        kind: kind.into(),
        url: String::new(),
        sha256: String::new(),
        size: 0,
    }
}

#[test]
fn missing_arm64_appimage_never_offers_an_archive_or_another_architecture() {
    let mode = PlatformInstallMode::LinuxAppImage {
        appimage_path: "fixture.AppImage".into(),
    };
    let mut assets = vec![
        asset("linux-arm64", "tar.gz"),
        asset("linux-arm64", "deb"),
        asset("linux-amd64", "appimage"),
    ];
    assert_eq!(mode.select_best_asset("linux-arm64", &assets), None);
    assets[2].platform = "linux-arm64".into();
    assert_eq!(mode.select_best_asset("linux-arm64", &assets), None);
    assets.push(asset("linux-arm64", "appimage"));
    assert_eq!(
        mode.select_best_asset("linux-arm64", &assets),
        assets.last()
    );
}

#[test]
fn linux_packages_only_match_the_requested_platform_and_format() {
    let user = PlatformInstallMode::LinuxUserTarball {
        install_dir: "fixture".into(),
    };
    let deb = PlatformInstallMode::LinuxSystemDeb;
    let rpm = PlatformInstallMode::LinuxSystemRpm;
    for platform in [
        "linux-amd64",
        "linux-arm64",
        "linux-loong64",
        "linux-riscv64",
    ] {
        let packages = [
            asset(platform, "deb"),
            asset(platform, "tar.gz"),
            asset(platform, "rpm"),
        ];
        assert_eq!(user.select_best_asset(platform, &packages[..1]), None);
        assert_eq!(
            user.select_best_asset(platform, &packages),
            Some(&packages[1])
        );
        assert_eq!(
            deb.select_best_asset(platform, &packages),
            Some(&packages[0])
        );
        assert_eq!(rpm.select_best_asset(platform, &packages[..2]), None);
        assert_eq!(deb.select_best_asset(platform, &packages[2..]), None);
        assert_eq!(
            rpm.select_best_asset(platform, &packages),
            Some(&packages[2])
        );
        assert!(rpm.accepts_asset(platform, &packages[2].name));
        assert!(!rpm.accepts_asset(platform, &packages[0].name));
        assert!(!deb.accepts_asset(platform, &packages[2].name));
    }
    let mut wrong = asset("linux-arm64", "rpm");
    assert_eq!(rpm.select_best_asset("linux-amd64", &[wrong.clone()]), None);
    wrong.platform = "linux-amd64".into();
    assert_eq!(rpm.select_best_asset("linux-amd64", &[wrong]), None);
}
