# 模块依赖反转与会话装配

> SDK Core 和平台驱动位于 `interconnect-sdk/crates/`。主仓按运行代次注入各业务所需的接口，演进记录见[模块 10](10_sdk_migration.md)。

## 模块契约

- `host/` 提供配置持久化、共享异步执行器、长度帧读取和桌面宿主工具；不访问应用 Runtime。桌面通知通过启动时注入的策略按业务类别（剪贴板、小米互传、通知流转、设备查找）决定是否显示，文件通知接收明确的落盘路径。
- `platform/` 提供 COM 初始化、原始 IPv4 接口枚举和网络接入；不调用蓝牙或业务模块。NetBus 介质分类位于 `continuity/transport/local_medium.rs`。
- SDK 管理 BLE 角色、ATT/GATT 分片与平台链路。四个业务客户端在各自的 `services/<domain>/ble_gatt.rs` 中选择开通及业务确认策略。MiShare 外设读取载荷及写入处理器由互传服务提供，未实现的 P2P 写入明确返回拒绝。
- SDK Core 持有线路编解码、认证、物理与逻辑会话、通道协商、加密流、路由守卫与停止令牌。应用 `continuity/` 保留业务模型适配、服务事件和 SDK 导出。
- `runtime/p2p_services.rs` 为当前运行代次创建 `P2pClient`，通过 `P2pServices` 注入服务准入、Socket 消费及投屏保活策略。互传和投屏主动建链直接使用 `P2pDial`。剪贴板通过 `BleTopicServices` 使用主题注册表和可选的被动升级入口。业务事件通过独立的 `ServiceEventSink` 注入。

## 业务与生命周期

`ChannelRpcServer` 只创建并交付 `ChannelSocketJob`；专用 P2P Socket 适配器在协商后选择互传流式接收或通用 RPC，剪贴板历史通过 `ClipboardSessionSink` 响应请求。普通 WLAN 的通知、投屏、响铃及远程文件数据通道只使用 SDK 的 RPC/Stream 注册表；远程文件的双通道开通顺序由 Runtime 消费 SDK 通道事件完成，不再维护旧客户端 worker 和并行状态机。

每次 WLAN 服务启动具有独立的 `ServiceEventSink`、`XiaomiServiceCommandBus` 及 `ServiceStopToken`；关闭事件端口使旧线程持有的所有副本失效。剪贴板反向拉取去重与路由连接追踪不跨运行代次共享。设备元数据缓存写入使用该代次明确的账号和目录，不重新读取全局登录态。

## 互传确认

确认处理器由 GPUI 注入所属 `FileTransferEngine`。每次确认创建一次性回复通道；未注册、窗口打开失败、拒绝、关闭、通道断开或超时均不放行。等待确认时继续调用原有协议 pump；超时后的回复不能作用到其他请求。已认证的同账号免确认策略仍属于互传业务，而不是 UI。

## 防回退

`scripts/check_arch.sh` 锁定 Host、Platform、Bluetooth、Continuity、Services 与 GPUI 的依赖方向，并保留此前的数据目录和线路门禁。各域测试位于所属模块；需要完整宿主装配的集成测试位于 Runtime。

## 验证记录

2026-12-06：第一波与第二波分别通过 Linux 全量回归（各 320 项）及 Windows x86_64 MSVC 交叉编译。第三、四波合并后的最终 Linux 全目标回归为 328 项通过、0 项失败；Windows MSVC 全目标交叉编译及架构静态门禁通过。新增用例覆盖无处理器/超时默认拒绝、引擎间确认隔离、会话事件关闭、注册表实例隔离及已协商服务定向分发。本轮未进行手机或 Windows 真机联调，交叉编译结果不代表运行实测。
