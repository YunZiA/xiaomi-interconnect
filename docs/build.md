# Build and Packaging

> **English** | [简体中文](build.zh-CN.md)

This document covers per-platform build dependencies, common development commands, release artifacts, and regression verification steps. For the contribution workflow and Pull Request checklist, see [`CONTRIBUTING.md`](../CONTRIBUTING.md); for system architecture, see [Project Architecture](architecture.md).

## 1. System Dependencies (First-Time Setup)

Linux (Debian / Ubuntu, native x86_64 and ARM64 builds):

```bash
sudo apt install -y build-essential binutils dpkg-dev ca-certificates curl \
  libx11-dev libxfixes-dev libxrandr-dev libxtst-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev \
  libsecret-1-dev libsqlite3-dev libdbus-1-dev cmake clang pkg-config \
  libgtk-3-dev libavahi-client-dev file
```

Windows:

```powershell
rustup default stable-x86_64-pc-windows-msvc
# Install Visual Studio Build Tools with the MSVC compiler and Windows SDK
```

macOS (macOS 13.0+):

```bash
# Install Command Line Tools (swiftc is required during packaging to compile the Finder Sync extension)
xcode-select --install
rustup default stable
```

## 2. Common Development, Verification, and Packaging Commands

Run all commands below from the repository root.

| Command | Description |
| :--- | :--- |
| `cargo build --release` | Build the desktop binary `xiaomi_interconnect`, containing entry points for the daemon, tray, main UI, confirm dialog, and mirror window |
| `cargo run` | Build and launch the client (Debug build, default log level `INFO`) |
| `cargo run -- --daemon` | Run silently in background daemon mode (also accepts `--hidden`; stays in the tray with zero GPU usage and does not open the main window) |
| `cargo test --bin xiaomi_interconnect` | Run all inline unit and architecture regression tests in the main desktop crate |
| `bash scripts/verify.sh` | Run architecture gates, shared dependency version checks, desktop app tests, and standalone SDK verification |
| `./scripts/check_arch.sh` | Run repository-wide static architecture anti-regression gates |
| `bash interconnect-sdk/scripts/verify.sh` | Verify SDK core builds, optional features, dependency graph, and platform drivers |
| `cargo clean` | Clean build artifacts |
| `./scripts/package_release.sh` | Native Linux x86_64 / ARM64 packaging; automatically selects host architecture and enables `linux-p2p-helper` to build the `xiaomi-p2p-client` Wi-Fi Direct join helper |
| `bash scripts/packaging/test_linux_target.sh` | Check Linux native and cross-packaging architecture mapping, tool selection, and ELF validation |
| `scripts/package_release.ps1` | Native Windows release pipeline → `dist/*.zip` |
| `./scripts/package_release_win.sh` | Cross-compile Windows release pipeline from a Unix host → `dist/*.zip` (includes PE icon verification) |
| `./scripts/package_release_macos.sh` | Build macOS `.app` bundle, `.dmg`, and `.zip` in `dist/`; accepts `--arch arm64` or `--arch x86_64` |
| `./scripts/dev_ui.sh` / `./scripts/dev_install_macos.sh` | Fast macOS UI debugging (attaches to a running daemon without repackaging) and in-place `/Applications` bundle update |

## 3. Local Release Artifacts (`dist/`)

Running a platform packaging script produces installers and `.sha256` checksum files in `dist/`:

- **macOS**: `dist/xiaomi-interconnect-<version>-macos-<arm64|x86_64>.dmg` and `.zip` (with the embedded Finder Sync extension).
- **Windows**: `dist/xiaomi-interconnect-<version>-windows-x64.zip` (single-file `xiaomi_interconnect.exe` with embedded image assets and PE icon).
- **Linux**:
  - `dist/xiaomi-interconnect-*.AppImage`: Optional single-file portable binary (`chmod +x` to run). The script uses `appimagetool` from `PATH` when present, otherwise downloads and caches it for the host architecture. Even when the tool or runtime is unavailable, the two formats below are still produced.
  - `dist/xiaomi-interconnect-*.deb`: System-wide package. Pick the file matching your host architecture in `dist/` and install with `sudo apt install ./<filename>.deb`.
  - `dist/xiaomi-interconnect-*.tar.gz`: Extract and run `./install.sh` (single-user installation into `~/.local/opt/xiaomi-interconnect`); uninstall with `~/.local/opt/xiaomi-interconnect/uninstall.sh`.

### On-Demand Packaging Without Creating a Release

In GitHub Actions, open **Package → Run workflow**, choose a branch, and select one or more platforms. Only Linux is selected by default. If all platforms are unchecked, the workflow stops and asks you to pick at least one.

| Platform | Architectures | Packages |
| :--- | :--- | :--- |
| Linux | amd64, ARM64, LoongArch64, RISC-V 64 | DEB, RPM, tar.gz, plus optional amd64 and ARM64 AppImage |
| Windows | x64 | ZIP |
| macOS | Apple Silicon, Intel | DMG, ZIP |

Download the packages and checksums from the run's **Artifacts** (retained for 3 days). Selected platforms share the version string `<version>-test.<run_id>.<run_attempt>` and never create or overwrite Git tags or Releases. Stable and Nightly releases invoke the same workflow via **Release**, building all platforms with their respective version numbers and build IDs.

### Linux RPM Packaging

The self-hosted Linux runner builds the `amd64` DEB, `tar.gz`, and optional AppImage without requiring Docker. A GitHub-hosted runner builds `linux-rpm` (including `.rpm.sha256`) from `linux-deb`. ARM64, LoongArch64, and RISC-V 64 are cross-built separately and uploaded as `linux-cross-arm64`, `linux-cross-loong64`, and `linux-cross-riscv64`, each with RPM checksums in its `.sha256` file. Release aggregates all package checksums into `SHA256SUMS.txt`.

RPM and DEB packages share the same binaries and installation directory; only RPM includes the `data/installed-by-rpm` marker file inside the install directory. The in-app updater checks this marker to download the matching RPM architecture, verifies it, and hands it to the system (or lets you copy a `dnf` install command). If a matching RPM is missing, it does not fall back to DEB.

After a local Linux build on Debian / Ubuntu, you can generate an RPM in the same directory as the `.deb`:

```bash
sudo apt install rpm rpm2cpio cpio binutils
bash scripts/packaging/package_rpm.sh dist/xiaomi-interconnect-*-linux-amd64.deb
```

### Linux ARM64 Cross-Packaging

On x86_64 Linux, first prepare `gcc-aarch64-linux-gnu`, the matching binutils, and a Debian target sysroot containing ARM64 development libraries by following the [Linux cross-build steps in the Package workflow](../.github/workflows/package.yml). Both the cross-toolchain and target libraries are required; adding the Rust target alone is not enough to link desktop dependencies.

```bash
rustup target add aarch64-unknown-linux-gnu
# Set to your actual path containing usr/include and usr/lib/aarch64-linux-gnu
sysroot=/opt/sysroots/arm64
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-Clink-arg=--sysroot=$sysroot"
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
export AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
export CFLAGS_aarch64_unknown_linux_gnu="--sysroot=$sysroot"
export PKG_CONFIG_ALLOW_CROSS_aarch64_unknown_linux_gnu=1
export PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu="$sysroot"
export PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu="$sysroot/usr/lib/aarch64-linux-gnu/pkgconfig:$sysroot/usr/share/pkgconfig"
./scripts/package_release.sh --target aarch64-unknown-linux-gnu
```

Native and cross-packaged builds emit identical filenames. To compare them side by side, pass separate `DIST_DIR` paths. In each output directory, run `sha256sum -c *-linux-arm64.sha256` and confirm `dpkg-deb -f *-linux-arm64.deb Architecture` outputs `arm64`.

## Debugging, Gates, and Manual Regression Verification

Open **Settings → Diagnostics → Runtime Logs** in the client to view recent events, and click **Trace** to filter records across processes for the same operation. Before reproducing an issue, set **Write** to `DEBUG`, then switch back to `Auto` afterward. Click **Export Diagnostic Bundle** on the Diagnostics page and choose a directory to save a redacted `.json.gz` file. See [Logging and Diagnostics (Chinese)](modules/14_logging_and_diagnostics.md) for log retention, redaction scope, and limitations.

```bash
# Build the release binary
cargo build --release --bin xiaomi_interconnect

# When Write level is set to "Auto", file logs respect RUST_LOG at startup
RUST_LOG=info cargo run --bin xiaomi_interconnect

# Verify both the desktop app and the SDK
bash scripts/verify.sh
```

> Automated tests cover protocol invariants, mock hardware, and dual-engine loopback. See the [Hardware Verification Record (Chinese)](modules/10_sdk_migration.md) for cross-device compatibility details.

### Manual Verification Steps

1. Sign in to your Xiaomi Account and complete two-factor verification; confirm device certificate enrollment succeeds (`build_id` is visible under **Settings → About**).
2. In the **Interconnect** view, confirm your phone appears as `Wi-Fi + Bluetooth` or `Bluetooth`, and that its screen on/off state updates in real time.
3. Copy text/images on desktop and confirm they appear immediately in **Clipboard** history; copy on the phone and confirm sync to desktop.
4. Drag and drop a file onto a device card in **MiShare** and confirm the transfer moves from `transferring` to completed.
5. On the device detail page, click **Ring** to confirm the phone rings, then click **Stop Ring** to stop it.
