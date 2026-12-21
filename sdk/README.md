# Xiaomi Interconnect SDK

这是从桌面应用中物理迁出的跨平台互联协议 SDK。当前目录已经是可脱离主应用目录构建的 Cargo Workspace；仍位于应用仓库中，尚未执行物理 Git 分仓。

## Workspace

| crate | 职责 |
| --- | --- |
| `interconnect-core` | 身份与认证、发现、会话生命周期、KCP、逻辑通道、RPC、加密流、MessageCenter Topic、BLE/P2P 协议及驱动契约 |
| `interconnect-driver-linux` | Linux 原生 BLE、Wi-Fi P2P 及物理资源恢复 |
| `interconnect-driver-windows` | Windows 原生 BLE、Wi-Fi P2P 及网络状态诊断 |

Core 不依赖桌面应用、硬件驱动 crate 和 UI。默认 feature 支持使用已部署证书的完整认证；需要在线证书申请的宿主可选择 `account-enrol`。没有相应硬件支持时，应用可以注入空驱动集合，运行无硬件网络协议及回环测试。macOS 暂只支持 Core 验证，不宣称存在 macOS 硬件驱动。

## 宿主接入

桌面应用默认运行原生 SDK 模式，由 Engine 唯一监管 WLAN 与 BLE 平台角色。身份引导尚未完成时只运行发现；认证材料就绪后启动新代次，不开启旧监听器作为回退。

1. 实现 `sdk::host_adapter::HostAdapter` 和 `sdk::identity_provider::IdentityProvider`，提供自己的数据目录、账号、设备描述及一致的版本快照。
2. 通过 `DriverSet` 注入当前平台支持的驱动。驱动仅依赖 Core 公共 `driver_api`。
3. 创建 `InterconnectEngine`，注册 `ServiceSpec` 和 `RpcChannelHandler` / `StreamChannelHandler` / `TopicHandler`。
4. 启动引擎，订阅有界事件、读取快照及连接已发现的对端。WLAN 使用 `connect_peer`，BLE 中心角色使用 `connect_ble_peer`；端点仅是候选，只有通过线路认证并满足服务策略的对端才获得业务通道。
5. RPC 使用 `send_or_open` 或通道绑定的 `ChannelSender` 投递；Topic 使用 `publish_topic` 或 `broadcast_topic`；主动 Stream 使用 `open_stream_channel` 请求协商，实际加密流在注册的处理器内独占收发。账号、文件确认、路径及业务数据语义始终由宿主或处理器决定。
6. 使用 `notify_host_changed` 传播快照更新；身份代次变化撤销旧通道，停止完成后以新身份重新启动。业务回调可调用非阻塞 `request_stop`，不应在自己的工作线程等待 `stop`。

## 独立构建

从本目录执行：

```sh
cargo check --locked -p interconnect-core
cargo test --locked -p interconnect-core
cargo test --locked -p interconnect-core --all-features
python3 scripts/check_dependencies.py --target "$(rustc -vV | awk '/^host: / { print $2 }')"
bash scripts/verify.sh
```

SDK 的 `Cargo.lock` 与应用的锁文件分别解析、分别维护。Linux 驱动需要平台 D-Bus 开发依赖；Windows 驱动编译测试只在适用平台运行。`verify.sh` 同时检查 Core 默认及可选 feature、依赖图和当前平台驱动。

## 文档

- [架构与运行契约](docs/architecture.md)
- [BLE 驱动契约](docs/ble-driver.md)

本目录的逻辑边界和平台编译验证不是实际设备联调的替代品。拆除应用的剩余兼容装配、真机回归、独立仓库及固定 Submodule 版本完成后，才视为整个迁移方案验收通过。
