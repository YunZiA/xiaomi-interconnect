# 开发者与架构指南 (Contributing & Architecture)

本文档面向参与开发、从源码构建、调试协议与了解系统架构的贡献者。如果你是终端用户，希望直接下载安装包并快速上手，请查看项目主页 [`README.md`](README.md)。

---

## 架构概览（桌面应用 + 独立互联 SDK Workspace）

桌面应用和[互联 SDK](interconnect-sdk/README.md) 由同一 Git 仓库管理。应用位于 `src/`，通过 Cargo 路径依赖接入 `interconnect-sdk/` 下的独立 Workspace。[`scripts/check_arch.sh`](scripts/check_arch.sh) 和 SDK 依赖检查负责验证单向依赖。

1. **多角色单二进制、守护进程与前端层 (`src/main.rs`、`src/daemon/`、`src/ipc/`、`src/gpui_app/`)**：
   - `ProcessRole` 在 `main()` 最早阶段分流 5 种启动角色：`LaunchOrActivate`（默认入口：唤醒已有后台或成为后台并拉起 `--ui`）、`DaemonOnly`（`--daemon` / `--hidden` 静默常驻后台与原生托盘，零 GPUI/GPU 依赖）、`Ui`（`--ui` 独立主界面子进程）、`MishareConfirm`（`--mishare-confirm` 入站接收确认弹窗）与 `MirrorWindow`（`--mirror-window` 独立投屏渲染窗口）。
   - UI 子进程通过本地 IPC 与 [Application API](docs/modules/12_application_api.md) 的 `AppClient` 按业务域订阅 `Store`；关闭主窗口后 `--ui` 进程直接退出释放图形资源，常驻后台继续维持连接与托盘。
2. **运行时装配与控制面 (`src/runtime/`)**：
   - **守护进程独占运行时**：常驻后台进程独占 `Arc<Runtime>`，集中实现 SDK 所需的 `HostAdapter`、`IdentityProvider`、`DriverFactory`、`ServiceRegistration`（含电脑/平板与 MacBook 独立身份切换 `device_profile`）、自动更新调度（`updater.rs`）与 `control_plane/`，负责生命周期管理与全局快照聚合。
3. **互联业务服务层 (`src/services/`)**：
   - 15 个业务域平行解耦：`clipboard/`、`file_transfer/`、`mirror/`、`remote_file/`、`ringfind/`、`notify_trans/`、`micloud/` 等；各自持有自身的协议适配器与 `ble_gatt.rs`，通过 SDK `ServiceRegistry`、`TopicRegistry` 与流式/RPC 通道接入互联能力。
4. **跨平台互联 SDK (`interconnect-sdk/crates/`)**：
   - **`interconnect-core`**：零 UI、零业务、零硬件库依赖的纯协议与会话内核，提供 `InterconnectEngine`、设备发现（mDNS）、证书与 D2D 认证、KCP / P2P 协商、Channel RPC / Stream、`MessageCenter` Topic 与 BLE/P2P 驱动契约（`driver_api`）。
   - **`interconnect-driver-linux` / `interconnect-driver-windows` / `interconnect-driver-macos`**：通过实现 `BleDriver`、`WifiP2pDriver`、`GattLink` 与网络状态接口，封装各自平台的 BlueZ D-Bus / NetworkManager、WinRT BLE / WLAN API 与 macOS CoreBluetooth / CoreWLAN 原生细节。
5. **系统宿主与媒体平台层 (`src/host/` & `src/platform/`)**：
   - `host/` 封装桌面剪贴板监听（`arboard` / macOS 原生桥接）、SQLite 历史库、三端系统凭据保管（Linux Secret Service / Windows DPAPI / macOS Keychain）、编译期静态目录脱敏日志与诊断导出（`host/logging/`）、自动更新下载与校验（`host/updater/`）、系统通知、图标与机型图缓存；
   - `platform/` 保留桌面端投屏所需的原生多媒体/虚拟输入后端（Linux PipeWire / VA-API / V4L2 / uinput、Windows Media Foundation、macOS VideoToolbox）与网络接口桥接。

```text
┌──────────────────────────────────────────┐          ┌──────────────────────────────┐
│  GPUI UI (--ui / confirm / mirror)       │          │  小米手机 / 平板 (HyperOS)   │
│    │ Store → AppClient ◄── IPC ──►       │          │                              │
│  Daemon / Tray (src/daemon, src/ipc)     │          │  milink / mi_connect_service │
│    ▼                                     │          │                              │
│  Runtime 装配与服务层 (src/runtime,      │          │                              │
│    src/services/*, src/host, src/platform│          │                              │
├──────────────────────────────────────────┤          │                              │
│ interconnect-sdk/crates/interconnect-core│◄─ WLAN ─►│  Xiaomi Account / Cert / D2D │
│    ├─ sdk::InterconnectEngine / Registry │   KCP /  │  UniversalClipboardService   │
│    ├─ wire / auth / identity / discovery │   TCP    │  MiShare / Cast / RemoteFile │
│    ├─ netbus / channel_rpc / p2p / topic │          │  SharedChannel / RingFind    │
│    └─ driver_api::{BleDriver,WifiP2p}    │◄─ BLE ──►│  notifi_trans (通知流转)     │
├──────────────────────────────────────────┤  (GATT)  │  BLE 0xFCC0 / 0xFDAA GATT    │
│ interconnect-driver-{linux,windows,macos}│          │  Lyra Continuity Framework   │
└──────────────────────────────────────────┘          └──────────────────────────────┘
```

---

## 后台驻留与系统集成

在 Linux、Windows 与 macOS 登录桌面上，小米互联遵循多进程轻量驻留策略：

1. **零 GPU 后台守护进程与按需界面**：后台守护进程（`--daemon`）常驻持有互联运行时与系统状态栏/菜单栏托盘，不初始化 GPUI 图形上下文；关闭主窗口时 `--ui` 子进程直接退出释放全部 GUI/GPU 内存，运行时、剪贴板同步与设备连接继续工作，只有托盘“退出”或设置中的“停止并退出”才结束后台进程。登录自启在 Linux / Windows 通过系统自启项、在 macOS 通过 `~/Library/LaunchAgents` 原生 plist 启动 `--daemon`；macOS 下通过 `LSUIElement=true` 保证仅主窗口打开时显示单个 Dock 图标。多实例互斥由后台单实例锁与本地 IPC 保证，后启动的实例只会唤醒已有窗口。
2. **连接自动化**：自动检测网卡和蓝牙状态，完成设备发现、双向认证并保持保活；网络切换或断开时自动重连。
3. **应用进程分组（Linux）**：在支持 systemd 用户会话的环境中，主进程自动注册 `app-com.xiaomi.interconnect-<PID>.scope`，系统监视器会把该进程与它的工作线程统一归入「小米互联」。

---

## 项目结构

```text
xiaomi-interconnect/
├── interconnect-sdk/                   # 互联 SDK，独立 Cargo Workspace
│   ├── Cargo.toml / Cargo.lock         # 独立 Workspace 清单与锁文件
│   ├── crates/
│   │   ├── interconnect-core/          # 协议内核（wire/auth/identity/discovery/netbus/p2p/channel_rpc/sdk/driver_api）
│   │   ├── interconnect-driver-linux/  # Linux 原生 BLE (BlueZ) 与 Wi-Fi P2P (NetworkManager) 驱动
│   │   ├── interconnect-driver-windows/# Windows 原生 BLE (WinRT) 与 Wi-Fi P2P (WLAN API) 驱动
│   │   └── interconnect-driver-macos/  # macOS 原生 BLE (CoreBluetooth) 与 CoreWLAN 网络/热点恢复驱动
│   ├── docs/                           # SDK 架构、可靠性与 BLE 驱动契约文档
│   └── scripts/                        # verify.sh 与 check_dependencies.py
├── src/
│   ├── main.rs                         # 唯一 bin target：多角色入口分流（daemon / --ui / confirm / mirror）
│   ├── paths.rs                        # 数据目录与平台路径解析
│   ├── daemon/                         # 常驻后台守护进程、单实例锁、三端原生托盘与子进程监管
│   ├── ipc/                            # 本地跨进程通信服务端/客户端与订阅桥
│   ├── gpui_app/                       # 桌面前端层 (独立 --ui / 确认窗 GPUI 子进程)
│   │   ├── mod.rs                      # UI 子进程入口、构建一致性校验与 macOS Dock 策略
│   │   ├── workspace.rs / workspace/   # 主工作台状态机、视图分发与快捷键
│   │   ├── assets.rs                   # 图标解析、机型渲染图与头像缓存
│   │   ├── theme.rs                    # 亮/暗色语义色板与主题令牌
│   │   ├── store/                      # 分业务订阅、账号云快照与交互反馈
│   │   ├── components/                 # 基础 UI 组件库
│   │   └── views/                      # 主界面视图与独立弹窗
│   │       ├── clipboard.rs            # 「剪贴板」列表与详情视图
│   │       ├── mishare.rs              # 「小米互传」设备卡片与传输记录视图
│   │       ├── interconnect.rs         # 「设备互联」在线设备视图
│   │       ├── device_detail.rs        # 「设备详情」与查找设备响铃视图
│   │       ├── notifications_view.rs   # 「通知流转」历史记录视图与操作
│   │       ├── remote_files.rs         # 「远程文件」浏览、分类与下载视图
│   │       ├── micloud/                # 「小米云服务」（相册/笔记/待办/查找设备）
│   │       ├── login.rs                # 账号登录与二次验证视图
│   │       ├── control_center/         # 设置中心模态弹窗 (account/general/interconnect/diagnostics/about)
│   │       └── mishare_window/         # 入站接收确认窗 (confirm_window.rs)
│   ├── bootstrap.rs                    # 主实例的运行时装配与依赖注入
│   ├── application_api/                # AppClient、业务接口（含 updater.rs）、模型、错误、订阅与 Unix 兼容入口
│   ├── runtime/                        # 运行时装配、控制面与生命周期中枢
│   │   ├── mod.rs                      # Arc<Runtime> 运行时聚合根
│   │   ├── host_adapter.rs / identity_provider.rs / driver_factory.rs / service_registration.rs
│   │   ├── p2p_services.rs             # 当前代次的 P2P 服务准入、分发与投屏保活策略
│   │   ├── control_plane/              # 服务 API 方法分发器（snapshot / clipboard / mishare / mirror / config_account）
│   │   ├── clipboard_store.rs          # 剪贴板历史入库、去重与防回环
│   │   ├── updater.rs                  # 稳定版 / 预览版更新检查与安装调度
│   │   ├── service_threads.rs / service_events.rs / service_bus.rs
│   │   └── sync/                       # 业务同步调度器 (devices/clipboard_sync/ble_inbound/mishare/ringfind/mirror_cast)
│   ├── services/                       # 互联业务服务层（平行解耦 + 各自适配）
│   │   ├── clipboard/                  # 剪贴板 Topic 编解码/处理器、历史缓存、BLE 协调与虚拟粘贴
│   │   ├── file_transfer/              # 小米互传引擎（KCP/Express/BLE）、流式接收与确认门控
│   │   ├── ringfind/                   # 查找设备响铃信令、BLE 握手与音频播放
│   │   ├── notify_trans/               # 跨端通知流转、AES-GCM 解密与 MiPush 云推送
│   │   ├── mirror/                     # 妙享投屏：Lyra 00070727、miplayService/cast、RTSP/MPEG-TS、media/decoder 与 wgpu_window
│   │   ├── remote_file/                # 远程文件浏览与 DistributedFile 双通道（SMB / HTTP）
│   │   ├── micloud/                    # 小米云服务 API、Passport 登录与相册/笔记/待办/查找
│   │   └── {aiot_action, deviceprofile, handoff, hotspot, kv_sync, messenger, shared_channel, synergy}/
│   ├── continuity/ & src/bluetooth/    # 桌面端过渡会话适配器与对 SDK 协议的重导出边界
│   ├── host/                           # 桌面宿主适配层 (clipboard / storage / notify / credential_vault / cache / logging / updater)
│   └── platform/                       # 桌面媒体与硬件适配 (audio_pipewire / video_vaapi / v4l2_camera / uinput / wifi_p2p 桥)
├── docs/
│   ├── images/                         # README 展示用的脱敏界面截图（不编入二进制）
│   ├── modules/                        # 核心模块与架构重构技术文档（01–14 + 索引）
│   ├── xiaomi_protocol.md              # 逆向协议规范与底层帧格式
│   ├── xiaomi_continuity_wire_invariants.md # 字节级线路不变量规范
│   ├── service_api.md                  # 进程内服务 API 契约
│   └── ui_architecture_and_modal_invariants.md # GPUI 桌面端 UI 架构与模态弹窗规范
├── .github/workflows/                  # CI 与三端 Release / Nightly 自动发布流水线 (release.yml)
├── assets/                             # 源图片、桌面模板、assets/macos/（图标与 Finder Sync 扩展）与 assets/windows/gpui_d3d11_shaders/
├── scripts/                            # 三端打包脚本 (.sh / .ps1)、packaging/ 安装卸载脚本、macOS 开发脚本、check_arch.sh 门禁
├── Cargo.toml / Cargo.lock             # 主应用清单与锁文件（通过 path 依赖 interconnect-sdk/）
├── build.rs                            # 注入 build_id、Windows PE 图标与编译期静态日志目录
├── LICENSE                             # GNU AGPL-3.0-only 开源许可证
├── CONTRIBUTING.md                     # 本开发者与架构指南
└── README.md                           # 面向终端用户的项目主页
```

桌面应用保留单一 bin target（`src/main.rs`）。应用构建使用根目录的 `Cargo.lock`，独立验证 SDK 时使用 `interconnect-sdk/Cargo.lock`。两者共用根目录的 `target/`，运行 `cargo clean` 会同时清理这份共享缓存。升级 SDK 版本时，同步更新应用清单中的版本要求，并运行 `bash scripts/verify.sh`。

---

## 从源码构建与打包

### 1. 系统依赖（首次准备）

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
# Build Tools for Visual Studio（含 Windows SDK）由 rustup 提示安装，无需额外系统库
```

macOS（macOS 13.0+）：

```bash
# 安装 Xcode（或 Command Line Tools，含 swiftc / actool / codesign / hdiutil，用于编译 Finder Sync 访达扩展与组装 .app / .dmg）
xcode-select --install
rustup default stable
```

### 2. 常用开发、验证与打包命令

仓库根目录就是 crate 根目录，直接使用 `cargo`，无中间层封装：

| 命令 | 描述 |
| :--- | :--- |
| `cargo build --release` | 编译单二进制可执行文件（守护进程 + 托盘 + 按需 UI / 确认窗 / 投屏窗子进程） |
| `cargo run` | 编译并启动客户端（Debug，默认日志等级为 INFO） |
| `cargo run -- --daemon` | 以静默后台守护模式运行（兼容 `--hidden`；零 GPU 占用常驻托盘，不自动弹出主窗口） |
| `cargo test --bin xiaomi_interconnect` | 运行桌面主仓全部内联测试与架构回归测试 |
| `bash scripts/verify.sh` | 运行架构检查、公共依赖版本检查、应用测试和 SDK 独立验证 |
| `./scripts/check_arch.sh` | 执行全仓架构防回退静态门禁检查 |
| `bash interconnect-sdk/scripts/verify.sh` | 验证互联 SDK 的 Core 编译、可选 feature、依赖图与平台驱动 |
| `cargo clean` | 清理编译产物 |
| `./scripts/package_release.sh` | Linux x86_64 / ARM64 原生打包，自动选择宿主架构 |
| `bash scripts/packaging/test_linux_target.sh` | 检查 Linux 原生与交叉打包的架构、工具选择及 ELF 校验 |
| `scripts/package_release.ps1` | Windows 原生发布流水线 → `dist/*.zip` |
| `./scripts/package_release_win.sh` | Unix 宿主机交叉编译 Windows 发布流水线 → `dist/*.zip`（含 PE 图标校验） |
| `./scripts/package_release_macos.sh` | macOS 发布流水线 → `dist/`（`.app` / `.dmg` / `.zip`，支持 `--arch arm64 \| x86_64`） |
| `./scripts/dev_ui.sh` / `./scripts/dev_install_macos.sh` | macOS 开发快捷调试 UI（免打包挂载已有后台）与原地更新 `/Applications` 应用包 |

### 3. 本地发布包产物 (`dist/`)

执行对应平台的打包脚本后，会在 `dist/` 目录生成安装包与 `.sha256` 校验文件：

- **macOS**：`dist/xiaomi-interconnect-<版本>-macos-<arm64|x86_64>.dmg` 与 `.zip`（内置 Finder Sync 访达扩展）。
- **Windows**：`dist/xiaomi-interconnect-<版本>-windows-x64.zip`（单文件 `xiaomi_interconnect.exe`，图片资源与 PE 图标均已内嵌）。
- **Linux**：
  - `dist/xiaomi-interconnect-*.AppImage` 为可选单文件便携版，`chmod +x` 后运行。打包脚本优先使用 `PATH` 中的 `appimagetool`，否则按宿主架构下载并缓存。工具或目标运行时不可用时仍可获得下列两种包。
  - `dist/xiaomi-interconnect-*.deb` 用于系统级安装。在 `dist/` 中选择与本机架构匹配的文件，用 `sudo apt install ./文件名.deb` 安装。
  - `dist/xiaomi-interconnect-*.tar.gz`：解压后执行 `./install.sh`（单用户安装至 `~/.local/opt/xiaomi-interconnect`），卸载执行 `~/.local/opt/xiaomi-interconnect/uninstall.sh`。

#### Linux ARM64 交叉打包

在 x86_64 Linux 上，先按 [Release 工作流的 Linux 交叉构建步骤](.github/workflows/release.yml) 准备 `gcc-aarch64-linux-gnu`、对应的 binutils 和包含 ARM64 开发库的 Debian 目标根目录。交叉工具链和目标库都要配置，单独添加 Rust 目标不足以链接桌面依赖。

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

---

## 调试、门禁与手工回归验证

在客户端「设置 → 诊断 → 运行日志」可查看近期事件，点击「追踪」可按同一次操作筛选多个进程的记录。复现问题前可将「写入」调为 `DEBUG`，完成后切回「自动」。在诊断页点击「导出诊断包」并选择目录，即可获得脱敏的 `.json.gz` 文件。日志保留、脱敏范围与限制见[日志与诊断](docs/modules/14_logging_and_diagnostics.md)。

```bash
# 编译发布二进制
cargo build --release --bin xiaomi_interconnect

# 写入等级为「自动」时，进程启动后按 RUST_LOG 过滤文件日志
RUST_LOG=info cargo run --bin xiaomi_interconnect

# 同时验证应用与 SDK
bash scripts/verify.sh
```

> 自动化测试覆盖协议不变量、Mock 硬件与双 Engine 回环。跨设备兼容性见[真机联调记录](docs/modules/10_sdk_migration.md)。

### 手工验证步骤

1. 登录小米账号并完成二次验证，确认设备证书注册成功（「设置 → 关于」可查看 `build_id`）。
2. 在「设备互联」视图确认手机以 `Wi-Fi + 蓝牙` 或 `蓝牙` 出现，屏幕亮灭状态随手机操作变化。
3. 复制文本/图片，确认「剪贴板」历史即时新增；在手机上复制，确认桌面端同步。
4. 拖放文件到「小米互传」设备卡片，确认传输记录从 `transferring` 转为完成。
5. 在设备详情页点击「响铃查找」，确认手机发声；点击「停止响铃」结束。

---

## 代码与文档贡献规范

提交 Pull Request 前，请确认遵守以下基本约束：

1. **通过静态门禁与验证脚本**：提交前运行 `./scripts/check_arch.sh` 与 `bash scripts/verify.sh`，确保不破坏分层单向依赖、设计令牌收口与单源状态边界。
2. **使用中文编写契约注释**：新增或修改的源码及文档注释使用中文，聚焦模块职责、对外契约、不变量与边界条件。
3. **严禁提交任何真实设备与个人信息**：源码、测试、注释、文档与界面截图中禁止出现真实测试设备的身份标识或专有参数（真实短 ID、DID、MAC、IP、内部 SKU、个人昵称或本地路径）；示例与截图统一使用中性占位值（实测兼容性说明最多只允许提及公开的市场型号名称）。

---

## 深度技术文档导航

- [核心模块技术实现文档集 (`docs/modules/README.md`)](docs/modules/README.md)
- [跨平台互联 SDK 文档 (`interconnect-sdk/README.md`)](interconnect-sdk/README.md)
- [小米连续性底层协议逆向规范 (`docs/xiaomi_protocol.md`)](docs/xiaomi_protocol.md)
- [小米连续性线路不变量规范 (`docs/xiaomi_continuity_wire_invariants.md`)](docs/xiaomi_continuity_wire_invariants.md)
- [进程内服务 API 契约 (`docs/service_api.md`)](docs/service_api.md)
- [GPUI 桌面端 UI 架构与模态弹窗规范 (`docs/ui_architecture_and_modal_invariants.md`)](docs/ui_architecture_and_modal_invariants.md)
