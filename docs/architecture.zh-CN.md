# 项目架构

> [English](architecture.md) | **简体中文**

本文档说明桌面应用、后台守护进程、互联业务服务和独立 SDK Workspace 的边界。贡献流程见根目录的 [`CONTRIBUTING.zh-CN.md`](../CONTRIBUTING.zh-CN.md)，构建和验证命令见[源码构建与打包指南](build.zh-CN.md)。

## 架构概览（桌面应用 + 独立互联 SDK Workspace）

桌面应用和[互联 SDK](../interconnect-sdk/README.zh-CN.md) 由同一 Git 仓库管理。应用位于 `src/`，通过 Cargo 路径依赖接入 `interconnect-sdk/` 下的独立 Workspace。[`scripts/check_arch.sh`](../scripts/check_arch.sh) 和 SDK 依赖检查负责验证单向依赖。

1. **多角色单二进制、守护进程与前端层 (`src/main.rs`、`src/daemon/`、`src/ipc/`、`src/gpui_app/`)**：
   - `ProcessRole` 在 `main()` 最早阶段分流 6 种启动角色：`LaunchOrActivate`（默认入口：唤醒已有后台或成为后台并拉起 `--ui`）、`DaemonOnly`（`--daemon` / `--hidden` 静默常驻后台与原生托盘，零 GPUI/GPU 依赖）、`Ui`（`--ui` 独立主界面子进程）、`MishareConfirm`（`--mishare-confirm` 入站接收确认弹窗）、`MirrorWindow`（`--mirror-window` 独立投屏渲染窗口）与 `ConfigureFirewall`（`--configure-firewall` 一次性配置 Windows 防火墙入站规则）。
   - UI 子进程通过本地 IPC 与 [Application API](modules/12_application_api.md) 的 `AppClient` 按业务域订阅 `Store`；关闭主窗口后 `--ui` 进程直接退出释放图形资源，常驻后台继续维持连接与托盘。
2. **运行时装配与控制面 (`src/runtime/`)**：
   - **守护进程独占运行时**：常驻后台进程独占 `Arc<Runtime>`，集中实现 SDK 所需的 `HostAdapter`、`IdentityProvider`、`DriverFactory`、`ServiceRegistration`（含电脑/平板与 MacBook 独立身份切换 `device_profile`）、自动更新调度（`updater.rs`）与 `control_plane/`，负责生命周期管理与全局快照聚合。
3. **互联业务服务层 (`src/services/`)**：
   - 剪贴板、互传、投屏、远程文件、响铃和通知等业务分别维护协议适配器，通过 SDK 的 `ServiceRegistry`、`TopicRegistry` 与流式或 RPC 通道接入互联能力。需要处理蓝牙 GATT 消息的业务在各自的 `ble_gatt.rs` 中实现适配。
   - `services/mirror/` 管理投屏的媒体解码、音频输出和独立的 wgpu 渲染窗口。视频解码器位于 `media/decoder/`，包括 libavcodec、Windows Media Foundation 和 macOS VideoToolbox 等后端。
4. **跨平台互联 SDK (`interconnect-sdk/crates/`)**：
   - **`interconnect-core`**：零 UI、零业务、零硬件库依赖的纯协议与会话内核，提供 `InterconnectEngine`、设备发现（mDNS）、证书与 D2D 认证、KCP / P2P 协商、Channel RPC / Stream、`MessageCenter` Topic 与 BLE/P2P 驱动契约（`driver_api`）。
   - **`interconnect-driver-linux` / `interconnect-driver-windows` / `interconnect-driver-macos`**：通过实现 `BleDriver`、`WifiP2pDriver`、`GattLink` 与网络状态接口，封装各自平台的 BlueZ D-Bus / NetworkManager、WinRT BLE / WLAN API 与 macOS CoreBluetooth / CoreWLAN 原生细节。
5. **系统宿主与平台适配层 (`src/host/`、`src/platform/`)**：
   - `host/` 封装桌面剪贴板监听（`arboard` / macOS 原生桥接）、SQLite 历史库、三端系统凭据保管（Linux Secret Service / Windows DPAPI / macOS Keychain）、编译期静态目录脱敏日志与诊断导出（`host/logging/`）、自动更新下载与校验（`host/updater/`）、系统通知、图标与机型图缓存；
   - `platform/` 提供网络接口、Wi-Fi P2P 驱动桥接、防火墙、虚拟输入与电池状态等平台能力。

```text
┌──────────────────────────────────────────┐          ┌──────────────────────────────┐
│  GPUI (--ui / confirm) · wgpu (mirror)   │          │  小米手机 / 平板 (HyperOS)   │
│    │ Store → AppClient ◄── IPC ──►       │          │                              │
│  Daemon / Tray (src/daemon, src/ipc)     │          │  milink / mi_connect_service │
│    ▼                                     │          │                              │
│  Runtime 装配与服务层 (src/runtime,      │          │                              │
│    src/services, src/host, src/platform) │          │                              │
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

## 后台驻留与系统集成

在 Linux、Windows 与 macOS 登录桌面上，小米互联遵循多进程轻量驻留策略：

1. **零 GPU 后台守护进程与按需界面**：后台守护进程（`--daemon`）常驻持有互联运行时与系统状态栏/菜单栏托盘，不初始化 GPUI 图形上下文；关闭主窗口时 `--ui` 子进程直接退出释放全部 GUI/GPU 内存，运行时、剪贴板同步与设备连接继续工作，只有托盘“退出”或设置中的“停止并退出”才结束后台进程。登录自启在 Linux / Windows 通过系统自启项、在 macOS 通过 `~/Library/LaunchAgents` 原生 plist 启动 `--daemon`；macOS 下通过 `LSUIElement=true` 保证仅主窗口打开时显示单个 Dock 图标。多实例互斥由后台单实例锁与本地 IPC 保证，后启动的实例只会唤醒已有窗口。
2. **连接自动化**：自动检测网卡和蓝牙状态，完成设备发现、双向认证并保持保活；网络切换或断开时自动重连。
3. **应用进程分组（Linux）**：在支持 systemd 用户会话的环境中，主进程自动注册 `app-com.xiaomi.interconnect-<PID>.scope`，系统监视器会把该进程与它的工作线程统一归入「小米互联」。

## 项目结构

```text
xiaomi-interconnect/
├── interconnect-sdk/                   # 互联 SDK，独立 Cargo Workspace
│   ├── Cargo.toml / Cargo.lock         # 独立 Workspace 清单与锁文件
│   ├── README.md / README.zh-CN.md     # SDK 英文 / 简体中文说明文档
│   ├── crates/
│   │   ├── interconnect-core/          # 协议内核（wire/auth/identity/discovery/netbus/p2p/channel_rpc/sdk/driver_api）
│   │   ├── interconnect-driver-linux/  # Linux 原生 BLE (BlueZ) 与 Wi-Fi P2P (NetworkManager) 驱动
│   │   ├── interconnect-driver-windows/# Windows 原生 BLE (WinRT) 与 Wi-Fi P2P (WLAN API) 驱动
│   │   └── interconnect-driver-macos/  # macOS 原生 BLE (CoreBluetooth) 与 CoreWLAN 网络/热点恢复驱动
│   ├── docs/                           # SDK 架构、可靠性与 BLE 驱动契约文档
│   └── scripts/                        # verify.sh 与 check_dependencies.py
├── src/
│   ├── main.rs                         # 桌面主程序的多角色入口（daemon / --ui / confirm / mirror / firewall）
│   ├── paths.rs                        # 数据目录与平台路径解析
│   ├── daemon/                         # 常驻后台守护进程、单实例锁、三端原生托盘与子进程监管
│   ├── ipc/                            # 本地跨进程通信服务端/客户端与订阅桥
│   ├── i18n/                           # 系统语言识别、应用语言偏好与文案查询
│   │   ├── locales/                    # localnx 编译期校验的 zh-CN.toml 和 en-US.toml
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
│   └── platform/                       # 网络接口、Wi-Fi P2P 驱动桥接、防火墙、虚拟输入与电池状态
├── docs/
│   ├── images/                         # README 展示用的脱敏界面截图（不编入二进制）
│   ├── modules/                        # 核心模块与架构重构技术文档（01–16 + 索引）
│   ├── architecture.md / architecture.zh-CN.md # 项目架构文档（英文 / 简体中文）
│   ├── build.md / build.zh-CN.md       # 源码构建、打包与回归验证（英文 / 简体中文）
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
├── CONTRIBUTING.md / CONTRIBUTING.zh-CN.md # 贡献流程与代码规范（英文 / 简体中文）
└── README.md / README.zh-CN.md         # 面向终端用户的项目主页（英文 / 简体中文）
```

桌面主程序 `xiaomi_interconnect`（`src/main.rs`）是 `cargo run` 的默认目标。Linux 发布脚本还会启用 `linux-p2p-helper`，构建并打包独立的 [`xiaomi-p2p-client`](../interconnect-sdk/crates/interconnect-driver-linux/src/wifi_p2p/helper/main.rs)。它只在单次授权期间处理 Wi-Fi Direct 入组，父进程关闭输入后会清理本次申请的组。

应用构建使用根目录的 `Cargo.lock`，独立验证 SDK 时使用 `interconnect-sdk/Cargo.lock`。两者共用根目录的 `target/`，运行 `cargo clean` 会同时清理这份共享缓存。升级 SDK 版本时，同步更新应用清单中的版本要求，并运行 `bash scripts/verify.sh`。
