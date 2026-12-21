# 小米互联 (Xiaomi Interconnect) — 跨设备剪贴板与隔空互传服务

在 Linux 与 Windows 上原生实现小米澎湃互联（`com.milink.service` / `com.xiaomi.mi_connect_service` / `com.miui.mishare.connectivity`）协议栈。

**电脑作为同账号对等设备加入小米互联网络，无需手机安装第三方 App、无需开启 USB 调试（ADB），即可与小米手机/平板实现双向跨端剪贴板同步、小米互传（MiShare）、设备状态感知、响铃查找与手机通知流转。**

当前发布版本：`v0.1.10`，支持 Linux 与 Windows x64。

---

## 核心特性

### 1. 原生 GPUI 桌面客户端 (`xiaomi_interconnect`)
- **高帧率现代桌面体验**：基于纯 Rust + GPUI 构建，支持跟随系统深浅色主题无缝切换、CSD 客户端无边框圆角阴影与 8 向窗口平滑缩放。
- **中心对称窗口过渡**：未登录时以 `360×490` 紧凑登录窗居中呈现；登录成功后以窗口中心为原点平滑展开为 `980×680` 主工作台。
- **安全登录与 2FA 二次验证**：支持凭据记住、密码明暗文切换、输入框自动屏蔽中文输入法/非 ASCII 字符干扰、二次验证直达验证码框、服务端 `data.wt` 冷却倒计时同步与在线一键重发。
- **规范化 UI 架构与模态设计**：
  - 基础组件库位于 `src/gpui_app/components/`，遵循单文件单组件职责划分（`button`、`badge`、`card`、`section`、`row`、`switch`、`text_input` 等）。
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
  - 支持拖拽文件至设备卡片、点击设备卡片选择文件发送（Linux / Windows）；
  - 发送进度在「小米互传」视图内实时展示；未登记身份的首次接收会弹出独立确认小窗（`--mishare-confirm`），已登记身份自动接收。
- **可交互桌面通知**：点击发送中/发送完成系统通知可唤起或置顶主窗口，并在「小米互传」视图查看实时传输任务；点击接收完成通知可一键打开接收文件所在文件夹。

### 4. 跨端通知流转 (`notifi_trans`)
- **端到端原生流转**：已在 K90 Pro Max / HyperOS 4 真机验证通过。实现 `exc_key → key_callback → ack_key → sub → sub_callback` 握手协商与 AES-256-GCM 加密字段解密，手机收到短信、验证码或应用消息时自动流转至桌面。
- **智能过滤媒体播放控制**：默认过滤 Android `category=transport` 媒体播放通知，避免播放、暂停或切歌锁屏时频繁打扰；不计入历史，加载时自动剔除历史媒体项，仅正常流转即时消息与业务提醒。
- **智能应用图标解析**：
  - 自动提取通知中的 Android 应用包名，后台异步查询小米应用商店标准高清图标并展示在「通知流转」历史列表与桌面横幅弹窗中；
  - 图标本地持久化缓存 30 天，无缓存时不阻塞消息流转，提供优雅的首字占位；
  - 图标查询仅使用应用包名，绝不外发通知正文或用户身份凭据。
- **体验优化**：自动抑制重复通知，桌面提醒支持一键复制验证码、复制全文。

### 5. 设备互联与状态感知
- **设备拓扑与在线能力**：实时展示同账号在线设备的连接媒介（`Wi-Fi + 蓝牙` / `蓝牙`）、Wi-Fi SSID、局域网 IP、机型渲染图及已就绪能力标签。
- **屏幕亮灭状态实时同步**：屏幕亮灭状态经 NetBus `ChangeNotify` / 同步帧推送，实时显示 `● 屏幕已点亮` 或 `已息屏`；`deviceprofile` 只承载电量与充电状态。
- **双向响铃查找 (`ringfind`)**：电脑一键向手机下发查找指令，触发手机大音量播放查找预警音与震动。

---

## 架构概览（五层垂直分包）

系统按 **「纵向上下五层、横向按业务模块（剪贴板 / 互传 / 响铃 / 通知）垂直对齐」** 组织：

1. **桌面前端与入口层 (`src/gpui_app/` & `src/main.rs`)**：
   - `LaunchMode::from_args` 纯函数统一解析 3 种启动角色：`MainWorkspace`（主界面 + 托盘）、`MiShareConfirm`（入站接收确认弹窗，由入站服务线程派生）、`Hidden`（静默自启；窗口以最小化状态启动，关闭窗口后隐藏到托盘）。
   - 通过限制 glibc malloc arena 数量并周期性调用 `malloc_trim` 降低常驻内存。
2. **运行时编排与状态中枢层 (`src/runtime/` & `src/paths.rs`)**：
   - **单进程架构**：GUI 进程独占 `Arc<Runtime>`（`set_process_runtime`），界面调用经 `dispatch_daemon_request` 直接派发，不存在控制 socket 与独立守护进程；入站服务以进程内 `xiaomi-inbound-service` 线程运行（`runtime/service_threads.rs`），事件与命令经 `runtime/service_bus.rs` 的强类型枚举（`XiaomiServiceMessage` / `XiaomiClipboardCommand`）零拷贝分发。
   - `runtime/sync/` 按业务垂直拆分：`devices.rs`（设备发现过滤与密钥检索）、`clipboard_sync.rs`（出站剪贴板）、`ble_inbound/`（入站 BLE 广播状态机、GATT 拉取与入站帧处理）、`mishare.rs`（三级互传路由调度）、`ringfind.rs`（响铃调度）。
3. **互联业务服务层 (`src/services/`)**：
   - 各互联业务平行解耦：`services/clipboard/`（Topic 编解码、历史缓存、缩略图同步）、`services/file_transfer/`（互传 KCP/Express TCP/BLE GATT 引擎与进度上报）、`services/ringfind/`（响铃信令与本地播放）、`services/notify_trans/`（通知流转协议协商与 AES-GCM 解密）。
4. **连续性底层协议与通道底座层 (`src/continuity/` & `src/bluetooth/`)**：
   - `continuity/`：负责小米云端 STS/CSR 证书链签发、AuthType4 → AccountPairType4 身份互信认证、mDNS 局域网广播与 Channel RPC 代理数据通道。
   - `bluetooth/gatt_client/`：BlueZ D-Bus（Linux）与 WinRT（Windows）双后端，通过 `GATT_SESSION_MUTEX` 与高优抢占守卫 `HighPriorityGattGuard` 保证互传与响铃操作优先。
5. **系统宿主适配层 (`src/host/` & `src/platform/`)**：
   - 封装本机系统剪贴板监听（`local_clipboard.rs`，arboard）、SQLite 存储（`storage.rs`）、凭据保管（`credential_vault.rs`，Linux Secret Service / Windows 本地文件保管）、系统通知（`notify.rs`）、应用商店图标解析缓存（`app_icon_cache.rs`）与小米机型渲染图缓存（`device_image_cache.rs`）。

```
┌──────────────────────────────────────────┐          ┌──────────────────────────────┐
│  GPUI Desktop UI / Tray (同一进程)       │          │  小米手机 / 平板 (HyperOS)   │
│    │ 直接调用，无 socket 跳转            │          │                              │
│    ▼                                     │          │  milink / mi_connect_service │
│  Rust Runtime (Arc<Runtime>)             │          │                              │
│    ├─ runtime/sync/{clipboard_sync,      │◄─ WLAN ─►│  Xiaomi Account ────────────┤ │
│    │    ble_inbound, mishare, ringfind}  │   KCP /  │    │ 设备证书 & D2D 密钥     │
│    ├─ services/{clipboard,file_transfer, │   TCP    │  UniversalClipboardService   │
│    │    ringfind, notify_trans}          │          │  MiShare Connectivity        │
│    ├─ continuity/channel_rpc             │◄─ BLE ──►│  SharedChannel / RingFind    │
│    └─ bluetooth/gatt_client/{clipboard,  │  (ACK)   │  notifi_trans (通知流转)     │
│         mishare, ringfind}_gatt          │          │  BLE 0xFCC0 / 0xFDAA GATT    │
│    └─ inbound 服务线程 (UDP 52117 KCP)   │          │  Lyra Continuity Framework   │
│       事件/命令经进程内 channel 交换     │          │                              │
└──────────────────────────────────────────┘          └──────────────────────────────┘
```

---

## 构建与安装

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

### 2. 常用命令

仓库根目录就是 crate 根目录，直接用 cargo，无中间层封装：

| 命令 | 描述 |
| :--- | :--- |
| `cargo build --release` | 编译唯一可执行文件（GUI + 托盘 + 运行时 + 入站服务线程） |
| `cargo run` | 编译并在前台启动客户端（Debug，日志最详细） |
| `cargo run -- --hidden` | 以静默自启模式运行（窗口以最小化状态创建，关闭后隐藏到托盘） |
| `cargo clean` | 清理编译产物 |
| `./scripts/package_release.sh` | Linux 发布流水线 → `dist/`（tar.gz / deb / AppImage） |
| `scripts/package_release.ps1` | Windows 发布流水线 → `dist/*.zip` |

### 3. 发布包类型与安装方式 (`dist/`)

Linux 执行 `./scripts/package_release.sh`，Windows 执行 `powershell -ExecutionPolicy Bypass -File scripts/package_release.ps1`。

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

在 Linux 与 Windows 登录桌面上，小米互联遵循现代轻量驻留策略：

1. **常驻托盘与后台服务**：主进程同时持有运行时与状态栏托盘（`tray-icon`），关闭主窗口只隐藏到托盘，运行时、剪贴板同步与设备连接继续工作；只有托盘“退出”或设置中的“停止并退出”才结束进程。登录自启以 `xiaomi_interconnect --hidden` 启动，窗口以最小化状态创建；关闭窗口后隐藏到托盘。多实例互斥在 Linux 由 `ui.sock` 保证、在 Windows 由会话内命名互斥体保证，后启动的实例只会唤醒已有窗口。
2. **连接自动化**：自动检测网卡和蓝牙状态，完成设备发现、双向认证并保持保活；网络切换或断开时自动重连。
3. **应用进程分组（Linux）**：在支持 systemd 用户会话的环境中，主进程自动注册 `app-com.xiaomi.interconnect-<PID>.scope`，系统监视器会把该进程与它的工作线程统一归入「小米互联」。

---

## 项目结构

```
xiaomi-interconnect/
├── src/
│   ├── main.rs                         # 唯一 bin target：GUI / 托盘 / 运行时 / 入站服务线程
│   ├── paths.rs                        # 数据目录与平台路径解析
│   ├── gpui_app/                       # ★ 1. 桌面前端层 (GPUI 原生界面与托盘)
│   │   ├── mod.rs                      # LaunchMode 角色解析、单实例锁与 GPU 优化
│   │   ├── workspace.rs                # 主工作台状态机、视图分发与快捷键
│   │   ├── tray.rs                     # 系统状态栏托盘 (Linux SNI / Windows Win32) 与剪贴板桥
│   │   ├── assets.rs                   # 图标解析、机型渲染图与头像缓存
│   │   ├── theme.rs                    # 亮/暗色语义色板与主题令牌
│   │   ├── components/                 # 基础 UI 组件库 (button/badge/card/section/row/scroll/switch/text_input)
│   │   ├── views/                      # 主界面视图与独立弹窗
│   │   │   ├── clipboard.rs            # 「剪贴板」列表与详情视图
│   │   │   ├── mishare.rs              # 「小米互传」设备卡片与传输记录视图
│   │   │   ├── interconnect.rs         # 「设备互联」在线设备视图
│   │   │   ├── device_detail.rs        # 「设备详情」与查找设备响铃视图
│   │   │   ├── notifications_view.rs   # 「通知流转」历史记录视图与操作
│   │   │   ├── login.rs                # 账号登录与二次验证视图
│   │   │   ├── control_center/         # 设置中心模态弹窗 (account/general/interconnect/notifications/about)
│   │   │   └── mishare_window/         # 入站接收确认窗 (confirm_window.rs)
│   │   └── backend/                    # 后端门面 (client.rs 直接调用 Runtime)、视图模型与登录会话
│   ├── runtime/                        # ★ 2. 运行时编排与状态中枢层
│   │   ├── mod.rs                      # Arc<Runtime> 运行时聚合根
│   │   ├── control_plane/              # 服务 API 方法分发器（按 snapshot / clipboard / mishare / mirror / config_account 拆分）
│   │   ├── clipboard_store.rs          # 剪贴板历史入库、去重与防回环
│   │   ├── service_threads.rs         # 入站服务线程托管（进程内，无子进程）
│   │   ├── service_events.rs           # 入站事件流解析与分发
│   │   ├── service_bus.rs              # GUI 事件总线、命令总线与连接计数
│   │   └── sync/                       # 业务同步调度器
│   │       ├── devices.rs              # 设备发现聚合、地址缓存与 D2D 密钥检索
│   │       ├── clipboard_sync.rs       # 出站剪贴板 (KCP 推送 + BLE 0xFCC0 广播)
│   │       ├── ble_inbound/            # 入站 BLE 广播监听、状态节流、后台 GATT 拉取与入站帧响应
│   │       ├── mishare.rs              # 小米互传三级通道 (KCP -> Express TCP -> BLE GATT) 调度
│   │       └── ringfind.rs             # 查找设备双通道 (KCP + BLE GATT) 调度
│   ├── services/                       # ★ 3. 互联业务服务层
│   │   ├── clipboard/                  # 剪贴板 Topic 编解码、历史缓存与虚拟粘贴
│   │   ├── file_transfer/              # 小米互传协议包、KCP/Express 传输引擎与进度上报
│   │   ├── ringfind/                   # 查找设备响铃指令编解码与音频播放
│   │   ├── notify_trans/               # 跨端通知流转协商、AES-GCM 解密与 MiPush 云推送 (mipush_cloud.rs)
│   │   ├── mirror/                     # 妙享投屏：Lyra 00070727 广播、miplayService 信令、WFD RTSP 1.0、MPEG-TS 解复用与反向触控
│   │   └── {handoff, synergy, shared_channel, deviceprofile}/
│   ├── continuity/                     # ★ 4A. 连续性底层协议与通用通道底座
│   │   ├── channel_rpc/                # 通用代理数据通道 (wire_packet / client / server)
│   │   ├── discovery/                  # mDNS (_lyra-mdns._udp) 局域网探测与网卡选择
│   │   ├── identity/                   # 账号 STS、CSR 证书签发、X.509 校验与云端设备表
│   │   ├── auth/                       # AuthType4 → AccountPairType4 握手链与 D2D 密钥落盘
│   │   └── session/                    # 入站分层服务端 (inbound/)、出站会话管理器 (outbound/)
│   ├── bluetooth/                      # ★ 4B. BLE 传输底座 (Linux bluer / Windows WinRT)
│   │   ├── ble_scanner.rs              # 0xFCC0 / 0xFDAA / 0x038F 广播扫描与解析
│   │   ├── ble_advertiser.rs           # BLE 5.0 扩展广播注册与状态更新
│   │   ├── gatt_server.rs              # 本机 GATT 服务端 (0xFCC0 / 0xFDAA)
│   │   └── gatt_client/                # BLE GATT 客户端 (连接池与高优抢占互斥锁)
│   ├── host/                           # ★ 5. 系统宿主适配层 (跨平台)
│   │   ├── local_clipboard.rs          # 本机剪贴板监听与注入 (arboard)
│   │   ├── storage.rs                  # SQLite 剪贴板历史持久化
│   │   ├── notify.rs                   # 可交互桌面通知 (notify-rust)
│   │   ├── app_icon_cache.rs           # 小米应用商店应用图标解析与本地多级缓存
│   │   ├── credential_vault.rs         # 凭据存储 (Linux Secret Service / Windows 本地文件保管)
│   │   ├── device_image_cache.rs       # 小米官方机型渲染图在线解析与本地缓存
│   │   └── desktop_scope.rs            # systemd 用户会话应用分组注册（Linux）
│   └── platform/                       # Linux 专属硬件适配 (Wi-Fi P2P / uinput / PipeWire / V4L2 / VA-API)
├── docs/
│   ├── modules/                        # ★ 核心已跑通模块技术实现文档集
│   │   ├── README.md                   # 模块索引、调用拓扑与补充规范链接
│   │   ├── 01_clipboard_sync.md        # 跨端剪贴板同步实现细节
│   │   ├── 02_mishare_file_transfer.md # 小米互传与三级路由实现细节
│   │   ├── 03_notification_relay.md    # 跨端通知流转实现细节
│   │   ├── 04_discovery_and_auth.md    # 设备发现与身份认证实现细节
│   │   ├── 05_device_status_and_ringfind.md # 状态感知与响铃查找实现细节
│   │   └── 06_screen_mirroring.md      # 妙享投屏、RTSP/MPEG-TS 解复用与反向触控实现细节
│   ├── xiaomi_protocol.md              # 逆向协议规范与底层帧格式
│   ├── xiaomi_continuity_wire_invariants.md # 字节级线路不变量规范
│   ├── service_api.md                  # 进程内服务 API 契约
│   └── ui_architecture_and_modal_invariants.md # GPUI 桌面端 UI 架构与模态弹窗规范
├── Cargo.toml                          # crate 清单：单一 bin target
├── Cargo.lock
├── build.rs                            # 注入 build_id 与 git revision
├── assets/                             # 源图片、桌面模板；assets/images 编译期内嵌到二进制
├── packaging/                          # Linux 桌面入口模板、安装与卸载脚本
├── scripts/                            # 发布打包 (Linux .sh / Windows .ps1) 与图标渲染
└── README.md
```

仅一个 bin target（`src/main.rs`），无 `tests/`、无 `[lib]`、无 `[[test]]`。

---

## 功能与协议支持状态

### 已就绪并端到端可用（附技术实现文档）

| 模块 | 状态 | 详细说明与文档链接 |
| :--- | :---: | :--- |
| **GPUI 原生桌面 UI** | ✅ | 主工作台、登录/2FA、设置中心模态弹窗、独立互传小窗与模块化组件库（详见 [设计规范](docs/ui_architecture_and_modal_invariants.md)） |
| **Xiaomi Account 登录与 2FA** | ✅ | Passport/STS 令牌签发、记住密码、验证码冷却倒计时与在线重发 |
| **设备证书注册与同账号信任** | ✅ | CSR 证书签发、X.509 校验、AuthType4 → AccountPairType4 握手与 D2D 密钥落盘（详见 [模块 04 文档](docs/modules/04_discovery_and_auth.md)） |
| **mDNS 与 BLE 双模发现** | ✅ | `_lyra-mdns._udp.local.` 局域网探测 + `0xFCC0` / `0xFDAA` 蓝牙低功耗广播（详见 [模块 04 文档](docs/modules/04_discovery_and_auth.md)） |
| **双向剪贴板同步** | ✅ | WLAN `MessageCenter` 实时推送 + BLE GATT 加密拉取；支持文本、HTML、图片与文件（详见 [模块 01 文档](docs/modules/01_clipboard_sync.md)） |
| **小米互传 (MiShare)** | ✅ | 局域网 KCP / Express TCP、Wi-Fi P2P 直连及 BLE GATT 通道端到端可用；拖放或设备卡片一键发送（Linux/Windows）（详见 [模块 02 文档](docs/modules/02_mishare_file_transfer.md)） |
| **屏幕状态同步与双向响铃** | ✅ | 屏幕亮灭状态经 NetBus `ChangeNotify` / 同步帧推送，`deviceprofile` 提供电量与充电状态；`ringfind` 双向响铃查找（详见 [模块 05 文档](docs/modules/05_device_status_and_ringfind.md)） |
| **跨端通知流转 (`notifi_trans`)** | ✅ | 局域网 Topic 握手解密 + 小米云端 MiPush Slim XMPP 推送双通道；集成应用图标解析与桌面提醒（详见 [模块 03 文档](docs/modules/03_notification_relay.md)） |
| **本地历史与生命周期管理** | ✅ | SQLite 持久化存储、收藏置顶、保留周期设置与临时免记录模式 |
### 暂不可用 / 仅协议桩（手机端宣告但尚未完整支持）

| 能力名称 | 对应协议 / 服务 | 当前状态 | 未可用原因说明 |
| :--- | :--- | :---: | :--- |
| **应用接续** | `miHandoff` | ❌ | `services/handoff/` 仅含 Protobuf 消息结构，收到请求返回 `ERR_UNSUPPORTED (16)` |
| **妙享投屏** | `cast` (`lyra_lan` / `miplay`) | ⚠️ | 已完成 Lyra `00070727` 广播、`miplayService` 信令、WFD RTSP M1–M7、MPEG-2 TS 解复用、反向控制与独立 `wgpu` 渲染窗口（详见 [模块 06 文档](docs/modules/06_screen_mirroring.md)） |
| **键鼠共享** | `synergy` | ❌ | 仅包含 Android KeyEvent 与 `/dev/uinput` 映射雏形，未实现边缘穿越捕获与路由挂载 |
| **跨端相机** | `cameraCommand` / `cameraPreviewService` | ❌ | 仅封装 `v4l2loopback` 节点写入，未实现相机控制握手与 H.264/RTP 视频流接收 |
| **通话流转** | `relayPhoneCall` | ❌ | 仅声明服务名与 Topic ID，无通话控制信令与双向音频流传输实现 |
| **网络协同** | `networkRelay` | ❌ | 仅保留服务名识别，桌面端未实现热点接管与移动数据共享同步 |

---

## 调试与协议验证

当前树只有一个 bin target（`src/main.rs`），内联单元测试通过 `cargo test --bin xiaomi_interconnect` 运行（涵盖 BLE/mDNS 发现、GATT 剪贴板流、互传状态持久化、投屏信令/RTSP/MPEG-TS 解复用等 92 项测试）。

```bash
# 编译唯一的发布二进制
cargo build --release --bin xiaomi_interconnect

# 前台运行，观察完整日志
RUST_LOG=info cargo run --bin xiaomi_interconnect
```

手工验证步骤：

1. 登录小米账号并完成二次验证，确认设备证书注册成功（「设置 → 关于」可查看 `build_id`）。
2. 在「设备互联」视图确认手机以 `Wi-Fi + 蓝牙` 或 `蓝牙` 出现，屏幕亮灭状态随手机操作变化。
3. 复制文本/图片，确认「剪贴板」历史即时新增；在手机上复制，确认桌面端同步。
4. 拖放文件到「小米互传」设备卡片，确认传输记录从 `transferring` 转为完成。
5. 在设备详情页点击「响铃查找」，确认手机发声；点击「停止响铃」结束。

详细的协议逆向记录与帧规范请参考 [`docs/xiaomi_protocol.md`](docs/xiaomi_protocol.md)。
