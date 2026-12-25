# 小米互联 (Xiaomi Interconnect) — 跨设备剪贴板与隔空互传服务

在 Linux、Windows 与 macOS 上原生实现小米澎湃互联（`com.milink.service` / `com.xiaomi.mi_connect_service` / `com.miui.mishare.connectivity`）协议栈。

**电脑作为同账号对等设备加入小米互联网络，无需手机安装第三方 App、无需开启 USB 调试（ADB），即可与小米手机/平板实现双向跨端剪贴板同步、小米互传（MiShare）、设备状态感知、响铃查找、手机通知流转与妙享投屏。**

当前发布版本：`v0.1.0`，支持 Linux x64、Windows x64 与 macOS（Apple Silicon `arm64` / Intel `x86_64`）。

> **免责声明**：本项目为社区独立开发的跨平台协议互操作客户端，非小米官方产品，与小米集团无隶属或背书关系。请勿用于任何违反当地法律法规或服务条款的用途。

---

## 核心特性

### 1. 原生 GPUI 桌面客户端 (`xiaomi_interconnect`)
- **多角色单二进制与零 GPU 常驻后台**：常驻后台守护进程（`--daemon`）不初始化 GPUI 与 GPU 图形上下文，仅维持互联运行时、本地 IPC 与系统托盘；主工作台（`--ui`）、入站接收确认窗（`--mishare-confirm`）与独立投屏窗（`--mirror-window`）按需作为独立子进程拉起，关闭窗口即彻底退出并释放图形内存。macOS 下仅主界面打开期间显示单个 Dock 图标，后台与辅助窗口保持 `Accessory`。
- **高帧率现代桌面体验**：基于纯 Rust + GPUI 构建，支持跟随系统深浅色主题无缝切换、CSD 客户端无边框圆角阴影与 8 向窗口平滑缩放。
- **中心对称窗口过渡**：未登录时以 `360×490` 紧凑登录窗居中呈现；登录成功后以窗口中心为原点平滑展开为 `980×680` 主工作台。
- **安全登录与 2FA 二次验证**：支持凭据记住、密码明暗文切换、输入框自动屏蔽中文输入法/非 ASCII 字符干扰、二次验证直达验证码框、服务端 `data.wt` 冷却倒计时同步与在线一键重发。
- **规范化 UI 架构与模态设计**：
  - 基础组件库位于 `src/gpui_app/components/`，遵循单文件单组件职责划分（`button`、`badge`、`card`、`checkbox`、`popover`、`row`、`section`、`segmented`、`switch`、`text_input`、`tile_map` 等），色彩令牌统一收口于 `src/gpui_app/theme.rs`。
  - 遵循 [**《GPUI 桌面端 UI 架构与模态弹窗设计规范》**](docs/ui_architecture_and_modal_invariants.md)，实现底层业务路由与模态浮层（`resolve_effective_view_mode`）严格正交解耦，弹窗开启时保留完整导航栈上下文，全局 Escape 键实施严格的 LIFO 退栈。
  - 消除多余容器嵌套，文件类型图标与卡片底色自然相融，视觉通透干净。

### 2. 双通道跨端剪贴板 (`WLAN KCP + BLE 5.0 GATT`)
- **局域网 Wi-Fi 通道**：通过 `_lyra-mdns._udp.local.` 自动发现同账号设备，基于 X.509 证书链与 D2D 协商密钥建立安全会话，在 `com.milink.service:universalClipboard` / `MessageCenter` 通道实现文本、富文本 HTML 与图片文件的实时双向同步。
- **蓝牙低功耗通道 (BLE)**：支持 `0xFCC0`（HyperOS BLE 5.0 扩展广播）与 `0xFDAA` 加密广播唤醒；手机 Wi-Fi 关闭时，短文本由广播 A2 内联送达，广播标记需拉取的长文本则按其中的 sequence/item/MIME 通过 `universalClipboard` GATT 直接请求正文。Windows + K60 Pro 已通过 BLE GATT 接收 20,812 字节，并在手机 Wi-Fi 关闭时验证 161 字节（2026-11）；其他机型尚待验证，详见 [`docs/modules/01_clipboard_sync.md`](docs/modules/01_clipboard_sync.md)。
- **MIME 映射与格式支持**：覆盖 243 项标准 MIME 类型，支持按需延迟拉取大文本、图片缩略图及附件。

### 3. 小米互传 (`MiShare`)
- **三级自适应智能路由**：
  - **同局域网 Wi-Fi**：优先走 Wi-Fi KCP 高速通道（10~30+ MB/s）或 ExpressChannel TCP；
  - **脱机 / 跨网段**：自动协商 Wi-Fi P2P (Direct) 直连热点高速传输，或回退至 **BLE GATT 蓝牙代理通道**（采用 ATT `WriteOp::Request` 逐包硬件确认流控，两端传输进度 1:1 严格对齐）。
- **多样化投送交互**：
  - 支持拖拽文件至设备卡片、点击设备卡片选择文件发送（Linux / Windows / macOS），macOS 内置 **Finder Sync 访达右键快捷发送扩展**；
  - 发送进度在「小米互传」视图内实时展示；未知或未授权设备接收需通过显式确认小窗（`--mishare-confirm`），默认策略严格拒收未确认的入站请求。
- **MacBook 独立设备身份与安全网络策略**：支持在设置中申请并切换 MacBook 独立设备身份（类型 `14`），默认优先局域网、禁止自动切换 Wi-Fi；macOS 下同网及手机个人热点双向互传已实测通过（无热点 BLE 直连异网互传未通过，详见 [`docs/modules/13_macbook_identity.md`](docs/modules/13_macbook_identity.md)）。
- **可交互桌面通知**：点击发送中/发送完成系统通知可唤起或置顶主窗口，并在「小米互传」视图查看实时传输任务；点击接收完成通知可一键打开接收文件所在文件夹。

### 4. 跨端通知流转 (`notifi_trans`)
- **端到端原生流转**：已在 K90 Pro Max / HyperOS 4 真机验证通过。实现 `exc_key → key_callback → ack_key → sub → sub_callback` 握手协商与 AES-256-GCM 加密字段解密，手机收到短信、验证码或应用消息时自动流转至桌面。
- **智能过滤媒体播放控制**：默认过滤 Android `category=transport` 媒体播放通知，避免播放、暂停或切歌锁屏时频繁打扰；不计入历史，加载时自动剔除历史媒体项，仅正常流转即时消息与业务提醒。
- **智能应用图标解析**：
  - 自动提取通知中的 Android 应用包名，后台异步查询小米应用商店标准高清图标并展示在「通知流转」历史列表与桌面横幅弹窗中；
  - 图标本地持久化缓存 30 天，无缓存时不阻塞消息流转，提供优雅的首字占位；
  - 图标查询仅使用应用包名，绝不外发通知正文或用户身份凭据。
- **体验优化**：自动抑制重复通知，桌面提醒支持一键复制验证码、复制全文。

### 5. 设备互联、投屏反控、远程文件与云服务
- **设备拓扑与在线能力**：实时展示同账号在线设备的连接媒介（`Wi-Fi + 蓝牙` / `蓝牙`）、Wi-Fi SSID、局域网 IP、机型渲染图及已就绪能力标签；MacBook 模式下支持扫码组网二维码入口与手机个人热点联动恢复原网。
- **妙享投屏与反向控制 (`mirror`)**：实现 Lyra `00070727` 广播、`miplayService` / `cast` 信令、WFD RTSP M1–M7、MPEG-2 TS 解复用、反向控制与独立 `wgpu` 硬件渲染窗口（`--mirror-window`）；MacBook 身份下同网投屏与触控反控已在 Xiaomi 17 真机实测通过，详见 [`docs/modules/06_screen_mirroring.md`](docs/modules/06_screen_mirroring.md) 与 [`docs/modules/13_macbook_identity.md`](docs/modules/13_macbook_identity.md)。
- **屏幕状态与双向响铃 (`deviceprofile` / `ringfind`)**：屏幕亮灭状态经 NetBus `ChangeNotify` / 同步帧推送实时显示；`ringfind` 支持 KCP 与 BLE GATT 双通道向手机下发查找预警音。
- **远程文件浏览 (`DistributedFile`)**：支持桌面端浏览、预览和下载手机相册、文档与分类文件。
- **小米云服务集成 (`micloud`)**：支持同步查看云端相册、笔记、待办与查找设备位置地图。

---

## 架构概览（桌面应用 + 独立互联 SDK Workspace）

桌面应用和[互联 SDK](interconnect-sdk/README.md) 由同一 Git 仓库管理。应用位于 `src/`，通过 Cargo 路径依赖接入 `interconnect-sdk/` 下的独立 Workspace。[`scripts/check_arch.sh`](scripts/check_arch.sh) 和 SDK 依赖检查负责验证单向依赖。

1. **多角色单二进制、守护进程与前端层 (`src/main.rs`、`src/daemon/`、`src/ipc/`、`src/gpui_app/`)**：
   - `ProcessRole` 在 `main()` 最早阶段分流 5 种启动角色：`LaunchOrActivate`（默认入口：唤醒已有后台或成为后台并拉起 `--ui`）、`DaemonOnly`（`--daemon` / `--hidden` 静默常驻后台与原生托盘，零 GPUI/GPU 依赖）、`Ui`（`--ui` 独立主界面子进程）、`MishareConfirm`（`--mishare-confirm` 入站接收确认弹窗）与 `MirrorWindow`（`--mirror-window` 独立投屏渲染窗口）。
   - UI 子进程通过本地 IPC 与 [Application API](docs/modules/12_application_api.md) 的 `AppClient` 按业务域订阅 `Store`；关闭主窗口后 `--ui` 进程直接退出释放图形资源，常驻后台继续维持连接与托盘。
2. **运行时装配与控制面 (`src/runtime/`)**：
   - **守护进程独占运行时**：常驻后台进程独占 `Arc<Runtime>`，集中实现 SDK 所需的 `HostAdapter`、`IdentityProvider`、`DriverFactory`、`ServiceRegistration`（含电脑/平板与 MacBook 独立身份切换 `device_profile`）与 `control_plane/`，负责生命周期管理与全局快照聚合。
   - 入站与控制线程和业务通道经强类型总线交换事件与命令，`services/` 不反向查询全局 `Runtime` 单例。
3. **互联业务服务层 (`src/services/`)**：
   - 15 个业务域平行解耦：`clipboard/`、`file_transfer/`、`mirror/`、`remote_file/`、`ringfind/`、`notify_trans/`、`micloud/` 等；各自持有自身的协议适配器与 `ble_gatt.rs`，通过 SDK `ServiceRegistry`、`TopicRegistry` 与流式/RPC 通道接入互联能力。
4. **跨平台互联 SDK (`interconnect-sdk/crates/`)**：
   - **`interconnect-core`**：零 UI、零业务、零硬件库依赖的纯协议与会话内核，提供 `InterconnectEngine`、设备发现（mDNS）、证书与 D2D 认证、KCP / P2P 协商、Channel RPC / Stream、`MessageCenter` Topic 与 BLE/P2P 驱动契约（`driver_api`）。
   - **`interconnect-driver-linux` / `interconnect-driver-windows` / `interconnect-driver-macos`**：通过实现 `BleDriver`、`WifiP2pDriver`、`GattLink` 与网络状态接口，封装各自平台的 BlueZ D-Bus / NetworkManager、WinRT BLE / WLAN API 与 macOS CoreBluetooth / CoreWLAN 原生细节。
5. **系统宿主与媒体平台层 (`src/host/` & `src/platform/`)**：
   - `host/` 封装桌面剪贴板监听（arboard）、SQLite 历史库、三端系统凭据保管（Linux Secret Service / Windows DPAPI / macOS Keychain）、编译期静态目录脱敏日志与诊断导出（`host/logging/`）、系统通知、图标与机型图缓存（共享 `async_rt`/`atomic_file`/`clock` 直接复用 SDK 中立底座）；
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

## 构建与安装

普通克隆即可获取应用和 SDK 源码。仓库内两者共用根目录的 `target/`，Cargo 会按目标平台、构建配置和 feature 区分产物。运行 `cargo clean` 会同时清理这份共享缓存。

### 1. 系统依赖（首次准备）

Linux（Debian/Ubuntu）：

```bash
sudo apt install -y libx11-dev libxfixes-dev libxrandr-dev libxtst-dev \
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

### 2. 常用命令

仓库根目录就是 crate 根目录，直接用 cargo，无中间层封装：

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
| `./scripts/package_release.sh` | Linux 发布流水线 → `dist/`（tar.gz / deb / AppImage） |
| `scripts/package_release.ps1` | Windows 发布流水线 → `dist/*.zip` |
| `./scripts/package_release_macos.sh` | macOS 发布流水线 → `dist/`（`.app` / `.dmg` / `.zip`，支持 `--arch arm64 \| x86_64`） |
| `./scripts/dev_ui.sh` / `./scripts/dev_install_macos.sh` | macOS 开发快捷调试 UI（免打包挂载已有后台）与原地更新 `/Applications` 应用包 |

### 3. 发布包类型与安装方式 (`dist/`)

Linux 执行 `./scripts/package_release.sh`，Windows 执行 `powershell -ExecutionPolicy Bypass -File scripts/package_release.ps1`，macOS 执行 `./scripts/package_release_macos.sh`（可选 `--arch arm64` 或 `--arch x86_64`）。

macOS 生成 `dist/xiaomi-interconnect-<版本>-macos-<arm64|x86_64>.dmg` 与 `.zip`：

- 打开 `.dmg` 将 `XiaomiInterconnect.app` 拖入「应用程序（`/Applications`）」即可运行（内置 Finder Sync 访达右键发送扩展）。
- 社区未公证构建首次打开如遇 Gatekeeper 安全提示，可在「系统设置 → 隐私与安全性」中点击「仍要打开」，或执行：
  ```bash
  xattr -cr /Applications/XiaomiInterconnect.app
  ```

Windows 生成 `dist/xiaomi-interconnect-<版本>-windows-x64.zip`，解压即用（单个 `xiaomi_interconnect.exe`，图片资源已内嵌）。

Linux 在 `dist/` 目录下生成：

- **AppImage 单文件便携版（推荐）**：  
  无需 root 权限，任意现代 Linux 发行版赋予执行权限后双击即可运行：
  ```bash
  chmod +x dist/xiaomi-interconnect-*.AppImage
  ./dist/xiaomi-interconnect-*.AppImage
  ```
- **Debian / Ubuntu 原生包 (`.deb`)**：  
  适合系统级标准化安装：
  ```bash
  sudo dpkg -i dist/xiaomi-interconnect-*.deb
  ```
- **便携归档包 (`.tar.gz`) 与单用户安装**：  
  解压对应目录后运行安装脚本（无需 `sudo`），自动部署至 `~/.local/opt/xiaomi-interconnect` 并配置开机自启和桌面入口：
  ```bash
  ./dist/xiaomi-interconnect-*/install.sh
  ```
  需要卸载时直接执行：
  ```bash
  ~/.local/opt/xiaomi-interconnect/uninstall.sh
  ```

---

## 后台驻留与系统集成

在 Linux、Windows 与 macOS 登录桌面上，小米互联遵循多进程轻量驻留策略：

1. **零 GPU 后台守护进程与按需界面**：后台守护进程（`--daemon`）常驻持有互联运行时与系统状态栏/菜单栏托盘，不初始化 GPUI 图形上下文；关闭主窗口时 `--ui` 子进程直接退出释放全部 GUI/GPU 内存，运行时、剪贴板同步与设备连接继续工作，只有托盘“退出”或设置中的“停止并退出”才结束后台进程。登录自启在 Linux / Windows 通过系统自启项、在 macOS 通过 `~/Library/LaunchAgents` 原生 plist 启动 `--daemon`；macOS 下仅主窗口打开时显示单个 Dock 图标。多实例互斥由后台单实例锁与本地 IPC 保证，后启动的实例只会唤醒已有窗口。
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
│   ├── docs/                           # SDK 架构与 BLE 驱动契约文档
│   └── scripts/                        # verify.sh 与 check_dependencies.py
├── src/
│   ├── main.rs                         # 唯一 bin target：多角色入口分流（daemon / --ui / confirm / mirror）
│   ├── paths.rs                        # 数据目录与平台路径解析
│   ├── daemon/                         # 常驻后台守护进程、单实例锁、三端原生托盘与子进程监管
│   ├── ipc/                            # 本地跨进程通信服务端/客户端与订阅桥
│   ├── gpui_app/                       # ★ 1. 桌面前端层 (独立 --ui / 确认窗 GPUI 子进程)
│   │   ├── mod.rs                      # UI 子进程入口、构建一致性校验与 macOS Dock 策略
│   │   ├── workspace.rs / workspace/   # 主工作台状态机、视图分发与快捷键
│   │   ├── assets.rs                   # 图标解析、机型渲染图与头像缓存
│   │   ├── theme.rs                    # 亮/暗色语义色板与主题令牌（唯一颜色数据源）
│   │   ├── store/                      # 分业务订阅、账号云快照与交互反馈
│   │   ├── components/                 # 基础 UI 组件库 (button/badge/card/checkbox/focus/popover/row/scroll/section/segmented/switch/text_input/tile_map)
│   │   └── views/                      # 主界面视图与独立弹窗
│   │   │   ├── clipboard.rs            # 「剪贴板」列表与详情视图
│   │   │   ├── mishare.rs              # 「小米互传」设备卡片与传输记录视图
│   │   │   ├── interconnect.rs         # 「设备互联」在线设备视图
│   │   │   ├── device_detail.rs        # 「设备详情」与查找设备响铃视图
│   │   │   ├── notifications_view.rs   # 「通知流转」历史记录视图与操作
│   │   │   ├── remote_files.rs         # 「远程文件」浏览、分类与下载视图
│   │   │   ├── micloud/                # 「小米云服务」（相册/笔记/待办/查找设备）
│   │   │   ├── login.rs                # 账号登录与二次验证视图
│   │   │   ├── control_center/         # 设置中心模态弹窗 (account/general/interconnect/diagnostics/about)
│   │   │   └── mishare_window/         # 入站接收确认窗 (confirm_window.rs)
│   ├── bootstrap.rs                    # 主实例的运行时装配与依赖注入
│   ├── application_api/                # AppClient、业务接口、模型、错误、订阅与 Unix 兼容入口
│   ├── runtime/                        # ★ 2. 运行时装配、控制面与生命周期中枢
│   │   ├── mod.rs                      # Arc<Runtime> 运行时聚合根
│   │   ├── host_adapter.rs / identity_provider.rs / driver_factory.rs / service_registration.rs
│   │   ├── p2p_services.rs             # 当前代次的 P2P 服务准入、分发与投屏保活策略
│   │   ├── control_plane/              # 服务 API 方法分发器（snapshot / clipboard / mishare / mirror / config_account）
│   │   ├── clipboard_store.rs          # 剪贴板历史入库、去重与防回环
│   │   ├── service_threads.rs / service_events.rs / service_bus.rs
│   │   └── sync/                       # 业务同步调度器 (devices/clipboard_sync/ble_inbound/mishare/ringfind/mirror_cast)
│   ├── services/                       # ★ 3. 互联业务服务层（平行解耦 + 各自适配）
│   │   ├── clipboard/                  # 剪贴板 Topic 编解码/处理器、历史缓存、BLE 协调与虚拟粘贴
│   │   ├── file_transfer/              # 小米互传引擎（KCP/Express/BLE）、流式接收与确认门控
│   │   ├── ringfind/                   # 查找设备响铃信令、BLE 握手与音频播放
│   │   ├── notify_trans/               # 跨端通知流转、AES-GCM 解密与 MiPush 云推送
│   │   ├── mirror/                     # 妙享投屏：Lyra 00070727、miplayService/cast、RTSP/MPEG-TS、media/decoder 与 wgpu_window
│   │   ├── remote_file/                # 远程文件浏览与 DistributedFile 双通道（SMB / HTTP）
│   │   ├── micloud/                    # 小米云服务 API、Passport 登录与相册/笔记/待办/查找
│   │   └── {aiot_action, deviceprofile, handoff, hotspot, kv_sync, messenger, shared_channel, synergy}/
│   ├── continuity/ & src/bluetooth/    # 桌面端过渡会话适配器与对 SDK 协议的重导出边界
│   ├── host/                           # ★ 4. 桌面宿主适配层 (clipboard / storage / notify / credential_vault / cache)
│   └── platform/                       # ★ 5. 桌面媒体与硬件适配 (audio_pipewire / video_vaapi / v4l2_camera / uinput / wifi_p2p 桥)
├── docs/
│   ├── modules/                        # ★ 核心模块与架构重构技术文档（01–14 + 索引）
│   ├── xiaomi_protocol.md              # 逆向协议规范与底层帧格式
│   ├── xiaomi_continuity_wire_invariants.md # 字节级线路不变量规范
│   ├── service_api.md                  # 进程内服务 API 契约
│   └── ui_architecture_and_modal_invariants.md # GPUI 桌面端 UI 架构与模态弹窗规范
├── Cargo.toml / Cargo.lock             # 主应用清单与锁文件（通过 path 依赖 interconnect-sdk/）
├── LICENSE                             # GNU AGPL-3.0-only 开源许可证
├── build.rs                            # 注入 build_id、git revision 与编译期静态日志目录
├── assets/                             # 源图片、桌面模板与 assets/macos/（macOS 图标与 Finder Sync 扩展）；assets/images 编译期内嵌到二进制
├── scripts/                            # 三端打包脚本 (.sh / .ps1)、packaging/ Linux 安装卸载脚本、macOS 开发脚本、check_arch.sh 门禁与图标渲染
└── README.md
```

桌面应用保留单一 bin target（`src/main.rs`）。应用构建使用根目录的 `Cargo.lock`，独立验证 SDK 时使用 `interconnect-sdk/Cargo.lock`。升级 SDK 版本时，同步更新应用清单中的版本要求，并运行 `bash scripts/verify.sh`。

---

## 功能与协议支持状态

### 已就绪与活跃能力

| 模块 | 状态 | 详细说明与文档链接 |
| :--- | :---: | :--- |
| **GPUI 原生桌面 UI** | ✅ | 主工作台、登录/2FA、设置中心模态弹窗（含诊断页）、独立互传小窗与模块化组件库（详见 [设计规范](docs/ui_architecture_and_modal_invariants.md)） |
| **Xiaomi Account 登录与 2FA** | ✅ | Passport/STS 令牌签发、记住密码、验证码冷却倒计时与在线重发 |
| **设备证书注册与同账号信任** | ✅ | CSR 证书签发、X.509 校验、AuthType4 → AccountPairType4 握手与 D2D 密钥落盘（详见 [模块 04 文档](docs/modules/04_discovery_and_auth.md)） |
| **mDNS 与 BLE 双模发现** | ✅ | `_lyra-mdns._udp.local.` 局域网探测 + `0xFCC0` / `0xFDAA` 蓝牙低功耗广播（详见 [模块 04 文档](docs/modules/04_discovery_and_auth.md)） |
| **双向剪贴板同步** | ✅ | WLAN `MessageCenter` 实时推送 + BLE GATT 加密拉取；支持文本、HTML、图片与文件（详见 [模块 01 文档](docs/modules/01_clipboard_sync.md)） |
| **小米互传 (MiShare)** | ✅ | 局域网 KCP / Express TCP、Wi-Fi P2P 直连（Linux；Windows 后端已实现待 GO 实测）、BLE GATT 通道；macOS 同网与手机个人热点双向互传已实测（无热点 BLE 直连异网互传未通过，默认优先局域网、禁止自动切网，详见 [模块 02 文档](docs/modules/02_mishare_file_transfer.md) 与 [模块 13 文档](docs/modules/13_macbook_identity.md)） |
| **MacBook 独立设备身份与网络保护** | ✅ | 独立类型 `14` 证书申请与档案隔离、默认不自动切网策略、扫码组网二维码与手机个人热点恢复原网（详见 [模块 13 文档](docs/modules/13_macbook_identity.md)） |
| **屏幕状态同步与双向响铃** | ✅ | 屏幕亮灭状态经 NetBus 同步帧推送，`deviceprofile` 提供电量与充电状态；`ringfind` 双向响铃查找（详见 [模块 05 文档](docs/modules/05_device_status_and_ringfind.md)） |
| **跨端通知流转 (`notifi_trans`)** | ✅ | 局域网 Topic 握手解密 + 小米云端 MiPush Slim XMPP 推送双通道；集成应用图标解析与桌面提醒（详见 [模块 03 文档](docs/modules/03_notification_relay.md)） |
| **跨进程脱敏日志与诊断导出** | ✅ | 编译期静态文案目录、按追踪号跨进程检索与 `.json.gz` 脱敏诊断包导出（详见 [模块 14 文档](docs/modules/14_logging_and_diagnostics.md)） |
| **远程文件与小米云服务** | ⚠️ | 远程文件双通道浏览（`DistributedFile`）及小米云相册/笔记/待办/查找；跨机型兼容性持续验证中 |
| **本地历史与生命周期管理** | ✅ | SQLite 持久化存储、收藏置顶、保留周期设置与临时免记录模式 |
### 实验性能力 / 仅协议桩

| 能力名称 | 对应协议 / 服务 | 当前状态 | 说明 |
| :--- | :--- | :---: | :--- |
| **妙享投屏** | `cast` (`miplayService` / `cast`) | ⚠️ | 已完成 Lyra `00070727` 广播、`miplayService` 信令、WFD RTSP M1–M7、MPEG-2 TS 解复用、反向控制与独立 `wgpu` 渲染窗口；MacBook 身份下同网投屏播放与反向触控已在真机实测通过，跨平台/多机型兼容与主工作台收口持续完善中（详见 [模块 06 文档](docs/modules/06_screen_mirroring.md) 与 [模块 13 文档](docs/modules/13_macbook_identity.md)） |
| **应用接续** | `miHandoff` | ❌ | `services/handoff/` 仅含 Protobuf 消息结构与基础拦截，尚未接入真实系统接续 |
| **键鼠共享** | `synergy` | ❌ | 仅包含 Android KeyEvent 与 `/dev/uinput` 映射雏形，未实现边缘穿越捕获 |
| **跨端相机** | `cameraCommand` / `cameraPreviewService` | ❌ | 仅封装 `v4l2loopback` 节点写入，未实现相机控制握手与 H.264/RTP 视频流接收 |
| **通话流转** | `relayPhoneCall` | ❌ | 仅声明服务名与 Topic ID，无通话控制信令与双向音频流传输实现 |
| **网络协同** | `networkRelay` | ❌ | 仅保留服务名识别，桌面端未实现热点接管与移动数据共享同步 |

---

## 调试、门禁与测试验证

在「设置 → 诊断 → 运行日志」查看近期事件。点击「追踪」可按同一次操作筛选多个进程的记录。复现问题前可将「写入」调为 DEBUG，完成后切回「自动」。在诊断页点击「导出诊断包」并选择目录，即可获得脱敏的 `.json.gz` 文件。日志保留、脱敏范围与限制见[日志与诊断](docs/modules/14_logging_and_diagnostics.md)。

```bash
# 编译发布二进制
cargo build --release --bin xiaomi_interconnect

# 写入等级为「自动」时，进程启动后按 RUST_LOG 过滤文件日志
RUST_LOG=info cargo run --bin xiaomi_interconnect

# 同时验证应用与 SDK
bash scripts/verify.sh
```

> 自动化测试覆盖协议不变量、Mock 硬件与双 Engine 回环。跨设备兼容性见[真机联调记录](docs/modules/10_sdk_migration.md)。

手工验证步骤：

1. 登录小米账号并完成二次验证，确认设备证书注册成功（「设置 → 关于」可查看 `build_id`）。
2. 在「设备互联」视图确认手机以 `Wi-Fi + 蓝牙` 或 `蓝牙` 出现，屏幕亮灭状态随手机操作变化。
3. 复制文本/图片，确认「剪贴板」历史即时新增；在手机上复制，确认桌面端同步。
4. 拖放文件到「小米互传」设备卡片，确认传输记录从 `transferring` 转为完成。
5. 在设备详情页点击「响铃查找」，确认手机发声；点击「停止响铃」结束。

详细的协议逆向记录与帧规范请参考 [`docs/xiaomi_protocol.md`](docs/xiaomi_protocol.md)。

---

## 开源许可证

本项目（含桌面客户端与 [`interconnect-sdk`](interconnect-sdk/README.md)）基于 [**GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**](LICENSE) 开源发布。仓库内的交叉编译着色器补丁目录 `gpui_windows_patch/` 保留上游 GPUI 的 `Apache-2.0` 许可。
