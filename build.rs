use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "build/log_catalog.rs"]
mod log_catalog;

/// 在 Unix 宿主机上按路径查找可执行文件（供 `cargo-xwin` 交叉编译定位 `llvm-rc`）。
#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

/// 在 Unix 宿主机交叉编译 Windows MSVC 目标时，若 `RC_PATH` 未设置且 `PATH` 中缺少无版本号 `llvm-rc`，
/// 探测常见用户目录与带版本后缀的 `llvm-rc-*` 并写入 `RC_PATH` 供 `winresource` 调用。
#[cfg(unix)]
fn ensure_unix_llvm_rc_path() {
    if std::env::var_os("RC_PATH").is_some() {
        return;
    }

    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();

    if path_dirs
        .iter()
        .any(|dir| is_executable_file(&dir.join("llvm-rc")))
    {
        return;
    }

    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin/llvm-rc"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/opt/llvm/bin/llvm-rc"));
    candidates.push(PathBuf::from("/usr/local/opt/llvm/bin/llvm-rc"));

    for ver in (14..=21).rev() {
        let name = format!("llvm-rc-{ver}");
        for dir in &path_dirs {
            candidates.push(dir.join(&name));
        }
        candidates.push(PathBuf::from("/usr/bin").join(&name));
    }

    if let Some(found) = candidates.into_iter().find(|p| is_executable_file(p)) {
        std::env::set_var("RC_PATH", found);
    }
}

/// 为 Windows 目标编译并链接 PE 图标（资源 ID `1`）与版本元数据。
///
/// `build.rs` 本身按宿主机编译，必须读取 Cargo 注入的目标平台环境变量 `CARGO_CFG_TARGET_OS`，
/// 不能使用 `#[cfg(target_os = "windows")]`，否则 Linux/macOS 交叉编译不会嵌入任何图标资源。
fn embed_windows_resources() {
    println!("cargo:rerun-if-changed=assets/images/app_icon.ico");
    println!("cargo:rerun-if-env-changed=RC_PATH");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    #[cfg(unix)]
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        ensure_unix_llvm_rc_path();
    }

    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/images/app_icon.ico")
        .set("ProductName", "Xiaomi Interconnect")
        .set("FileDescription", "Xiaomi Interconnect")
        .set("OriginalFilename", "xiaomi_interconnect.exe");
    resource.compile().unwrap_or_else(|err| {
        panic!(
            "编译 Windows 图标与版本资源失败（需要 Windows SDK rc.exe，或交叉编译环境下的 llvm-rc / RC_PATH）：{err}"
        )
    });
}

fn main() {
    embed_windows_resources();
    log_catalog::generate();

    println!("cargo:rerun-if-env-changed=INTERCONNECT_BUILD_ID");
    println!("cargo:rerun-if-env-changed=CLIPBOARD_SYNC_BUILD_ID");
    println!("cargo:rerun-if-changed=.git/HEAD");
    // 新增或移除资源时也要触发 rust-embed 重新生成文件列表。
    println!("cargo:rerun-if-changed=assets/images");

    let configured = std::env::var("INTERCONNECT_BUILD_ID")
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .or_else(|| {
            std::env::var("CLIPBOARD_SYNC_BUILD_ID")
                .ok()
                .filter(|value| !value.is_empty() && value.len() <= 128)
        });
    let revision = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "source".to_owned());
    let build_id = configured.unwrap_or_else(|| {
        format!(
            "{}+{}",
            std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "dev".to_owned()),
            revision,
        )
    });
    println!("cargo:rustc-env=INTERCONNECT_BUILD_ID={build_id}");
}
