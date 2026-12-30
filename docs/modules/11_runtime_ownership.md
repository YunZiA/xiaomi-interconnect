# 桌面运行时与互联 SDK 的资源所有权

WLAN 绑定失败曾让剪贴板公共发布入口提前返回，连带跳过可用的 BLE 广播。应用还直接从磁盘取广播密钥，并以 WLAN 端口是否绑定代表整个服务是否运行。当前发布入口按开关、服务意图和认证代次准入，然后根据内容与介质选择出站路径。A2 密钥由 SDK 当前认证代次提供。

```mermaid
flowchart TD
    GPUI[GPUI 工作台] --> Store[按业务订阅的 Store]
    Store --> API[Application API 与 AppClient]
    Tray[托盘] --> API
    Bootstrap[主实例启动入口] --> Runtime[Runtime 装配、生命周期与状态]
    API --> Runtime
    Runtime --> Settings[Configuration 与 AccountState]
    Runtime --> Clipboard[ClipboardState]
    Runtime --> Services[PluginHost 与业务服务]
    Runtime --> SDK[InterconnectEngine]
    Clipboard --> History[HistoryState]
    Clipboard --> Publisher[出站历史与回执]
    Publisher --> SDK
    Services --> SDK
    Services --> Compatibility[专用 BLE、P2P、Express 及媒体适配]
    Compatibility --> SDK
    SDK --> Drivers[Linux 与 Windows 驱动契约]
```

## 桌面状态与写入边界

| 状态 | 原装配位置 | 当前所有者与提交方式 |
| --- | --- | --- |
| 配置 | `Runtime` 持有配置及写锁 | `Configuration` 串行落盘、提交内存快照、触发宿主热更新，领域按需读取 |
| 凭据、账号代次 | `Runtime` 的账号方法经历史对象读取凭据库 | `AccountState` 持有凭据库、旧 SQLite 凭据迁移入口及更新锁，`Runtime` 协调身份引导与服务重启 |
| 剪贴板收发 | 出站复用 `SessionBindings` 的历史和停止句柄，接收和监听由 `ClipboardState` 持有 | `ClipboardState` 持有出站发布者、入站交付账本、监视器和恢复规则；发布者按代次装配历史及回执 |
| 本地历史 | 状态已分组，操作散落在 `Runtime` 和控制面 | `HistoryState` 管理 SQLite、内存历史、图片、保留策略及有界事件游标；`Runtime` 负责派发结果和通知 |
| 连接和设备 | 应用兼容会话与原生 SDK 共存 | SDK 独占认证根线路和角色；`TransportState` 持有桌面启动意图、线程、专用路线及设备别名，`PluginHost` 持有业务注册及兼容邮箱 |
| UI 与资源缓存 | UI 经进程级 Runtime 查找 | 启动入口注入 `AppClient`，托盘和窗口共享运行时，订阅与资源缓存按实例隔离，见[模块 12](12_application_api.md) |

发布提交区由 `StopToken` 序列化。文件读入和缩略图生成在进入提交区前完成，提交时复核代次和配置。配置先提交权威快照再更新 SDK 注册，关闭剪贴板时清空 A2 业务字节。旧代次结束时关闭事件端口，取消剪贴板 Stream 等待并清理尚未移交的接收文件。事件端口和命令队列各限 256 项，满载时拒绝新业务事件或命令。SDK 事件遗漏可通过认证快照恢复，历史游标则通过 `gap` 指示需要重新读取权威数据。

## 专用线路

| 能力 | 调用方与所有者 | 保留条件及释放 |
| --- | --- | --- |
| WLAN 认证、MessageCenter、RPC 和 Stream | `InterconnectEngine` 的认证代次，应用通过 `EngineRoutes` 和注册表使用 | 本机监听负责接受反向连接；主动拨号使用独立 UDP Socket。认证和已就绪邮箱分别决定能否开通业务。停止先撤销代次再释放路由、任务和监听 |
| BLE 发现、广播、GATT | SDK 持有角色，平台驱动持有原生连接及适配器 | 扫描观察不能授予发布权限。A2 需要已注册本机身份及实际扩展广播，入槽只代表提交。已认证 Topic 可独立运行，依赖反向 Stream 的主题只进具备完整会话的邮箱 |
| 专用 BLE 业务 | 剪贴板主动拉取、MiShare、响铃和投屏通过 SDK 的 `BleBusinessLink` 开通 | 首包、通知重组、认证和代理由 SDK 管理。确认、补发、取消与回退由业务选择，受运行代次及操作令牌约束 |
| P2P 专用会话 | 互传、投屏和剪贴板按业务使用 SDK 入口 | 被动升级由当前代次的 `P2pClient` 管理，每条 GATT 连接独占 `P2pHandoff`。主动建链由 `P2pDial` 返回持有入组守卫的 `P2pDataChannel`。应用按已协商的服务名消费数据并决定投屏保活。平台驱动执行网络恢复 |
| Express、旧 PC HTTP/WS | MiShare 业务持有专用 TCP 入口和业务任务 | TCP 监听及连接读取使用 SDK 代次的子令牌。文件确认、取消和完成由互传业务判定，发布确认过的业务不隐式跨线路重试 |
| 通知、远程文件、投屏媒体 | 通知与远程文件使用 SDK 注册线路，投屏媒体、声画及用户操作在应用侧 | 通知等待订阅确认。远程文件先确认控制 RPC 再开通数据 Stream。投屏信令、P2P、媒体工作与业务结束分别记录，操作代次隔离迟到回调 |

集中式会话装配已删除。通知路由活动由原生 SDK 业务线程装配，剪贴板 Stream 与专用处理器接收同一出站历史实例。BLE 角色、认证注册表、通用发送队列和实际重连任务由 SDK 持有。应用决定自动连接对象、缓存候选与业务回退时机。

### 远程文件服务的注册与重连

2026-12-28 在 Xiaomi 17（HyperOS 4、Android 17）上以 ADB 只读检查互联服务 `com.milink.service` 18.2.5.0.2611242004。核对安装包的组件清单、静态组网声明和启动逻辑，再读取系统开关和组件启用状态。以下条件仅对应这个版本。

- `MiLinkApplication.onCreate` 触发 `DistFilePermissionSwitchUtil`。初始化时要求本机通过型号检查、安全中心声明跨设备文件授权能力、信任服务达到最低版本。未通过时写入 `supportDistFiles=0`，并由 `LyraUtil.disableNetworking` 禁用文件服务的 `NotifyService`。通过后仍要检查互联及跨设备文件开关。该版本读取开关遇到缺失项时默认允许。
- 启用的 `NotifyService` 通过 `dist_file_networking_service_list` 声明 `DistributedFile` 并接收连接通知。收到请求且取得本机设备标识后，它会启动 `DistributedFileService`。`FSServer` 先启动控制 RPC，再注册 `DistributedFileServer` 数据监听。仅查询到 Android 前台服务组件，无法证明逻辑服务已注册。
- 实测互联总开关已开启，跨设备文件开关未写入。安全中心和信任服务满足依赖，本机未通过该版本的型号检查。`supportDistFiles` 为 0，包管理器记录互联服务自行禁用了 `NotifyService`。未修改开关、组件或权限。其他机型或版本返回同一码时仍需单独确认原因。

小米互联服务 Mac 4.0.5 的 `micontinuity_sdk` 将 `15014` 定义为逻辑连接协议无效，`15021` 表示请求的服务名未注册。桌面端以实际响应为准。控制通道收到 `15021` 时停止本轮连接，数据通道遇到同一码时保留一次延迟重试，以容纳两个监听先后就绪的时间差。最终未注册时暂停该设备的自动连接，手动「重试」会重新探测。目录仅展示实时读取结果或已有索引，实时空目录优先于旧索引。

### 远程文件共享认证

2026-12-30 在 Windows 10 x64 与 REDMI K90 Pro Max（Android 17）上，以同账号、小米电脑身份通过 WLAN 打开文件管理。手机端互联服务版本为 18.2.4.1.2611101027，信任服务版本为 1.2.260807。

两次复现中，信任通道已建立，桌面收到事件 66 后未应答。约 10 秒后手机记录 `shared auth timeout`，文件服务返回 `authFail` 和初始化码 522。对同账号请求以事件 65 返回实际绑定状态后，手机在双方均未绑定时返回初始化码 0，桌面显示 `authorized`。此结果仅覆盖本次未绑定场景。SMB 目录读写仍需支持手机协商的端口。

## 状态与测试覆盖

- `service_requested` 为应用启动意图，`service_running` 由 SDK `Running` 与有效业务端口派生，`listener_running` 还要求本地 WLAN 端点。`running` 保留 v1 的启动意图语义。`engine_state` 与 `wlan_listener_error` 供独立诊断。
- `transport_ready` 来自当前认证 Topic 或专用 BLE 剪贴板通路。已连接设备按规范短 ID 合并 WLAN/BLE 路由并消除已知发现别名。BLE A2 出站能力及提交结果不会制造已认证对端或业务确认。
- 桌面模拟驱动覆盖 WLAN 端口占用、BLE 短文解密及序号、仅 BLE 时缺少长文/文件反向流、重新启动后恢复监听、账号切换和旧广播句柄。SDK 回环覆盖同样降级时的主动 WLAN 认证，邮箱测试验证依赖反向 Stream 的主题在完整会话中断后明确未发送。历史独立测试覆盖有界内存存储、游标溢出与持久化切换。
- 专用 BLE/P2P、Express、手机业务确认与真实桌面锁屏的组合需要真机复测。应用业务协调线程和若干专用异步任务仍在单次操作期间借用其所属 Runtime。原生 SDK 对 BLE 只提供已认证 Topic 的场景仍须保留应用逻辑代理，依赖实际手机协议，不应删去旧适配器后以发现状态替代认证。

## 自动化验收记录

| 检查 | 实际结果 |
| --- | --- |
| 改动前基线 | Linux 全目标编译检查及架构门禁通过。桌面全量测试 380 项通过，MiShare 监听端口重绑断言失败。新增端口占用回归在原桌面发布入口返回 `Err(-2)` |
| 桌面 Linux | `cargo check --locked --all-targets`、`cargo build --locked` 通过。`cargo test --locked --all-targets` 385 项通过 |
| SDK Linux | Core 默认和全部 feature 各 217 项单测及 2 项集成测试通过。Linux 驱动默认、zbus-only、全部 feature 分别 24、26、29 项通过，分别跳过 4、5、5 项硬件用例 |
| Windows MSVC | `cargo xwin check --locked --all-targets --target x86_64-pc-windows-msvc` 通过。Linux 环境直接调用 Cargo 缺少 MSVC `lib.exe`，改用仓库已有的 xwin 工具链 |
| 依赖与静态检查 | Linux、Windows 依赖边界审计、架构门禁及 `git diff --check` 通过 |

验证环境为 Linux 本机、模拟 BLE 驱动和本地回环。Windows 结果为交叉编译检查。真机 BLE/WLAN/P2P 和媒体、接收许可交互尚未复测。
