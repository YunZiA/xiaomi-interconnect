use std::process::Command;

#[cfg(target_os = "windows")]
fn embed_windows_resources() {
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/images/app_icon.ico")
        .set("FileDescription", "Xiaomi Interconnect")
        .set("OriginalFilename", "xiaomi_interconnect.exe");
    resource
        .compile()
        .expect("failed to compile Windows icon/version resources");
    println!("cargo:rerun-if-changed=assets/images/app_icon.ico");
}

#[cfg(not(target_os = "windows"))]
fn embed_windows_resources() {}

fn main() {
    embed_windows_resources();

    println!("cargo:rerun-if-env-changed=CLIPBOARD_SYNC_BUILD_ID");
    println!("cargo:rerun-if-changed=.git/HEAD");
    // New or removed files under assets/images must retrigger rust-embed's
    // generated file list, not just changes to files already embedded.
    println!("cargo:rerun-if-changed=assets/images");

    let configured = std::env::var("CLIPBOARD_SYNC_BUILD_ID")
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 128);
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
    println!("cargo:rustc-env=CLIPBOARD_SYNC_BUILD_ID={build_id}");
}
