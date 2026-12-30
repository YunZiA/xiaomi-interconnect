# 源码构建与打包

> [English](build.md) | **简体中文**

本文档说明各平台的开发依赖、常用命令、发布包产物和回归验证步骤。贡献流程和 Pull Request 自查项见根目录的 [`CONTRIBUTING.zh-CN.md`](../CONTRIBUTING.zh-CN.md)，架构说明见[项目架构](architecture.zh-CN.md)。

## 1. 系统依赖（首次准备）

Linux（Debian / Ubuntu，x86_64 和 ARM64 原生构建）：

```bash
sudo apt install -y build-essential binutils dpkg-dev ca-certificates curl \
  libx11-dev libxfixes-dev libxrandr-dev libxtst-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev \
  libsecret-1-dev libsqlite3-dev libdbus-1-dev cmake clang pkg-config \
  libgtk-3-dev libavahi-client-dev file
```

Windows：

```powershell
rustup default stable-x86_64-pc-windows-msvc
# 安装 Visual Studio 生成工具，包含 MSVC 编译器和 Windows SDK
```

macOS（macOS 13.0+）：

```bash
# 安装命令行开发工具，打包时使用 swiftc 编译 Finder Sync 访达扩展
xcode-select --install
rustup default stable
```

## 2. 常用开发、验证与打包命令

以下命令均在仓库根目录执行。

| 命令 | 描述 |
| :--- | :--- |
| `cargo build --release` | 编译桌面主程序 `xiaomi_interconnect`，包含守护进程、托盘、主界面、确认窗和投屏窗的启动入口 |
| `cargo run` | 编译并启动客户端（Debug，默认日志等级为 INFO） |
| `cargo run -- --daemon` | 以静默后台守护模式运行（兼容 `--hidden`；零 GPU 占用常驻托盘，不自动弹出主窗口） |
| `cargo test --bin xiaomi_interconnect` | 运行桌面主仓全部内联测试与架构回归测试 |
| `bash scripts/verify.sh` | 运行架构检查、公共依赖版本检查、应用测试和 SDK 独立验证 |
| `./scripts/check_arch.sh` | 执行全仓架构防回退静态门禁检查 |
| `bash interconnect-sdk/scripts/verify.sh` | 验证互联 SDK 的 Core 编译、可选 feature、依赖图与平台驱动 |
| `cargo clean` | 清理编译产物 |
| `./scripts/package_release.sh` | Linux x86_64 / ARM64 原生打包，自动选择宿主架构，并启用 `linux-p2p-helper` 一同构建直连入组辅助程序 `xiaomi-p2p-client` |
| `bash scripts/packaging/test_linux_target.sh` | 检查 Linux 原生与交叉打包的架构、工具选择及 ELF 校验 |
| `scripts/package_release.ps1` | Windows 原生发布流水线 → `dist/*.zip` |
| `./scripts/package_release_win.sh` | Unix 宿主机交叉编译 Windows 发布流水线 → `dist/*.zip`（含 PE 图标校验） |
| `./scripts/package_release_macos.sh` | 在 `dist/` 生成 macOS 应用包、磁盘映像和 ZIP 归档，可指定 `--arch arm64` 或 `--arch x86_64` |
| `./scripts/dev_ui.sh` / `./scripts/dev_install_macos.sh` | macOS 开发快捷调试 UI（免打包挂载已有后台）与原地更新 `/Applications` 应用包 |

## 3. 本地发布包产物 (`dist/`)

执行对应平台的打包脚本后，会在 `dist/` 目录生成安装包与 `.sha256` 校验文件：

- **macOS**：`dist/xiaomi-interconnect-<版本>-macos-<arm64|x86_64>.dmg` 与 `.zip`（内置 Finder Sync 访达扩展）。
- **Windows**：`dist/xiaomi-interconnect-<版本>-windows-x64.zip`（单文件 `xiaomi_interconnect.exe`，图片资源与 PE 图标均已内嵌）。
- **Linux**：
  - `dist/xiaomi-interconnect-*.AppImage` 为可选单文件便携版，`chmod +x` 后运行。打包脚本优先使用 `PATH` 中的 `appimagetool`，否则按宿主架构下载并缓存。工具或目标运行时不可用时仍可获得下列两种包。
  - `dist/xiaomi-interconnect-*.deb` 用于系统级安装。在 `dist/` 中选择与本机架构匹配的文件，用 `sudo apt install ./文件名.deb` 安装。
  - `dist/xiaomi-interconnect-*.tar.gz`：解压后执行 `./install.sh`（单用户安装至 `~/.local/opt/xiaomi-interconnect`），卸载执行 `~/.local/opt/xiaomi-interconnect/uninstall.sh`。

### 按平台打包，不发布 Release

在 GitHub Actions 中选择 **Package → Run workflow**，选择分支，勾选一个或多个平台。默认只勾选 Linux。全部取消勾选时，工作流会提示至少选择一个平台并停止。

| 平台 | 架构 | 安装包 |
| :--- | :--- | :--- |
| Linux | amd64、ARM64、LoongArch64、RISC-V 64 | DEB、RPM、tar.gz，另有可选的 amd64 和 ARM64 AppImage |
| Windows | x64 | ZIP |
| macOS | Apple Silicon、Intel | DMG、ZIP |

完成后从该次运行的 **Artifacts** 下载安装包和校验文件，保留期为 3 天。所选平台共用 `版本号-test.运行ID.尝试次数`，不会创建或覆盖标签和 Release。正式版和 Nightly 通过 **Release** 调用同一工作流，构建全部平台并使用各自的版本号与构建标识。

### Linux RPM 打包

自托管 Linux 运行器负责生成 amd64 的 DEB、tar.gz 和可选的 AppImage，无需安装 Docker。GitHub 托管运行器从 `linux-deb` 生成 `linux-rpm`（含 `.rpm.sha256`）。ARM64、LoongArch64 和 RISC-V 64 分别交叉构建并上传到 `linux-cross-arm64`、`linux-cross-loong64` 和 `linux-cross-riscv64`，各自的 `.sha256` 包含 RPM 校验值。Release 汇总全部安装包到 `SHA256SUMS.txt`。

RPM 与 DEB 使用相同的二进制和安装目录。只有 RPM 在安装目录内附带 `data/installed-by-rpm` 标记。应用内更新据此下载同架构的 RPM，校验后交给系统打开，也可复制 `dnf` 安装命令。缺少对应 RPM 时不会回退到 DEB。

本地完成 Linux 打包后，可在 Debian / Ubuntu 上执行以下命令，RPM 默认输出到 DEB 所在目录。

```bash
sudo apt install rpm rpm2cpio cpio binutils
bash scripts/packaging/package_rpm.sh dist/xiaomi-interconnect-*-linux-amd64.deb
```

### Linux ARM64 交叉打包

在 x86_64 Linux 上，先按 [Package 工作流的 Linux 交叉构建步骤](../.github/workflows/package.yml) 准备 `gcc-aarch64-linux-gnu`、对应的 binutils 和包含 ARM64 开发库的 Debian 目标根目录。交叉工具链和目标库都要配置，单独添加 Rust 目标不足以链接桌面依赖。

```bash
rustup target add aarch64-unknown-linux-gnu
# 按实际位置设置，目录内应包含 usr/include 和 usr/lib/aarch64-linux-gnu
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

两种构建方式产物同名。需要并排验证时，分别指定不同的 `DIST_DIR`。在对应输出目录运行 `sha256sum -c *-linux-arm64.sha256`，并用 `dpkg-deb -f *-linux-arm64.deb Architecture` 确认结果为 `arm64`。

## 调试、门禁与手工回归验证

在客户端「设置 → 诊断 → 运行日志」可查看近期事件，点击「追踪」可按同一次操作筛选多个进程的记录。复现问题前可将「写入」调为 `DEBUG`，完成后切回「自动」。在诊断页点击「导出诊断包」并选择目录，即可获得脱敏的 `.json.gz` 文件。日志保留、脱敏范围与限制见[日志与诊断](modules/14_logging_and_diagnostics.md)。

```bash
# 编译发布二进制
cargo build --release --bin xiaomi_interconnect

# 写入等级为「自动」时，进程启动后按 RUST_LOG 过滤文件日志
RUST_LOG=info cargo run --bin xiaomi_interconnect

# 同时验证应用与 SDK
bash scripts/verify.sh
```

> 自动化测试覆盖协议不变量、Mock 硬件与双 Engine 回环。跨设备兼容性见[真机联调记录](modules/10_sdk_migration.md)。

### 手工验证步骤

1. 登录小米账号并完成二次验证，确认设备证书注册成功（「设置 → 关于」可查看 `build_id`）。
2. 在「设备互联」视图确认手机以 `Wi-Fi + 蓝牙` 或 `蓝牙` 出现，屏幕亮灭状态随手机操作变化。
3. 复制文本/图片，确认「剪贴板」历史即时新增；在手机上复制，确认桌面端同步。
4. 拖放文件到「小米互传」设备卡片，确认传输记录从 `transferring` 转为完成。
5. 在设备详情页点击「响铃查找」，确认手机发声；点击「停止响铃」结束。
