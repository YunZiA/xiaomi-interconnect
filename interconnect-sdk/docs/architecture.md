# SDK 运行架构与契约

## 编译期边界

`interconnect-core` 持有线协议与中立基础设施。两个平台驱动只通过 `driver_api` 依赖 Core；平台原生连接对象、适配器及物理网络租约留在驱动中。宿主负责配置、已部署身份提供、操作系统能力快照和具体业务，SDK 不访问应用全局单例。

SDK 公共入口为 `sdk`。`sdk::protocol` 暂时暴露保留下来的中立协议原语供应用旧线路迁移；这些不是承诺永久稳定的宿主门面。业务专用协议不能迁入 Core。

## 错误契约

`InterconnectEngine`、`EngineRoutes` 的开通路由及状态操作、BLE 扩展注册与广播更新返回 `SdkResult<T>`。`SdkErrorCode::as_str()` 是稳定的机器可读分类；枚举可扩展，宿主需保留未知分类的处理分支。错误显示文本不是稳定 API。`SdkError` 保存原有 `anyhow::Error` 及底层类型，认证、GATT、P2P、通道背压与 I/O 错误按类型映射，不解析诊断文本。内部协议和宿主处理器仍可使用 `anyhow::Result`。

直接发送失败保持 `ChannelSendError::Closed` / `Backpressure`，两者均可读取错误码、取回原载荷；`EngineRoutes::send_or_open` 是类型化入口，旧 `send_or_open_channel` 仍仅返回载荷供迁移调用方使用。携带初始载荷的路由开通若因其超出容量而失败，`SdkError::into_cause` 保留 `ChannelSendError`。`EngineEvent::ChannelError` 提供相同稳定分类和诊断文本；事件或入队成功都不代表对端已处理。

## 所有权

每次 Engine 启动创建新的停止令牌、发现实例、会话注册表、主题序列和工作任务集合。引擎停止首先标记代次失效，再释放发现、BLE 角色和工作线程；停止超时保持 `Stopping`，不会开启第二次清理或允许新代次覆盖旧资源。

服务注册表属于 Engine；服务禁用关闭旧发送租约及待创建通道。重新启用服务不复活旧句柄。每个 `ChannelSender` 严格对应当前对端和通道邮箱，而不是跨通道重用的设备发送接口。服务别名和路由键遵循同一冲突约束，禁止两个服务使用同一裸名称。

BLE 的 `BleSessionManager` 绑定具体驱动和运行代次；opaque endpoint 仅可由创建它的驱动解析。BLE 观察不等于认证。Engine 可通过发现端点启动中心端认证，外设端通过 GATT 收包启动同一认证流程；双向均需完整证书或与可信身份绑定的 D2D 认证，再建立 MessageCenter 路由。支持 MessageCenter 的已认证 BLE 链路只收发 Topic，不消费 WLAN 逻辑数据通道创建请求。同一对端存在 WLAN 时优先由 WLAN 消费待发 Topic。

已注册本机身份、可信存储、FCC0 广播密钥和设备信息归属 SDK 认证代次。`BleAdvertisementPublisher::publish_encrypted_a2` 使用该代次密钥，并要求实际扩展广播可用。WLAN 监听绑定失败时，有可用 BLE 角色的代次可以继续运行。主动 WLAN 认证使用独立 Socket，`wlan_connect_ready` 与 `wlan_endpoint` 分别表达这两种能力。业务需要反向 Stream 时，使用 `TopicAudience::StreamCapable` 限制可领取主题的会话，完整连接失效后该主题不会降级到只支持 Topic 的 BLE 会话。

物理资源限制与实例隔离是不同的概念。同一物理蓝牙适配器或 Wi-Fi 网卡可能必须独占，驱动负责租约及停止后恢复；不能因共享物理资源而共享身份、路由、业务队列或认证状态。

## WLAN 认证与数据通道

Engine 原生 WLAN 模式拥有真实 KCP 监听器和主动物理连接。首次连接经过同账号证书认证，已知对端的后续连接可使用与可信证书记录、账号、索引绑定的 D2D 密钥快速认证；不满足条件时执行完整证书认证。发现短 ID、账号哈希、IP 和 Socket 端口都不是认证凭据。

逻辑通道建立需通过服务启用状态、对端身份、信任及介质策略。协商的数据连接使用现有 Channel RPC 加密传输，逻辑路由结束时撤销数据连接租约。业务回调只在认证完成后运行。

除 MessageCenter 根线路外，可接受明确注册的业务自身作为物理根线路；证书或可信 D2D 认证及线路配置检查不变，该线路不拥有 MessageCenter Topic 与其他服务的开通邮箱。当前原生业务数据传输通过独立加密 Socket，旧纯逻辑代理不自动切换到兼容监听。

RPC 投递队列按消息数和字节数限制；待开通道队列同样有限。背压错误保留调用方原载荷，广播入队在各目标队列上全有或全无。发送成功仅指已接受入队，不承诺对端已经处理。

主动连接任务、逻辑通道租约与单条 RPC 请求分别持有可查询的权威状态，详细转换及取消边界见[可靠性契约](reliability.md)。状态通知可丢失，业务不得从通道存在或单次事件推断请求已提交。

Stream 与 RPC 共用服务注册表但一个服务标识只对应一种处理器。`open_stream_channel` 返回 `StreamOpenHandle`，表示协商已入队、可查询或关闭租约；实际 `EncryptedChannelStream` 在 Handler 的独占同步工作线程内借用 KCP 会话。这是方案中直接返回流对象契约的同步实现形式，避免将可变 KCP 会话跨线程共享。`receive_to_writer`、`send_from_reader` 实现已有块长度、流许可、偏移校验和终态确认。应用负责显式接收许可、Reader/Writer、文件名、路径和临时文件落盘。流传输在代次、服务或通道租约被撤销时取消。

Topic 处理器独立注册静态 ID 或动态名称。主题序列属于运行代次；同一个物理会话拥有主题发送消费权，禁用的注册主题不会被转发到旧分发路径。`broadcast_topic` 对当前认证对端集合全有或全无入队。旧应用历史兼容序列通过 `broadcast_prepared_topic` 显式绑定当前传输代次，保留其入站物理会话优先规则；不得用于原生模式绕过序列分配。未认证的逻辑路由不能调用注册的业务处理器。

## 当前迁移边界

原生 Engine 模式的独立测试使用测试专用颁发机构和实际证书/逻辑认证、真实本地 KCP 线路覆盖 RPC、Stream、Topic 与重启快速重连，生产认证行为不因测试改变。

桌面主仓默认使用原生 Engine（`NetworkConfig::manage_wlan=true`）。发现、WLAN 监听、认证、根线路和 BLE 平台角色由 SDK 独占；尚无注册证书时运行发现代次，身份就绪后撤销旧代次、重新装配业务并启动认证监听。Runtime 只消费已认证事件、当前代次快照以及受约束的发送句柄，不再启动旧 WLAN 入站服务。剪贴板历史、通知周期活动、远程文件开通计划以及专用业务数据通道仍由应用持有。

`manage_wlan=false` 和旧装配 API 仅供显式迁移使用。桌面端已删除集中式会话装配。专用 BLE 逻辑通道使用 `BleBusinessLink` 处理物理确认、复用超时和认证首包，业务选择开通策略并消费业务消息。

Wi-Fi Direct 的被动升级使用 `P2pClient` 与每条 GATT 连接独占的 `P2pHandoff`。主动建链通过 `P2pDial` 新建或续接逻辑通道。Core 管理 KCP、逻辑路由、代理、端口协商和入组守卫。宿主通过 `P2pServices` 提供服务准入、已协商 Socket 处理和同对端共享保活策略。失败的交接不保留监听器，恢复原网络不会自动重发业务。回环测试只覆盖协议和模拟驱动生命周期，真实手机和平台网络切换仍须硬件回归。
