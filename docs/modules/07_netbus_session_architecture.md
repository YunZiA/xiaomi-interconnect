# NetBus 会话与业务出站边界

> [SDK Core](../../interconnect-sdk/crates/interconnect-core/src/lib.rs) 持有 NetBus、会话注册表、P2P 会话和 BLE GATT 传输。Wi-Fi P2P 原生驱动位于 `interconnect-sdk/crates/interconnect-driver-{linux,windows}`。主仓保留业务处理器与运行代次装配。最新边界与验收见[模块 10](10_sdk_migration.md)与 [SDK 架构文档](../../interconnect-sdk/docs/architecture.md)。

本文说明原生 SDK 普通 WLAN 路线与应用专用 BLE/P2P 业务适配的模块契约。下文 SDK 内部路径相对
`interconnect-sdk/crates/interconnect-core/src`；应用路径相对 `src`。线路字段和时序仍以 [线路不变量规范](../xiaomi_continuity_wire_invariants.md) 为准。

## 公共协议状态

同一对端和服务的 RPC 仍共享双向邮箱。流式服务的入站处理器与出站拉取分占两个位置，同方向的新入站流只替换旧入站流。两者共同受服务开关、认证会话、运行代次约束。入站流不接收 RPC 广播，路由列表按对端和服务去重。

- SDK `netbus/routes.rs`：`NetBusSessionEngine` 持有物理同步阶段，统一物理等待窗口、超时转换、连接 ID 生成与逻辑路线寻址。
- SDK `session/ble_business/link.rs` 的 `BleBusinessLink` 统一剪贴板、互传、投屏和响铃的首包与通知重组。物理确认与 450 毫秒复用超时只触发一次开通，明确拒绝立即终止。投屏优先处理物理响应内嵌的逻辑帧，缺少认证材料时不发送裸请求。完整认证后的请求写入成功才安装新密钥。
- SDK `session/ble_business.rs` 提供同账号认证、交互连接与代理通道。MiShare 只尝试一次，投屏与响铃可按业务策略重试。剪贴板保留后台让路、静默窗口补发及不重建进行中认证的策略。
- SDK `ble_proto/client.rs`、`gatt_wire/framing.rs`、`ble_proto/session_manager.rs`：通过 `GattLink` 统一不同平台的 ATT 写入及通知流；分片、序号、节流、同设备串行与代次撤销由 SDK 管理。业务不获取平台原生句柄。
- SDK `session/wlan_auth.rs`、`session/wlan_rpc.rs`、`session/wlan_topic.rs`：普通 WLAN 认证、MessageCenter 与业务 RPC/Stream 只由原生 Engine 负责；不运行旧应用层物理监听及出站拨号。
- 入站 WLAN 快速连接等待 `ResponseAck` 时，若对端发来 `AuthHandshake`，由 `session/wlan_rpc/inbound_auth.rs` 绑定物理连接已验证的身份重新认证。认证只更新当前逻辑路由的密钥。对端可用新密钥重发原请求或直接确认，重发请求须与原请求一致。只有收到加密成功确认后才交付数据端口。排查手机发送应用时，先检查此阶段是否完成，再跟踪 [投屏信令](06_screen_mirroring.md#33-手机发送应用与多屏关联)。
- 重新认证与确认都必须沿用原逻辑连接及双方的通道编号。编号不匹配的断开帧仅记录诊断信息，不能改变原路由状态。
- 应用 `continuity/netbus/service.rs`：保留专用 P2P 兼容线路的服务名分类，`pcmanager` 包名前缀不能单独作为互传依据；不存在真实线路的 Synergy 不会被误判成互传。
- SDK `ble_proto/roles.rs`：BLE 中心和外设角色所有权由当前 Engine 代次管理。

## P2P 平台与传输边界

- SDK 两个平台驱动的 `wifi_p2p` 负责能力探测、入组与原网络恢复，通过共用驱动契约接收网络参数，并以接入守卫维护网络生命周期。
- SDK `transport/p2p/negotiation.rs`、`association.rs`、`control.rs` 负责介质声明、升级协商、网卡关联、有限控制连接重试、物理同步及 ClientIntroduction；确认等待的线路存活判断也由 SDK 管理。
- SDK `session/p2p/handoff.rs` 按 GATT 连接隔离待交接请求，按逻辑连接 ID 一次消费。等待期间只保存请求，120 秒后失效。换钥、断开、代次停止或升级失败均不能复用旧请求。先写完 BLE 应答，再启动入组。
- SDK `session/p2p/inbound.rs` 与 `routes.rs` 持有被动升级的控制连接、逻辑地址、端口和代理。业务数据按本地目的地址分派，断开或替换路由撤销对应数据通道。主路由断开后，仅同一对端仍有共享业务时保留链路。
- SDK `session/p2p/dial.rs` 负责主动新建根线路或者续接 BLE 逻辑地址。续接沿用原通道客户端，依次发送引入和携带引入的确认。`P2pDataChannel` 持有数据、控制连接和入组守卫，业务结束或失败即释放。平台网络恢复与业务选择下一条路线相互独立。
- 应用 `runtime/p2p_services.rs` 仅适配当前代次的服务准入、已协商 Socket 分派与共享投屏保活。已注册业务按真实介质和身份进入 SDK 注册表。旧互传路径仍需人工确认。
- `scripts/check_arch.sh` 阻止传输协议再次进入平台层，阻止 BLE 业务绕过公共物理同步与原生句柄边界。

## 身份与生命周期

`ShortDeviceId` 表示四字节短 ID。完整十六进制摘要与证书 DID 分别解码，不再将全长十六进制误解成 Base64。`PeerIdentity` 在已认证的 WLAN 会话中携带短 ID、证书 DID 及可选网络端点；名称和 IP 不作为持久业务身份。旧业务 API 的非设备标识保留兼容处理。

`ServiceStopToken` 隶属一次 Engine 运行代次；停止后不可复位旧实例的信号。BLE GATT Server 握手表由所属运行实例持有，而不是进程级静态表。Express 控制消息分片由单条通道的 `MishareControlSession` 重组。

## 出站投递

1. SDK 原生 WLAN 先注册已认证身份（`PeerAuthenticated`），但此时连接仍可能处于 MessageCenter 初始化中，不具有业务开通或 Topic 邮箱所有权。只有完成初始化后才原子提交 `MessageCenterReady` 并接管尚未被旧就绪连接取走的任务。未就绪连接不能抢占已就绪连接，也不能维持已断开的业务租约。
2. 业务层按 `ShortDeviceId` 和服务名请求 `send_or_open_channel`。已有或正在创建的业务通道接收出站数据；未打开通道由所属物理会话线程消费一次创建请求。
3. 通用 RPC 的通道工作线程只处理所注册服务的入站包和出站邮箱。投屏、远程文件等具有专用启动或流式数据流程的业务保留原有协商，从协商完成的通道注册出站邮箱。
4. 邮箱使用 RAII 注册守卫。替换通道时，只有当前注册可领取排队请求；旧守卫退出不能注销新通道。`ChannelSender` 的租约快照区分协商、确认、实际工作者建立及终止；`DeliveryReceipt` 独立跟踪 RPC 与 Topic 的请求领取、提交、明确未发送或结果未知，未领取消息迁移时保留请求身份。宿主不能凭有界异步通知或通道状态决定重试。远程文件读取控制通道确认后开通数据通道，并以实际数据租约而非延迟计时判定就绪；通知流转读取实际通道与订阅交付状态。热点、接续、KV 同步、Messenger 的定向数据按对端分桶。详见 [SDK 可靠性契约](../../interconnect-sdk/docs/reliability.md)。

投递计数表示数据已交给会话/通道邮箱，不代表手机业务层已确认。

## 兼容性边界与验证

- 原有 MessageCenter 剪贴板发布、P2P 升级、响铃、投屏专有信令、通知订阅和文件流式传输仍保留其业务适配器。不得为统一实现而改变线路信任级别、设备类型或保活时序。
- 专用 BLE 和 P2P 通道按各自的开通协议运行。已协商 Socket 按服务名定向分派，缺少已验证身份时只保留旧互传的人工确认入口。端点地址不构成身份或免确认授权。
- 2026-12-05：Linux 兼容依赖的隔离构建中执行 Rust 全量单元测试，233 项通过、0 项失败。覆盖会话注册替换、路由匹配、身份格式转换、分片连接隔离、定向业务队列。工作区正在并行升级 GPUI，隔离测试沿用升级前依赖和对应文本输入组件；未进行本轮真机 BLE/WLAN/P2P 联调，不能将单元测试结果等同于各机型实测。
- 2026-12-06：当前工作区通过 Linux `cargo check --offline --all-targets`、Windows
  `cargo xwin check --offline --all-targets --target x86_64-pc-windows-msvc`，以及
  架构静态门禁。隔离数据目录执行全量测试（单线程）：308 项通过、0 项失败。
  新增测试覆盖模拟 GATT 链路双格式重组和 ACK 回退、BLE 物理介质策略、
  WLAN 子路由阶段与目标 ID 校验、P2P 线路配置转换及投屏最新帧信箱。
  本轮未进行真机 BLE/WLAN/P2P、Windows 运行或实际投屏画面联调。
