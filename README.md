# 小米互联 (Xiaomi Interconnect for Linux) — 跨设备剪贴板与隔空互传服务

在 Linux 上原生实现小米澎湃互联（`com.milink.service` / `com.xiaomi.mi_connect_service` / `com.miui.mishare.connectivity`）协议栈。

**Linux 作为同账号对等设备加入小米互联网络，无需手机安装第三方 App、无需开启 USB 调试（ADB），即可与小米手机/平板实现双向跨端剪贴板同步、小米互传（MiShare）、设备状态感知、响铃查找与通知流转。**

当前发布版本：`0.1.10`。

---

## 核心特性

- **原生 GPUI 桌面客户端 (`xiaomi_interconnect`)**：
  - 采用纯 Rust + GPUI (`gpui-ui`) 渲染的高帧率原生桌面界面，支持跟随系统深浅色切换、CSD 客户端无边框圆角阴影与 8 向缩放。
  - **中心对称窗口过渡**：未登录时以 `360×490` 紧凑登录窗居中呈现；登录成功后以窗口中心为原点平滑展开为 `980×680` 主工作台。
  - **账号登录与二次验证**：支持记住密码、明暗文切换、密码框自动屏蔽中文输入法/非 ASCII 字符、二次验证直达输入框、服务端 `data.wt` 冷却倒计时同步与一键重新发送验证码。
  - **模块化 UI 基础组件库 (`rust/src/gpui_app/components/`)**：遵循 GPUI 单文件单组件规范，按职责拆分为 `button.rs`、`badge.rs`、`card.rs`、`section.rs`、`row.rs`、`switch.rs`、`text_input.rs` 与 `tokens.rs`。
- **双通道跨端剪贴板 (`WLAN KCP + BLE 5.0 广播/GATT`)**：
  - **局域网通道**：通过 `_lyra-mdns._udp.local.` 发现同账号设备，完成 X.509 证书链与 D2D 密钥协商后，在 `com.milink.service:universalClipboard` / `MessageCenter` 通道双向同步文本、HTML、图片与文件。
  - **蓝牙低功耗通道 (BLE)**：支持 `0xFCC0`（HyperOS BLE 5.0 扩展广播）与 `0xFDAA` 加密广播唤醒及 GATT 分片帧收发；无局域网或跨路由器网段时自动走蓝牙同步剪贴板并交换设备 Wi-Fi/局域网拓扑。
- **小米互传 (`MiShare`)**：
  - **三级通道自适应路由**：优先走同局域网 **Wi-Fi KCP 高速通道**（10~30+ MB/s）或 **ExpressChannel TCP**；当电脑与手机连接在不同 Wi-Fi 网段时，自动回退至 **BLE GATT 蓝牙代理通道**（采用 ATT `WriteOp::Request` 逐包硬件确认流控，电脑与手机进度条 1:1 严格同步），并在界面与通知中提示两端的当前 Wi-Fi 名称。
  - 支持点击设备卡片选择文件、直接拖拽文件至设备卡片投送，以及文件管理器右键菜单投送（`mishare_send` / `xiaomi_interconnect --mishare-send`）和接收确认小窗（`--mishare-confirm`）。
  - **可交互桌面通知**：点击「隔空互传 · 正在发送 / 发送完成」系统通知可直接唤起或置顶互传进度弹窗并自动挂载到实时传输任务；点击「接收完成」通知可直接打开接收文件。
- **设备互联与跨端协同**：
  - 实时展示已连接同账号小米设备的连接通道（`Wi-Fi + 蓝牙` / `蓝牙`）、当前连接的 Wi-Fi SSID 与局域网 IP、手机型号渲染图、屏幕亮灭状态（`● 屏幕已点亮` / `已息屏`）与已就绪能力标签。
  - 支持双向 **响铃查找 (`ringfind`)** 与 **手机通知流转桌面弹窗 (`notifi_trans`)**。

---

## 架构概览（五层垂直分包）

系统按 **「纵向上下五层、横向按业务模块（剪贴板 / 互传 / 响铃）垂直对齐」** 组织：

1. **桌面前端与入口层 (`src/gpui_app/` & `src/bin/`)**：
   - `LaunchMode::from_args` 纯函数统一解析 5 种启动角色：`MainWorkspace`（主界面）、`DaemonTray`（轻量状态栏托盘与 GTK/X11 剪贴板桥）、`MiShareSend`（互传发送弹窗）、`MiShareConfirm`（入站接收确认弹窗）、`Hidden`（随系统静默自启）。
   - 针对混合显卡笔记本自动设置硬件 Vulkan ICD（跳过会拉起 120 MB `libLLVM` 的软件光栅化驱动 `lvp`）并限制 `glibc` 线程 Arena 数量，降低常驻显存与内存占用。
2. **运行时编排与状态中枢层 (`src/runtime/` & `src/daemon.rs`)**：
   - `clipboard_sync_daemon` 显式持有 `Arc<Runtime>`，Unix Socket 控制面按接口语义实施三级超时隔离（普通查询 `2s` / 账号认证 `45s` / 小米互传 `600s`）。
   - `runtime/sync/` 按业务拆分为 `mod.rs`（服务生命周期与本机 `TrustedDeviceInfoFrame` 构造）、`devices.rs`（设备聚合过滤与 D2D 密钥查询）、`clipboard_sync.rs`（出站剪贴板）、`ble_inbound.rs`（入站 BLE 扫描与拉取）、`mishare.rs`（互传三级路由调度）、`ringfind.rs`（查找设备响铃调度）。
3. **互联业务服务层 (`src/services/`)**：
   - 各互联业务平行独立：`services/clipboard/`（剪贴板 Topic 编解码、历史缓存、缩略图同步、按需粘贴）、`services/file_transfer/`（互传 KCP/Express/TCP 引擎与进度持久化）、`services/ringfind/`（本地响铃播放与协议包）、`services/{notify_trans, handoff, synergy, mirror, shared_channel}/`。
4. **连续性协议与通道底座层 (`src/continuity/` & `src/bluetooth/`)**：
   - `continuity/`：提供云端证书与同账号认证链（`identity/`、`auth/`）、mDNS 发现（`discovery/`）、NetBus/MessageCenter 会话（`session/`）以及通用代理数据通道（`channel_rpc/`）。
   - `bluetooth/gatt_client/`：在 `mod.rs` 入口层唯一收口 `GATT_SESSION_MUTEX` 与高优抢占守卫 `HighPriorityGattGuard`（互传/响铃自动挂起后台剪贴板拉取），子模块按业务拆分为 `clipboard_gatt.rs`、`mishare_gatt.rs`、`ringfind_gatt.rs`。
5. **系统宿主适配层 (`src/host/` & `src/platform/`)**：
   - 封装本机剪贴板监听（`local_clipboard.rs`）、SQLite 存储（`storage.rs`）、系统密钥环（`credential_vault.rs`）、可交互桌面通知（`notify.rs`）与机型图片缓存（`device_image_cache.rs`）。

```
┌──────────────────────────────────────────┐          ┌──────────────────────────────┐
│  Linux (xiaomi-interconnect)             │          │  小米手机 / 平板 (HyperOS)    │
│                                          │          │                              │
│  GPUI Desktop UI / MiShare Popup / Tray  │          │  milink / mi_connect_service │
│    │ Unix Socket (2s / 45s / 600s IPC)   │          │                              │
│    ▼                                     │          │  Xiaomi Account ─────────────┤
│  Rust Daemon (Arc<Runtime>)              │          │    │ 设备证书 & D2D 密钥      │
│    ├─ runtime/sync/{clipboard_sync,      │◄─ WLAN ─►├─ UniversalClipboardService   │
│    │    ble_inbound, mishare, ringfind}  │   KCP /  │  MiShare Connectivity        │
│    ├─ services/{clipboard,file_transfer, │   TCP    │  SharedChannel / RingFind    │
│    │    ringfind,notify_trans,handoff}   │          │                              │
│    ├─ continuity/channel_rpc             │◄─ BLE ──►│  BLE 0xFCC0 / 0xFDAA GATT    │
│    └─ bluetooth/gatt_client/{clipboard,  │  (ACK)   │  Lyra Continuity Framework   │
│         mishare, ringfind}_gatt          │          │                              │
└──────────────────────────────────────────┘          └──────────────────────────────┘
```
---

## 构建与运行

### 1. 安装系统依赖（首次）

```bash
make install-deps
```

### 2. 编译并安装原生 GPUI 客户端与后台守护进程

```bash
cd rust
cargo build --release --bin xiaomi_interconnect --bin clipboard_sync_daemon \
  --bin xiaomi_inbound_service --bin xiaomi_inbound_probe --bin mishare_send \
  --features gpui-ui
```

构建完整可分发安装包（位于 `dist/`，包含 tar.gz、deb、AppImage）：

```bash
make release
```

- `xiaomi-interconnect-*-linux-*.AppImage`：**免安装单文件便携版（推荐）**。直接赋予执行权限即可在 Ubuntu、Arch、Fedora、openSUSE 等任意 Linux 发行版上运行，无需 root 权限：
  ```bash
  chmod +x xiaomi-interconnect-*.AppImage
  ./xiaomi-interconnect-*.AppImage
  ```
- `xiaomi-interconnect-*-linux-*.deb`：Debian/Ubuntu/Deepin/UOS 系统原生安装包，可执行 `sudo dpkg -i dist/*.deb` 一键安装。
- `xiaomi-interconnect-*-linux-*.tar.gz`：便携归档包，解压后运行 `./install.sh`（无需 `sudo`），自动安装至 `~/.local/opt/xiaomi-interconnect`，配置桌面菜单与登录自启动。
```bash
~/.local/opt/xiaomi-interconnect/uninstall.sh
```

---

## 后台运行与进程分组

Linux 登录后，守护进程启动轻量状态栏托盘（`xiaomi_interconnect --daemon-tray`），主窗口按需唤起且单实例互斥（`ui.sock`）：

1. 守护进程加载本地账号凭据，启动 mDNS / BLE 设备发现和本机剪贴板（Wayland / X11）监听。
2. 异步完成小米设备证书注册与同账号认证后，自动建立实时 `MessageCenter` 与 `SharedChannel` 会话。
3. 在支持 systemd 用户会话的 Linux 桌面上，守护进程自动注册 `app-com.xiaomi.interconnect-<PID>.scope`，使系统监视器（如 Resources / GNOME 系统监视器）将后台守护进程与 UI 归入同一个「小米互联」应用分组。

---

## 项目结构

```
xiaomi-interconnect/
├── rust/src/
│   ├── bin/
│   │   ├── xiaomi_interconnect.rs      # GPUI 桌面客户端 / 托盘 / 互传弹窗入口
│   │   ├── clipboard_sync_daemon.rs    # 后台同步与互传常驻守护进程入口
│   │   ├── mishare_send.rs             # 命令行与文件管理器右键隔空投送入口
│   │   └── xiaomi_inbound_service.rs   # UDP 54320 KCP 实时入站长连接子进程
│   ├── gpui_app/                       # ★ 1. 桌面前端层 (GPUI 原生界面与托盘)
│   │   ├── mod.rs                      # LaunchMode::from_args 解析、单实例锁与 GPU/内存优化
│   │   ├── workspace.rs                # 主工作台状态、轮询与快捷键动作
│   │   ├── tray.rs                     # StatusNotifierItem 状态栏托盘与 GTK/X11 剪贴板桥
│   │   ├── assets.rs                   # 图标解析、机型渲染图与头像缓存
│   │   ├── theme.rs                    # 亮/暗色语义色板与主题令牌
│   │   ├── components/                 # 基础 UI 组件库 (button/badge/card/section/row/scroll/switch/text_input)
│   │   ├── views/                      # 主界面视图与独立弹窗
│   │   │   ├── clipboard.rs            # 「剪贴板」列表与详情视图
│   │   │   ├── mishare.rs              # 「小米互传」设备卡片与传输记录视图
│   │   │   ├── interconnect.rs         # 「设备互联」在线设备视图
│   │   │   ├── device_detail.rs        # 「设备详情」与查找设备响铃视图
│   │   │   ├── login.rs                # 账号登录与二次验证视图
│   │   │   ├── control_center/         # 设置中心弹窗 (account/general/interconnect/notifications/about)
│   │   │   └── mishare_window/         # 独立互传发送弹窗 (send_window.rs) 与接收确认弹窗 (confirm_window.rs)
│   │   └── backend/                    # 前端 IPC 客户端 (client.rs)、视图模型 (models.rs) 与 Passport 登录
│   ├── runtime/                        # ★ 2. 运行时编排与状态中枢层
│   │   ├── mod.rs                      # Arc<Runtime> 聚合根
│   │   ├── control_plane.rs            # Unix Socket JSON-RPC 方法分发 (ui.full_snapshot / mishare.* / ...)
│   │   ├── clipboard_store.rs          # 本地剪贴板历史入库、去重与防回环状态机
│   │   ├── account.rs                  # 账号凭据加载与云端身份引导
│   │   ├── helper_process.rs           # xiaomi_inbound_service 实时子进程托管
│   │   ├── helper_events.rs            # 实时子进程事件流解析与分发
│   │   └── sync/                       # 按业务垂直拆分的同步与路由调度器
│   │       ├── mod.rs                  # TransportState、服务启停生命周期与本机 TrustedDeviceInfoFrame 构造
│   │       ├── devices.rs              # 设备发现去重过滤、ble-wlan-endpoints.json 持久化与 D2D 密钥检索
│   │       ├── clipboard_sync.rs       # 出站剪贴板同步 (KCP 推送 + BLE 0xFCC0 加密广播)
│   │       ├── ble_inbound.rs          # 入站 BLE 广播监听与后台 GATT 剪贴板拉取
│   │       ├── mishare.rs              # 小米互传三级通道 (KCP -> Express TCP -> BLE GATT) 路由调度
│   │       └── ringfind.rs             # 查找设备响铃双通道 (KCP + BLE GATT) 路由调度
│   ├── services/                       # ★ 3. 互联业务服务层 (各业务平行独立)
│   │   ├── clipboard/                  # 跨端剪贴板业务包
│   │   │   ├── topic_payload.rs        # TopicMessage / BaseMessage / ExtendMessage / 243 项 MimeCode 编解码
│   │   │   ├── message_center.rs       # Topic 52929796722 订阅广播帧封装与解析
│   │   │   ├── history.rs              # 出站剪贴板历史缓存 (OutboundClipboardHistory / PublishedFile)
│   │   │   ├── thumbnail_sync.rs       # 远端剪贴板缩略图列表同步调度器 (ThumbnailSyncController)
│   │   │   └── paste_event.rs          # 按需粘贴远端剪贴板拉取状态机 (VirtualPasteEvent)
│   │   ├── file_transfer/              # 小米互传业务包 (engine.rs / protocol.rs / pc_http.rs)
│   │   ├── ringfind/                   # 查找设备响铃业务包 (service.rs / packet.rs)
│   │   └── {notify_trans, handoff, synergy, mirror, shared_channel, deviceprofile}/
│   ├── continuity/                     # ★ 4A. 连续性底层协议与通用通道底座
│   │   ├── channel_rpc/                # 通用代理数据通道 (wire_packet / client / server / mishare_inbound / lock)
│   │   ├── discovery/                  # mDNS (_lyra-mdns._udp) 与局域网网卡地址选择
│   │   ├── identity/                   # 账号 STS、CSR 证书签发、X.509 校验与云端设备表
│   │   ├── auth/                       # KeyAgree / TrustedAuth / AccountPair 握手链与 D2D 密钥存储
│   │   ├── session/                    # 入站分层服务端 (inbound/)、出站会话管理器 (outbound/) 与 IPC 总线
│   │   └── {wire, netbus, messagecenter, idm, networking}/
│   ├── bluetooth/                      # ★ 4B. BlueZ 蓝牙传输底座
│   │   ├── ble_scanner.rs              # 0xFCC0 / 0xFDAA / 0x038F 广播扫描与解析
│   │   ├── ble_advertiser.rs           # BLE 5.0 扩展广播注册与更新
│   │   ├── gatt_server.rs              # 本机 GATT 服务端 (0xFCC0 / 0xFDAA / 0x9955)
│   │   └── gatt_client/                # BLE GATT 客户端 (统一收口互斥锁与优先级守卫)
│   │       ├── mod.rs                  # 连接管理、ACK 逐包流控写入、GATT_SESSION_MUTEX 与 HighPriorityGattGuard
│   │       ├── clipboard_gatt.rs       # universalClipboard GATT 长文本拉取
│   │       ├── mishare_gatt.rs         # miShareBasic GATT 文件块流式发送
│   │       └── ringfind_gatt.rs        # shared_channel GATT 响铃指令发送
│   ├── host/                           # ★ 5. Linux 桌面宿主系统适配层
│   │   ├── local_clipboard.rs          # 本地 X11/Wayland 剪贴板监听与读写
│   │   ├── storage.rs                  # SQLite 剪贴板历史数据库
│   │   ├── notify.rs                   # 可交互桌面通知 (点击拉起互传进度弹窗或打开接收文件)
│   │   ├── credential_vault.rs         # libsecret / Secret Service 密钥环存储
│   │   ├── device_image_cache.rs       # 小米机型渲染图在线解析与本地缓存
│   │   └── desktop_scope.rs            # systemd 用户会话应用分组注册
│   ├── platform/                       # Wi-Fi P2P、uinput、VA-API、PipeWire 与 V4L2 平台适配
│   └── transport/                      # 统一传输连接抽象
├── docs/
│   ├── xiaomi_protocol.md              # 逆向协议规范与帧格式说明
│   └── service_api.md                  # 守护进程 JSON IPC 服务契约
├── packaging/                          # 桌面入口模板、安装与卸载脚本
├── scripts/                            # Release 打包与图标渲染脚本
├── Makefile
└── README.md
```

---

## 功能与协议支持状态

### 已就绪并端到端可用

| 模块 | 状态 | 说明 |
| :--- | :---: | :--- |
| **GPUI 原生桌面 UI** | ✅ | 主工作台、紧凑登录窗、设置中心、独立互传弹窗与模块化组件库 (`components/`) |
| **Xiaomi Account 登录与 2FA** | ✅ | Passport/STS 令牌签发、记住密码、二次验证 `wt` 冷却同步与在线重发 |
| **设备证书注册与同账号信任** | ✅ | CSR 证书签发、X.509 链验证、AccountPair / TrustedAuth 与 D2D 密钥落盘 |
| **mDNS 与 BLE 双模发现** | ✅ | `_lyra-mdns._udp.local.` 局域网发现 + `0xFCC0` / `0xFDAA` 蓝牙广播解析 |
| **双向文本/HTML 剪贴板同步** | ✅ | WLAN `MessageCenter` 实时推送 + BLE GATT 加密剪贴板拉取/推送 |
| **双向图片/文件剪贴板同步** | ✅ | 243 项 MIME 映射、`pcmanager:universalClipboard` Channel RPC 传输 |
| **小米互传 (MiShare)** | ✅ | 拖拽/选文件隔空投送、手机投送接收、三级通道（KCP / Express TCP / BLE GATT）自适应与进度追踪 |
| **共享通道与双向响铃查找** | ✅ | `shared_channel`、`deviceprofile`（屏幕亮灭状态同步）与 `ringfind`（双向响铃查找） |
| **跨端通知流转 (`notifi_trans`)** | ✅ | 主动密钥协商 (`exc_key`/`ack_key`)、应用通知订阅 (`sub`)、AES-256-GCM 解密与桌面弹窗 |
| **本地历史与生命周期管理** | ✅ | SQLite 持久化、收藏置顶、过期自动清理周期与仅本次运行模式 |

### 暂不可用 / 仅协议桩（手机端宣告但 Linux 端未完整实现）

| 能力名称 | 对应协议 / 服务 | 当前状态 | 未可用原因说明 |
| :--- | :--- | :---: | :--- |
| **应用接续** | `miHandoff` | ❌ | `services/handoff/` 仅实现 Protobuf 消息路由，默认挂载 `UnsupportedExecutor`，收到接续请求返回 `ERR_UNSUPPORTED (16)` |
| **妙享投屏** | `cast` (`lyra_lan` / `miplay`) | ❌ | `services/mirror/` 仅包含会话状态机与 RTP 分片解析，未接入投屏窗口渲染后端（`CastError::NoSink`） |
| **键鼠共享** | `synergy` | ❌ | `services/synergy/` 仅实现 Android KeyEvent 与 `/dev/uinput` 映射，未挂载到运行时会话路由或实现屏幕边缘穿越捕获 |
| **跨端相机** | `cameraCommand` / `cameraPreviewService` | ❌ | `platform/v4l2_camera.rs` 仅封装 `v4l2loopback` 设备节点写入，未实现相机控制信令与视频流接收 |
| **通话流转** | `relayPhoneCall` | ❌ | 仅识别静态 Topic ID `3` 与服务名映射，无通话信令与双向音频流路由实现 |
| **网络协同** | `networkRelay` | ❌ | 仅包含服务名识别，Linux 端未实现热点自动开启或移动网络共享同步 |

## 协议研究与回归测试

运行 Rust 单元与集成测试（使用独立内存数据库与本地回环，不触碰真实账号或系统剪贴板）：

```bash
cargo test --manifest-path rust/Cargo.toml --all-targets
bash -n packaging/desktop_entries.sh packaging/install.sh scripts/package_release.sh
```

抓包、探针和诊断二进制通过显式 `protocol-probes` feature 按需编译，不进入正式发布产物：

```bash
cd rust
cargo run --features protocol-probes --bin xiaomi_ble_probe
```

详细协议逆向记录参见 [`docs/xiaomi_protocol.md`](docs/xiaomi_protocol.md)。
