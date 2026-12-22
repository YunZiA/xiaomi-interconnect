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
   - 启动入口把所属 `Arc<Runtime>` 注入 GPUI 的类型化客户端，客户端直接调用应用方法。Unix 单实例命令通过独立文本适配器进入兼容 API。
   - 业务线程与发起任务通过强类型事件及有界命令端口通信，端口失效和满载会反馈给调用者。
3. **跨平台原生常驻（Linux / Windows）**：
   - 不依赖 Unix Domain Socket 控制守护进程或 `PR_SET_PDEATHSIG` 父子进程绑定。
   - 单实例互斥在 Linux 由 `ui.sock` 唤醒通道保证，在 Windows 由会话内命名互斥体保证；后启动实例只唤醒已有主窗口并立即退出。

---

## 2. 进程内线程拓扑图

```mermaid
flowchart LR
    UI[GPUI 主线程和托盘] --> Backend[类型化 Backend 与 Store]
    Backend --> Runtime[应用 Runtime]
    Runtime --> Monitor[剪贴板采集线程]
    Runtime --> Business[SDK 业务协调线程]
    Runtime --> Engine[SDK Engine]
    Engine --> Discovery[mDNS 与 BLE 发现]
    Engine --> WLAN[KCP 监听和认证会话]
    Engine --> BLE[原生 BLE 角色]
    Engine --> Business
    Business --> Workers[互传、投屏、通知与远程文件]
    Business -->|快照修订| Backend
```

---

## 3. 核心线程职责与边界

### 3.1 GUI 与系统托盘主线程 (`src/main.rs` & `src/gpui_app/`)
- **桌面事件**由 GPUI 前台任务处理。托盘菜单、图标点击、单实例激活和闪烁请求按事件唤醒，互传接收请求通过实例独立的队列逐项送达。Linux 和其他 Unix 平台使用本地套接字，Windows 由系统线程池等待命名事件。
- **短期定时**只用于启动隐藏、Windows 抬窗重试和托盘闪烁。启动隐藏等待 80 ms，显式激活会取消隐藏。Windows 最多额外抬窗五次，每次间隔 80 ms。闪烁期间每隔 240 ms 切换图标，三次高亮后恢复常态并停止计时。
- **窗口关闭即隐藏**：当运行时处于运行状态时，点击主窗口关闭按钮仅隐藏窗口至系统托盘，后台同步与设备连接不断开；仅托盘菜单「退出」或设置页「停止并退出」才终止进程。
- **Linux 内存管理**在启动时配置 glibc `M_ARENA_MAX = 2`，单独每 15 秒调用一次 `malloc_trim(0)`，与托盘事件解耦。

### 3.2 SDK 业务协调线程 (`src/runtime/service_threads.rs`)

`Runtime::start_xiaomi_inbound_service` 启动 SDK 代次及 `xiaomi-sdk-business` 线程。SDK 自己持有普通 WLAN、发现、认证与 BLE 角色。协调线程消费 SDK 快照和事件，并使用已有 `PluginHost` 推进原生业务计划；`SessionBindings` 单独装配专用兼容线路。

### 3.3 进程内事件与命令总线 (`src/runtime/service_bus.rs` & `service_events.rs`)

- `RuntimeServiceBus::install` 注入当前代次的 `ServiceEventSink` 和 `XiaomiServiceCommandBus`，业务协调线程消费入站剪贴板和远程文件连接计划等事件。GPUI 通过 watch 修订号刷新权威快照。
- 停止时先撤销 `ServiceStopToken`，再关闭旧端口并清理缓冲的未接收文件。运行线程的职责与专用路径见 [模块 11](modules/11_runtime_ownership.md)。

### 3.4 宿主与平台适配层 (`src/host/`、`src/platform/` 与 `interconnect-sdk/crates/interconnect-driver-*`)
- `src/host/`：提供跨平台一致的本机剪贴板监听与防回环（`local_clipboard.rs`）、SQLite 历史库（`storage.rs`）、凭据保管（`credential_vault.rs`）、可交互通知（`notify.rs`）及图标/机型渲染图缓存。
- `src/platform/` 与业务媒体模块持有本机媒体、输入和系统资源。BLE 与 Wi-Fi Direct P2P 平台驱动通过 `interconnect-sdk/crates/interconnect-driver-{linux,windows}` 接入 `InterconnectEngine`。
