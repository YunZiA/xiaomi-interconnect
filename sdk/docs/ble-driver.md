# BLE 驱动契约与平台差异

本文件描述 SDK 内已经实现的 BLE 编译边界、平台接入方式及尚需真机验证的范围。

## 公共契约

- `interconnect-core/driver_api` 提供 `BleDriver`、角色资源句柄、
  `GattConnector`、对象安全的 `GattLink`、`GattServiceConfig` 以及外设请求与通知契约。
- `BleEndpointScope` 由单个驱动实例持有。扫描产生的 `BlePeripheralId` 是驱动
  签发域内的不透明物理标识，不是对端认证身份。Linux/Windows 现有中心角色接入使用
  六字节地址；抽象允许其他驱动提供不带地址的原生标识。
- Linux/Windows 驱动把扫描端点和系统报告的地址类型随广播观察交给 Core。
  `BleSessionManager` 保留本代次的观察端点，既有地址型业务调用优先使用该端点。
  驱动在原生连接前校验签发域和地址一致性；不同实例不能复用彼此的端点。
- `BleRoles` 分别持有扫描、广播、外设角色资源；中心角色的连接锁、交互优先级、
  已建立链路、观察端点由所属代次的 `BleSessionManager` 持有。
- `ble_proto` 中的纯广播字节编解码、0x55AA/FDAA 分帧及重组不依赖平台硬件库。
  外设请求的 ATT 数据按服务及对端分别重组。分帧状态不跨外设注册代次保留。

## 原生实现

| 职责 | Linux | Windows |
| --- | --- | --- |
| 默认适配器 | `ble/mod.rs`（BlueZ D-Bus） | `ble/mod.rs`（WinRT） |
| 扫描 | `ble/scanner.rs`（属性事件，低功耗模式去重） | `ble/scanner.rs`（扩展广播和厂商数据转换） |
| 广播 | `ble/advertiser.rs`（长广播注册失败时回退 legacy） | `ble/advertiser.rs`（扩展 Publisher，失败时回退 legacy） |
| 中央角色 | `ble/gatt_client.rs`（显式 LE public 或随机地址连接，原有兼容规则） | `ble/gatt_client.rs`（WinRT GattSession 保活、ATT 容量、CCCD） |
| 外设角色 | `ble/gatt_server.rs`（通用特征定义映射到 BlueZ） | `ble/gatt_server.rs`（通用特征定义、事件 deferral 和工作线程） |

驱动 crate 不识别具体业务写入语义。宿主在 Engine 启动前通过
`register_ble_peripheral_factory` 注册业务特征定义工厂，SDK 每个运行代次将其与通用互联服务合并、校验并注册。
`register_ble_driver_factory` 在每次启动时打开实际适配器；不存在适配器不阻止 WLAN。
只读特征可声明允许注册时缓存；
Windows 沿用静态值注册方式，Linux 仍在读取时请求上层。

广播扩展能力保存在本次角色会话中，不再使用进程级全局标志。Windows 的
`BluetoothLEDevice` 缓存属于适配器实例；链接 lease 确保失败、取消、正常关闭
均清理所属缓存，并防止旧句柄移除新的缓存记录。蓝牙控制器地址诊断也使用
实例级缓存，不属于 Wi-Fi P2P。

## 通知与资源释放边界

- Windows 支持用订阅者的 GATT Session DeviceId 定向通知，并按实际 ATT 通知容量分片。
  0x55AA 的帧头空间由 Core 扣除。通知工作线程等待原生发送完成，不额外添加 BlueZ 节流延时。
- 当前 BlueZ `CharacteristicNotifier`（`bluer` 0.17.4）不提供订阅者地址，仍保留
  已有的特征级通知行为，明确声明不支持单连接定向。Core 的兼容互联路径保留原有广播，
  但通用驱动不会把定向请求悄悄转为广播。此限制不代表已经满足多连接定向通知的最终验收。
- 关闭注册资源前先撤销本代次的准入和通知队列。WinRT 注销事件并等待原生工作线程退出；
  若原生调用超过等待窗口，会记录警告，失效线程不再处理后续请求。
- 外设驱动报告原生连接与断开，Core 按 `GattConnectionId` 管理连接绑定的通知句柄、
  写入取消及分片重组状态。WinRT 采用 GATT Session 状态事件；BlueZ 采用设备连接状态事件。
  旧连接或旧注册代次的请求不能通过新连接的通知句柄回复。平台实际事件顺序仍需真机验证。
- Linux 保留现有 400 字节 ATT 分段策略以及 FCC0 的 12 ms 分片、10 ms 批间延时；
  Windows 保留 `MaxNotificationSize` 和 `MaxPduSize - 3` 的容量控制。

物理连接、原生设备标识、端点准入和 ATT 写入都不等于经认证的业务连接；
逻辑通道仍需经过 Core 的认证与路由门禁。

## 原生 Engine 的 MessageCenter 入口

- Engine 原生模式启动驱动声明的扫描、可连接 GATT 外设以及厂商广播角色。
  扫描由发现工作线程消费，外设重组报文由独立的当前代次 BLE 工作线程消费。
  广播的短 ID、账号哈希及设备类型来自同一宿主快照。
- 应用默认使用 SDK 唯一扫描器和外设、广播注册，不再运行旧平行角色。
  `subscribe_ble_observations` 向业务提供有界的原始观察及实际观察时间，供广告解密和专用拉取调度使用；
  观察不是信任凭据。`ble_advertisement_publisher` 只接受当前代次（8–255 字节或空）的 FCC0 A2 业务数据，
  不允许覆盖身份字段；广播热更新保留最近 A2，停止后旧句柄失效，新代次使用默认载荷。
- GATT 外设端支持同账号首联证书验证和已绑定可信证书的 D2D 快速重连。
  根 `00150323` 逻辑线路只有在加密请求获准（要求进一步确认时还须收到有效 ACK）后，
  才向 Topic 注册表交付已确认路由中的加密 MessageCenter 载荷。
- 认证后的静态、动态 Topic 及回复使用公共编解码器。BLE 注册只消费 Topic 发布队列，
  有 WLAN 会话时由 WLAN 优先发送，避免将 RPC 创建请求分配到尚未实现的 BLE 业务线路。
  同一物理连接重认证、断开、可信凭据失效或引擎停止后，旧注册不再接收发布。
- 已认证 BLE Networking 设备信息和 AdvKey 回复按本次证书指纹及当前运行代次更新可信广播密钥存储，
  不将广播密钥放入宿主展示元数据。旧无证书指纹绑定的记录只用于发现提示。
- 原生 Engine 中心角色通过 `connect_ble_peer` 或已由本驱动签发的 `connect_ble_endpoint`
  主动建立 MessageCenter 线路，与外设侧使用真实证书/D2D 认证，沿同一物理链路收发 Topic。
  预期对端匹配证书 DID 而非扫描属性；认证失败、错误预期身份或运行代次失效不注册业务线路。
- 现有桌面应用保留专用 BLE 中心角色业务的过渡适配，不能据此认为 BLE RPC、Stream 及
  全部业务通道已迁入 SDK。中心角色四个现有业务共用
  `netbus/routes.rs` 与 `netbus/ble_session.rs` 的物理同步、一次连接复用回退、可选快连 SyncInfo
  和首包证书引导原语；投屏特有的额外设备信息更新及 P2P 时序仍由业务控制。

## 验证记录

**2026-12-06，本机 Linux 开发环境，无蓝牙真机联调：**

- BLE 驱动边界及外设连接生命周期迁移时的 SDK Core 79 项单测通过；覆盖外设服务/对端
  分片隔离、通知容量与序号、断开取消、连接及注册代次撤销、不透明端点跨实例拒绝及无地址端点运行。
- Linux 驱动单测 14 项通过（包括 Wi-Fi P2P 驱动测试）；覆盖 BlueZ 候选地址类型、
  同设备重试证据及属性轮询节流。
- Windows x86_64 MSVC 驱动全目标交叉编译通过，包含 WinRT 扩展广播、厂商数据和
  Buffer 转换测试的编译。该结果不代表这些 Native 测试已在 Windows 运行。
- 原生 Engine 的 Mock GATT 外设端到端回归 2 项通过，分别经过首次证书认证（加密 ACK）
  及同账号 D2D 快连；验证实际 ATT 分片、已认证 Topic 收发与同路回复、主动发布、认证前及
  跨物理连接数据拒绝、明文及禁用主题拒绝、断开和引擎停止。使用测试专用证书和 Mock 驱动，
  不代表真实手机或真实蓝牙硬件已验证。
- 两个独立原生 Engine 的 Mock GATT Link 回环通过：真实首次证书认证、错误预期对端拒绝、
  双向静态/动态 Topic 和主动发布、停止/重启失效旧管理器、D2D 快连原密钥复用及对端缺失快连记录后的
  完整证书重认证、双向 AdvKey 绑定真实认证证书落盘、观察订阅及带原始时间的有限回放。
  双方均使用真实生产状态机及通用 ATT 分片接口，不接触真实蓝牙硬件。
- 原生 BLE 扩展测试通过：平台工厂和附加 GATT 服务每代次各调用一次，合并注册、A2 热更新、
  停止及重启失效旧发布句柄、恢复默认广播载荷。原生 BLE Engine 回归共 4 项通过。

待验证：Linux/Windows 实机上的扫描、广播热更新、各 GATT 角色启停、长载荷交换以及
现有不同设备的兼容路径。不得从交叉编译或 Mock 测试推断真实硬件全部通过。
