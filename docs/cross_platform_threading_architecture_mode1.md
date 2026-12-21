# 跨平台单进程多线程架构规范 (`xiaomi_interconnect`)

> 文档状态：现行架构规范
> 适用范围：`src/main.rs`、`src/gpui_app/`、`src/runtime/`（含 `service_threads.rs`、`service_bus.rs`、`service_events.rs`、`control_plane/`）
> 核心不变量：全仓库唯一可执行文件 `xiaomi_interconnect`；GUI 主线程、运行时 `Arc<Runtime>`、入站协议线程与剪贴板监听线程运行在同一进程地址空间内，严禁派生后台常驻子进程或通过本地 Socket JSON-RPC 转发业务数据。

---

## 1. 架构目标与核心不变量

1. **单一可执行产物与单进程模型**：
   - 编译产物仅有唯一二进制 `xiaomi_interconnect`。
   - `LaunchMode::from_args` 解析三种启动角色：`MainWorkspace`（主工作台 + 系统托盘）、`MiShareConfirm`（入站接收确认小窗）、`Hidden`（`--hidden` 静默自启，最小化创建并在关闭窗口时隐藏到托盘）。
2. **零 IPC 序列化开销**：
   - GUI 前端直接通过 `runtime::set_process_runtime` 持有的进程内 `Arc<Runtime>` 调用 `dispatch_daemon_request`。
   - 入站服务线程与运行时之间通过 `runtime::service_bus` 内的强类型枚举通道（`XiaomiServiceMessage` / `XiaomiClipboardCommand`）零拷贝传递事件与指令。
3. **跨平台原生常驻（Linux / Windows）**：
   - 不依赖 Unix Domain Socket 控制守护进程或 `PR_SET_PDEATHSIG` 父子进程绑定。
   - 单实例互斥在 Linux 由 `ui.sock` 唤醒通道保证，在 Windows 由会话内命名互斥体保证；后启动实例只唤醒已有主窗口并立即退出。

---

## 2. 进程内线程拓扑图

```text
┌────────────────────────────────────────────────────────────────────────────────────────┐
│                        单一应用进程 (xiaomi_interconnect)                              │
├────────────────────────────────┬───────────────────────────┬───────────────────────────┤
│    [线程 1] GUI 主线程         │ [线程 2] 入站协议服务线程 │ [线程池 3] 运行时工作线程 │
│      (GPUI + 系统托盘)         │ (xiaomi-inbound-service)  │   (Tokio / 业务 Worker)   │
│                                │                           │                           │
│  ┌──────────────────────────┐  │  ┌─────────────────────┐  │  ┌──────────────────────┐ │
│  │ 系统窗口事件循环         │  │  │ UDP 52117 KCP 监听  │  │  │ 本地剪贴板监听       │ │
│  │ ├─ Lin: GPUI / X11 / Way │  │  │ Auth4 / AccountPair │  │  │ (arboard 防回环轮询) │ │
│  │ └─ Win: Win32 消息泵     │  │  │ Channel RPC 分发    │  │  └──────────────────────┘ │
│  ├──────────────────────────┤  │  └──────────┬──────────┘  │  ┌──────────────────────┐ │
│  │ 状态栏托盘 (tray-icon)   │  │             │             │  │ BLE 扫描/广播/GATT   │ │
│  │ ├─ Lin: SNI D-Bus        │  │  XiaomiServiceMessage /   │  │ (BlueZ / WinRT)      │ │
│  │ └─ Win: Shell_NotifyIcon │  │  XiaomiClipboardCommand   │  └──────────────────────┘ │
│  ├──────────────────────────┤  │             │             │  ┌──────────────────────┐ │
│  │ 视图渲染与模态路由       │  │             ▼             │  │ MiShare / 通知 / 投屏│ │
│  │ 直接调用 Arc<Runtime>    │◄─┴─────────────┴─────────────┼─►│ mDNS 发现与出站会话  │ │
│  └──────────────────────────┘        service_bus (mpsc)    │  └──────────────────────┘ │
└────────────────────────────────────────────────────────────┴───────────────────────────┘
```

---

## 3. 核心线程职责与边界

### 3.1 GUI 与系统托盘主线程 (`src/main.rs` & `src/gpui_app/`)
- **独占系统 GUI 事件泵**：主线程由 GPUI `Application` 独占驱动，负责主工作台（`workspace.rs`）、设置模态窗与状态栏托盘（`tray.rs`）事件轮询。
- **窗口关闭即隐藏**：当运行时处于运行状态时，点击主窗口关闭按钮仅隐藏窗口至系统托盘，后台同步与设备连接不断开；仅托盘菜单「退出」或设置页「停止并退出」才终止进程。
- **内存驻留控制（Linux）**：启动时配置 glibc `M_ARENA_MAX = 2`，并在窗口隐藏或后台空闲周期调用 `malloc_trim(0)` 归还物理内存页。

### 3.2 入站协议服务线程 (`src/runtime/service_threads.rs`)
- **入口与命名**：由 `Runtime::ensure_inbound_service_running` 在名为 `xiaomi-inbound-service` 的专用线程中启动，内部运行 `continuity::session::inbound::run_service(InboundServiceOptions)`。
- **会话与插件复用**：入站线程复用进程级全局 `PLUGIN_HOST`，不重复初始化业务插件；UDP KCP `accept_timeout` 设为 `1s`，保证收到停止信号后最多在 1 个轮询周期内优雅退出。

### 3.3 进程内事件与命令总线 (`src/runtime/service_bus.rs` & `service_events.rs`)
- **事件上行（Inbound $\to$ Runtime/GUI）**：
  - `install_service_event_sink(mpsc::Sender<XiaomiServiceMessage>)` 注册进程内事件接收端；
  - 入站会话产生设备上线、剪贴板到达、互传进度、屏幕状态变更等事件时，直接构造 `XiaomiServiceMessage` 枚举投递至 `read_service_events` 线程处理，并通过 `notify_gui_event()` 唤醒 GPUI 刷新。
- **命令下行（Runtime $\to$ Inbound）**：
  - `send_service_command(XiaomiClipboardCommand)` 直接向入站线程发送强类型命令（如发布文本/图片/文件剪贴板、下发响铃查找指令），无文本拼接或管道序列化。
- **生命周期控制**：
  - `request_service_stop()` / `reset_service_stop()` 通过原子标志位协调入站监听循环与会话工作线程退出，严禁使用信号强杀。

### 3.4 宿主平台适配层 (`src/host/` & `src/platform/`)
- `src/host/`：提供跨平台一致的本机剪贴板监听与防回环（`local_clipboard.rs`）、SQLite 历史库（`storage.rs`）、凭据保管（`credential_vault.rs`）、可交互通知（`notify.rs`）及图标/机型渲染图缓存。
- `src/platform/`：封装平台专属底层能力，包括 Wi-Fi Direct P2P 客户端升级（Linux `nmcli` / Windows `wlanapi`）及 Linux 专属硬件节点（`uinput`、`pipewire`、`v4l2`、`vaapi`）。
