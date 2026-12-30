# 互联 SDK（Interconnect SDK）

> [English](README.md) | **简体中文**

互联 SDK 提供跨平台互联协议内核与平台驱动。本目录是独立的 Cargo Workspace，与小米互联桌面应用共用 Git 仓库。应用通过带版本要求的 Cargo 路径依赖接入各个 crate。

## Workspace

| crate | 职责 |
| --- | --- |
| `interconnect-core` | 身份与认证、发现、会话生命周期、KCP、逻辑通道、RPC、加密流、MessageCenter Topic、BLE/P2P 协议及驱动契约 |
| `interconnect-driver-linux` | Linux 原生 BLE、Wi-Fi P2P 及物理资源恢复 |
| `interconnect-driver-windows` | Windows 原生 BLE、Wi-Fi P2P 及网络状态诊断 |
| `interconnect-driver-macos` | macOS 原生 BLE（CoreBluetooth）、Wi-Fi 网络状态与个人热点切网恢复（CoreWLAN） |

Core 不依赖桌面应用、硬件驱动 crate 和 UI。默认 feature 支持使用已部署证书的完整认证；需要在线证书申请、刷新凭据及 `client_sign` 的宿主可选择 `account-enrol`。没有相应硬件支持时，应用可以注入空驱动集合，运行无硬件网络协议及回环测试。Linux、Windows 与 macOS 宿主可分别注入对应平台驱动 crate。

## 宿主接入

桌面应用默认运行原生 SDK 模式，由 Engine 唯一监管 WLAN 与 BLE 平台角色。身份引导尚未完成时只运行发现；认证材料就绪后启动新代次，不开启旧监听器作为回退。

1. 实现 `sdk::host_adapter::HostAdapter` 和 `sdk::identity_provider::IdentityProvider`，提供自己的数据目录、账号、设备描述及一致的版本快照。
2. 通过 `DriverSet` 注入当前平台支持的驱动。驱动仅依赖 Core 公共 `driver_api`。
3. 创建 `InterconnectEngine`，注册 `ServiceSpec` 和 `RpcChannelHandler` / `StreamChannelHandler` / `TopicHandler`。
4. 启动引擎，订阅有界事件、读取快照及连接已发现的对端。WLAN 使用 `connect_peer`，BLE 中心角色使用 `connect_ble_peer`；端点仅是候选，只有通过线路认证并满足服务策略的对端才获得业务通道。
5. 主动 WLAN/BLE 连接返回 `ConnectionTask`，可等待本次认证与 MessageCenter 就绪、查询失败或取消未就绪任务。RPC 使用 `send_or_open_tracked` 或 `ChannelSender::send_tracked` 获得请求级交付凭据；通道通过租约快照查询实际协商和工作者状态。Topic 使用 `publish_topic_tracked`、`broadcast_topic_tracked` 或 `TopicContext::reply_tracked`，广播返回逐对端的交付凭据；不需要凭据的简单发布接口复用同一邮箱。主动 Stream 使用 `open_stream_channel` 请求协商，实际加密流在注册的处理器内独占收发。事件、入队和传输提交都不是业务成功，详见[可靠性契约](docs/reliability.md)。账号、文件确认、路径及业务数据语义始终由宿主或处理器决定。
6. 使用 `notify_host_changed` 传播快照更新；身份代次变化撤销旧通道，停止完成后以新身份重新启动。业务回调可调用非阻塞 `request_stop`，不应在自己的工作线程等待 `stop`。

引擎与已认证路由门面的失败返回 `sdk::SdkResult`；使用 `error.code()` 分支处理稳定分类，使用 `error.cause()` 获取诊断上下文。发送队列入口保留 `ChannelSendError`，同样提供 `code()`，且 `into_payload()` 返还尚未投递的原始载荷。异步 `ChannelError` 事件同时包含错误码与诊断文本。

## 独立构建

从本目录执行：

```sh
cargo check --locked -p interconnect-core
cargo test --locked -p interconnect-core
cargo test --locked -p interconnect-core --all-features
python3 scripts/check_dependencies.py --target "$(rustc -vV | awk '/^host: / { print $2 }')"
bash scripts/verify.sh
```

SDK 的 `Cargo.lock` 与应用的锁文件分别解析、分别维护。Windows Core 使用 `windows-sys` 的原始 WinSock API，Windows Driver 保留 WinRT 所需的 `windows`。Core 的 Chrono 仅启用 `std` 做证书日期解析，普通墙钟时间戳走 `util::clock`，不依赖时区数据库。历史 X25519 密钥及展示字段已移除，Core 的认证仍使用 P-256；依赖门禁禁止重新引入 X25519、Curve25519 依赖以及默认 feature 中的 SHA-1。

Linux 默认 `bluer-backend` 继续使用现有经过业务实测的 D-Bus 绑定；可独立选择无需 `libdbus-sys` 的 zbus 后端：

```sh
cargo check --locked -p interconnect-driver-linux --no-default-features --features zbus-backend --all-targets
cargo test --locked -p interconnect-driver-linux --no-default-features --features zbus-backend
```

同时选择两个 feature 时，两种后端均真实编译，默认仍选择 bluer；调用者可通过 `LinuxBleDriver::with_backend(LinuxBleBackend::Zbus)` 为单个实例明确选择 zbus，也可以配合通知策略使用 `with_backend_and_notification_mode`。依赖图仍包含 bluer，不能用于无原生 D-Bus 依赖的发布。未编译的后端不能动态回退替用。`verify.sh` 检查 Core feature 矩阵与依赖边界、Linux 两种后端及当前平台驱动。zbus 后端及连接级通知的生产切换仍需通过 [BLE 驱动验收](docs/ble-driver.md)。

## 文档

- [架构与运行契约](docs/architecture.md)
- [连接、通道和请求交付可靠性契约](docs/reliability.md)
- [BLE 驱动契约](docs/ble-driver.md)

从桌面应用根目录执行 `bash scripts/verify.sh` 可同时验证应用和 SDK，并比较两份锁文件中公共类型的实际解析版本。单独使用 SDK 时，只需本目录内的清单、锁文件、源码及验证脚本。
