# 互联 SDK 迁移与验收记录

桌面应用和互联 SDK 保留在同一个 Git 仓库中，SDK 使用独立的 Cargo Workspace。构建边界、业务迁移和真机回归分别记录验收结果。

## 已建立的编译边界

```text
clipboard_sync
  ├── interconnect-sdk/crates/interconnect-core
  ├── interconnect-sdk/crates/interconnect-driver-linux       仅 Linux
  └── interconnect-sdk/crates/interconnect-driver-windows     仅 Windows
```

`interconnect-sdk/Cargo.toml` 为独立 Cargo Workspace，使用独立 `Cargo.lock` 和 CI 入口。原 BLE 帧、GATT、KCP、Channel、D2D、身份及 P2P 协议实现已按职责迁移；桌面过渡模块通过 Core 导出协议原语。在线证书申请受 `account-enrol` feature 控制，默认 Core 不依赖在线申请组件。Core 不包含文件确认、剪贴板 MIME/历史、投屏渲染或桌面配置。

原生 BLE 和 Wi-Fi P2P 平台操作分别留在两个驱动。业务使用 opaque BLE endpoint、对象安全 `GattLink` 及实例级 `BleSessionManager`，不能持有平台原生连接类型。P2P 取消和恢复、端口资源租约及 GATT 分片隔离由所属层维护。

## 当前业务映射

剪贴板出站、专用会话装配及状态资源的近期修改见 [模块 11](11_runtime_ownership.md)。

| 业务 | SDK 契约接入 | 残余兼容路径 |
| --- | --- | --- |
| Messenger、KV、Hotspot | RPC 注册、原生 Engine 认证通道与有界发送 | 旧装配 API 不再由桌面默认 WLAN 路径调用 |
| Handoff、AIoT | 保留已认证的定向兼容应答与实际投屏动作 | 应用接续执行器、AIoT 完整扫描及独立音频投射尚未实现，不宣告整体能力位及业务服务名 |
| shared_channel、ringfind、deviceprofile | 共享通道业务注册及子路由；独立 BLE 业务组合对象 | 既有响铃、设备属性与 BLE 专用协商 |
| notify_trans | 动态 Topic、JSON-RPC 控制面及通用路由活动，由 Runtime 消费原生认证根线路并调度 | 云推送属于主仓；真实手机订阅与注销回归待验证 |
| clipboard | 静态 Topic 与 Stream 注册；出站先记录历史再使用原生 Topic 发布，入站通过原生 Topic 交付本地事件或开通反向 Stream | BLE 专用拉取能力、CLI 探针及本地分类兼容端口仍在；系统剪贴板与历史由业务负责 |
| remote_file | 控制 RPC、数据 Stream；原生业务事件驱动先控后数与有限重试计划 | 真实手机兼容性待重测 |
| file_transfer | 原生 WLAN Stream、独立认证业务根线路、通用 Channel 流、P2P 驱动、实例接收许可与确认；未就绪时先由 SDK 建立认证根线路 | Express 独立数据 Socket、专用 BLE/P2P 路由和历史纯逻辑代理仍需完整端到端兼容回归；不启动旧 WLAN 拨号作为兜底 |
| mirror | 注册信令 RPC、原生 WLAN 根线路开通、BLE 路由续接及 Wi-Fi Direct 数据通道 | 应用决定路线、信令和媒体生命周期，真实手机回归待验证 |
| micloud、synergy | 云业务留主仓；协同仅消费实际实现能力 | 不宣称未实现的线路为已支持 |

## 分阶段检查

| 阶段 | 当前状态 |
| --- | --- |
| Stage 0 基线 | Linux 原始 328 项单测、架构门禁与 Windows x86_64 MSVC 全目标交叉编译通过（2026-12-06） |
| Stage 1 驱动与协议分离 | 三 crate 实体边界、跨平台驱动契约及 Mock 回归已建立；硬件行为需 Stage 5 复测 |
| Stage 2 SDK 契约首条链路 | 真实测试证书认证、逻辑通道、双 Engine KCP RPC、主动发送、关闭及停止通过 |
| Stage 3 独立 Workspace | SDK 独立构建/测试、默认和可选 feature、Linux/Windows 依赖图、关键公共类型版本审计已建立 |
| Stage 4 业务与多实例 | 双 Engine RPC、Stream、静态/动态 Topic、证书及 D2D 重连，BLE Mock 中心端/外设端认证 Topic、队列限额、身份代次失效和停止均有确定性回归。桌面默认切换为 `manage_wlan=true`，旧 WLAN 监听和集中式会话装配已删除 |
| Stage 5 真机回归 | 采用同仓独立 Workspace。Linux 与 Windows 硬件及手机组合仍需回归 |

桌面默认原生模式由 SDK 独占 WLAN 监听、发现、认证根线路和 BLE 平台角色。业务线程从 SDK 快照及已认证事件同步状态，不能在认证失败或不可用时自动启动旧物理监听；过渡装配仅保留业务专用端口。原生迁移不能以选项切换代替真机行为验收。

当前原生 WLAN 的业务数据通道使用独立加密 Socket，包括经认证的直接业务根线路。历史纯逻辑代理／内联业务入口尚未全部接入原生 Router；不通过启动旧 WLAN 服务补齐。BLE 原生根线路支持认证 Topic；纯 BLE 文件反向拉取及中心角色的专用反向流仍不支持，入站长文本在满足已认证地址和代次约束时可复用专用 GATT 拉取。

四类专用 BLE 业务共用 Core 的 `BleBusinessLink`、`BlePhysicalBootstrap`、`BleAuthentication` 与代理通道。SDK 管理首次逻辑开通、分片、认证应答及请求成功后的密钥切换。剪贴板保留后台抢占和显式补发，MiShare 保留确认与取消，投屏保留路线选择和媒体状态，响铃保留停止命令及确认重试。

被动 P2P 升级由 `P2pClient` 按 GATT 连接和逻辑 ID 交接，失败后释放本次请求与网络资源。主动建链由 `P2pDial` 支持互传新建线路和投屏续接线路。路由地址、端口、代理、内联消息和控制连接归 SDK。宿主通过 `P2pServices` 注入业务准入、数据通道接收和共享保活。详见[模块 07](07_netbus_session_architecture.md)。

## 回归环境与范围

自动化回归使用本地回环、虚构设备标识、测试专用证书颁发机构和 Mock 硬件驱动。生产证书验证不包含测试颁发机构，也不以发现、账号哈希或设备短标识替代证书认证。

2026-12-06 原生默认切换前的自动化基线（使用两份独立锁文件，离线锁定解析）：

| 检查 | 实际结果 |
| --- | --- |
| 主应用 Linux `cargo test --locked --all-targets` | 288 项通过，0 失败 |
| SDK Core 默认 feature | 135 项单测、2 项集成测试通过，0 失败 |
| SDK Core `--all-features` | 135 项单测、2 项集成测试通过，0 失败 |
| SDK 独立目录验证 | 仅复制 SDK 源码、Cargo 配置及锁文件到临时目录，复用构建缓存；Core 默认 135 项单测、2 项集成测试通过 |
| Linux SDK 驱动 | 15 项单测通过，0 失败 |
| Windows x86_64 MSVC 主应用全目标交叉检查 | 通过 |
| Windows x86_64 MSVC 独立 Core + Windows 驱动全目标、all-features 交叉检查 | 通过 |
| Linux/Windows Core 默认及 all-features 依赖图、关键公共类型版本 | 通过 |
| `scripts/check_arch.sh` | 通过 |

上述回归覆盖真实本地 KCP 的证书首联/持久化 D2D 快连/密钥缺失回退、双向同时认证、双 Engine RPC 与多块 Stream、静态/动态 Topic、Mock GATT 中心端至外设端的认证与 Topic 双向流转、服务和身份状态变化、旧代次撤销、背压、停止超时、Handler 内停止请求、MiShare 拒绝与迟答、远程文件控制/数据顺序及应用流适配器。主仓单测数量与 Stage 0 不能直接比较，因为原协议测试已物理迁至 SDK，并增加了独立测试。macOS CI 已配置但本机没有执行 macOS 运行验证。

### 2026-12-06 桌面原生模式切换后

| 检查 | 实际结果 |
| --- | --- |
| 主应用 Linux 全目标测试 | 294 项通过，0 失败 |
| SDK Core 默认 feature | 150 项单测、2 项集成测试通过，0 失败 |
| SDK Core 全特性 | 150 项单测、2 项集成测试通过，0 失败 |
| Linux SDK 驱动 | 15 项单测通过，0 失败 |
| Windows x86_64 MSVC 主应用与独立 SDK Core/Windows 驱动交叉检查 | 通过 |
| Linux/Windows 依赖边界与公共类型审计、架构门禁 | 通过 |

新增验证覆盖桌面默认原生配置、未启动业务代次的拒绝、停止代次的锁屏剪贴板不再回放、真实原生 Topic 回调、BLE 角色扩展与 AdvKey 持久化、掉事件后的元数据快照恢复、独立业务根线路及真实数据 Socket、通道租约替换隔离、MiShare 拒绝错误确认与多块文件发送、跨进程数据端口独占。架构门禁禁止桌面重新启用旧 WLAN 监听、拨号、兼容认证装配及重复 BLE 平台角色。

当前没有新增 Linux 或 Windows 真机验证记录。实际硬件回归应至少独立记录下列行为：BLE 发现及角色启停、双向 GATT 长文本与认证、WLAN 剪贴板与 Topic、MiShare 接收许可/取消及完整落盘、投屏控制与退出、手机文件先控后数、P2P 成功入组和失败 WLAN 回退。记录公开型号、系统版本、测试步骤、日期和实际结果；不记录真实设备标识、专有参数或个人目录。

### 2026-12-21 同仓独立 Workspace

应用和 SDK 的源码由同一个 Git 版本固定。应用依赖声明同时指定本地路径和 SDK 版本，升级时需要同步修改应用清单。版本号相同的 API 变更仍需通过应用编译与回归测试。

应用与 SDK 分别使用各自的锁文件。依赖检查从两份清单独立解析 Core 的直接依赖，比较公共类型的版本，允许内部依赖按需选用不同版本。SDK 成员与其声明的路径依赖必须位于 SDK 目录内。仓库根目录的 `bash scripts/verify.sh` 同时运行应用测试和 SDK 验证，避免只测试应用而遗漏 SDK。

### 2026-12-11 可靠性架构收口

在现有 SDK 分层之上，以独立连接任务、逻辑通道租约、RPC/Topic 请求凭据和各业务状态机作为权威状态。响铃、投屏、远程文件、通知、MiShare 与剪贴板的迁移边界与自动化验收见 [可靠性契约](../../interconnect-sdk/docs/reliability.md)。专用 GATT、文件与媒体协议保持独立，不引入第二套旧 WLAN 实现。新增协议行为仍须做手机及平台硬件回归。

### 2026-12-07 结构债清理

- 删除旧 WLAN 入站、出站、子路由及并行客户端工作器，保留 SDK 原生监听和专用 P2P/BLE 业务适配。没有恢复旧监听的配置选项。
- Core 共享类型迁入 `domain`、`host_api` 和 `service_contract`；`sdk` 公开硬件描述、设备发现快照、业务能力、身份及通道契约，不需要宿主为这些类型访问线路 Protobuf。`sdk::protocol` 仍是低层专用传输适配入口，暂未关闭。
- 启动准备不再持有生命周期锁，启动取消、工作者放行和停止通知使用事件驱动。WLAN 监听绑定失败而 BLE 可用时仅降级 WLAN 监听，不广播不存在的数据端点。错误码可被桌面日志直接消费。
- 驱动按 Core 提供的广播过滤、特征组和帧开销工作，不解析业务广播。Linux 双后端拥有适配器、广播与注册生命周期公共边界，Windows 异步操作使用原生异步等待。物理 P2P 网卡互斥租约迁入公共驱动契约。
- 三种 FromFile 业务复用固定 TLV 树的校验和字段读取；已知/未知长度、UTF-8 与关联标签策略仍由业务决定。认证 Protobuf 严格字段校验、MD5 摘要及 BLE 凭据装配也各自收口。
- 四类专用 BLE 公共会话迁入 SDK 的 `session/ble_business.rs`，低层 NetBus 不再反向依赖业务 Channel；交互连接重试、物理等待、通知重组及代理状态统一。MiShare 的单次执行与逐片节奏、剪贴板后台抢占等仍保留业务时序。
- P2P 控制连接的有限重连、物理同步、引入握手构造与确认等待存活判断归 SDK；应用保留精确业务路由与兼容 Socket 上下文。旧连接追踪器及剪贴板同步结果槽的应用适配已移除。
- 此阶段的专用 P2P 路由仍使用过渡装配与业务邮箱。后续交接和路由迁移见 2026-12-20 记录。

本轮自动化验证（离线、锁定依赖）：

| 检查 | 实际结果 |
| --- | --- |
| Linux 主应用全目标测试 | 305 项通过，0 失败 |
| SDK Core 默认 / 全特性（分别执行） | 各 163 项单测、2 项集成测试通过，0 失败 |
| Linux SDK 驱动 bluer-only | 18 项通过、4 项忽略、0 失败 |
| Linux SDK 驱动 zbus-only | 20 项通过、5 项忽略、0 失败 |
| Linux 双后端 feature 全目标编译，主应用默认及 linux-zbus 编译 | 通过 |
| Windows x86_64 MSVC 主应用全目标交叉编译 | 通过（未执行 Windows 原生测试） |
| Linux/Windows 依赖边界、架构门禁、变更空白检查 | 通过 |

新增行为回归包含启动取消及 WLAN 单独降级、D2D 并发合并、BLE 公共状态和线路封装、MiShare 端口绑定重试、设备图与云通知实例隔离、命令修订号、强类型及 JSON 命令兼容、文件传输 HTTP/WS 与归档协议、设备电池信息。忽略项需要真实 BlueZ 或隔离 D-Bus 环境。本轮没有新增真实手机、Windows 或桌面交互实测记录。

### 2026-12-07 后续依赖、驱动与锁契约清理

- 纯 GATT 分帧迁入 `gatt_wire`，专有广播常量归入内部 `wire`；公共认证与通道失败类型、Topic 邮箱值和状态编号由 `domain` 定义。认证存储不再反向引入线路常量，NetBus 不再反向引入 RPC、Topic 注册表或业务 Session。针对三组旧反向依赖增加门禁；生产源文本顶层导入关系检查为 21 个模块，未检测到跨模块强连通分量（不是对宏展开后的完整编译图证明）。
- `AuthenticatedGeneration` 独占共享身份及可信存储，WLAN 监听只是可选介质资源；关闭 `manage_wlan` 后也能使用已注入的 BLE 驱动与完整证书认证。BLE 原生认证模式仍拒绝迁移接口访问或替换可写认证表。回环测试覆盖纯 BLE 首次证书验证、D2D 重连、密钥缺失回退及双向 Topic。
- Linux 扫描、连接、远端 GATT、外设回调和通知统一到中立后端契约，bluer/zbus 双 feature 同时编译，默认 bluer，可按实例显式选择 zbus。
- `SdkErrorCode` 区分数据流取消与对端主动断开；桌面调度按错误码暂停代次失效/背压的连接批次，只在缺少发现端点时使用带证书固定约束的历史地址。
- 通用锁策略位于 `sdk::util::lock_policy`，关键状态锁拒绝毒化值，派生缓存丢弃半更新值后重建，关闭和退登只撤销或清理资源。停止代次提交锁、D2D 事务、运行代次身份、账号凭据、互传确认、SQLite 与 UI 缓存均接入对应边界。尚留有活跃媒体/文件资源、队列和部分持久状态锁的逐域事务治理工作。
- 当时应用 `continuity/` 有 3,262 行，四个业务 BLE 文件合计 3,881 行（含测试）。该阶段保留仍有调用方的专用数据路由、P2P 交接和应用业务时序。

后续阶段最终回归（离线锁定依赖）：

| 检查 | 实际结果 |
| --- | --- |
| Linux 主应用全目标测试 | 315 项通过、0 失败 |
| SDK Core 默认 / 全特性（分别执行） | 各 174 项单测、2 项集成测试通过 |
| Linux SDK 驱动 bluer-only | 23 项通过、4 项忽略 |
| Linux SDK 驱动 zbus-only | 25 项通过、5 项忽略 |
| Linux SDK 驱动双 feature | 28 项通过、5 项忽略 |
| Linux 主应用默认及 linux-zbus 全目标编译 | 通过 |
| Windows x86_64 MSVC 全目标交叉编译 | 通过 |
| Linux/Windows 依赖审计、架构门禁与空白检查 | 通过 |

新增确定性回归覆盖纯 BLE 模式、毒化提交拒绝、身份快照隔离、互传确认拒绝、连接错误分支与后端映射。所有实际执行的自动化测试均无失败；忽略项与 Windows 原生硬件行为仍等待真实环境验证。

### 2026-12-07 局部并发缺陷回归

停止令牌使用保留终止状态的 `watch`；启动准备失败时先关闭工作者门闩再回收资源，宿主回调异常也会恢复生命周期。测试覆盖停止先于首次 poll、待完成 BLE 工厂取消、宿主及外设工厂 panic 后重启、启动期间改名及 WLAN/BLE 同时失败。GATT 连接和断开回调在锁外执行，验证重入断开与异常回调后的资源回收；失效的广播发布句柄统一返回 `Disconnected`。

本轮 Linux 主应用全目标测试 333 项通过；SDK Core 默认和全特性分别 183 项单测、2 项集成测试通过；Linux 驱动 bluer-only、zbus-only、双 feature 分别 23、25、28 项通过（硬件/隔离 D-Bus 忽略项分别 4、5、5）。Linux 默认与 zbus 主应用编译、Windows MSVC 全目标交叉编译、架构门禁及脚本语法检查均通过。没有新增真机验收记录。

### 2026-12-20 专用 BLE 与 P2P 通道迁移

四个业务客户端使用 SDK 的首包、握手、普通逻辑确认和代理通道。被动交接仅保存当前 GATT 的待处理请求，移除了无消费者的失败服务端缓存和对应的 WLAN 回退提示。主动 P2P 连接通过 SDK 新建或续接，集中式 `SessionBindings` 已拆除。互传业务开始后的失败禁止切换介质重发。

Linux 本机通过模拟 GATT、模拟入组驱动和真实 KCP 回环验证。用例覆盖物理拒绝与迟到确认、写失败保留旧密钥、换钥清理、独立根线路、MessageCenter 子路由、BLE 续接双引入、目的地址隔离、入组取消和共享链路保活。桌面全目标 381 项通过，SDK Core 默认与全特性各 233 项单测和 2 项集成测试通过。Windows x86_64 MSVC 全目标交叉编译、双平台依赖审计和架构门禁通过。未验证手机 BLE 互操作、真实切网恢复、投屏播放或 Windows 原生运行。
