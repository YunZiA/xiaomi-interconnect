# 模块 05：设备状态感知与双向响铃查找 (`device_status_and_ringfind`)

## MacBook 云端补充

设备详情中先明确选择同账号的查找设备。当前认证库按完整证书 DID 匹配，短标识有歧义、账号不符、云目标重复或代次变化时拒绝。关联以证书 DID 摘要索引，云设备只能关联一个本地对端。改绑和解绑清理旧云端读数。

设备在线与机型来自已认证会话。有效的本地 `deviceprofile` 电量在 120 秒内优先，超时后可用更新的云读数补充。已关联的在线对端定期读取 `/find/v3/device/status`，使用 `syncMode=0`，不发定位命令。充电字段或上报时间缺失时保留未知，不能借用位置时间。尚未确认 Networking 的 `PropBatteryGear` 能表示百分比。

MacBook 主动响铃及停止分别检查目标组件能力。经 `/find/v2/device/command/send` 发送后，用新消息标识、组件和预期状态匹配回执，最多六轮。缺失、陈旧或冲突的回执均不能确认成功。结果未知时可以尝试停止。Mac 4.0.5 静态字段提供了解析线索，当前 Web 接口是否返回相同字段待测。依赖网络与手机查找设备服务，离线及反向响铃尚未验证。

## 电脑兼容模式及历史记录

> 文档状态：Linux 双向响铃已跑通；Windows BLE 已收到手机 RingFind 回复；KCP 实际链路仍需设备端验证。
> 核心协议服务：`shared_channel` 业务 `deviceprofile` / `ringfind`（Android 侧包名 `com.milink.deviceprofile` / `com.miui.circulate.ringfind.sc`）
> 涉及关键源码：
> - `src/services/deviceprofile/mod.rs`：`deviceprofile` 请求/响应包编解码与 `RemoteDeviceInfo` 缓存
> - `src/services/ringfind/packet.rs`：RingFind 信令编解码（Direction / Method / State）
> - `src/services/ringfind/service.rs`：本地响铃状态机与音频播放（`DEFAULT_RING_TIMEOUT_MS = 30_000`）
> - `src/services/shared_channel/protocol.rs`：`caller_id` 前缀与响应 caller 映射
> - `src/services/ringfind/ble_gatt.rs`：BLE GATT 通道响铃指令下发
> - `src/runtime/sync/ringfind.rs`：KCP 优先 + BLE 兜底的响铃调度器
> - `src/host/device_image_cache.rs`：小米机型编码匹配、官方高清渲染图异步下载与本地缓存
> - `src/gpui_app/views/device_detail.rs` / `views/interconnect.rs`：设备卡片详情与「响铃查找 / 停止响铃」交互

---

## 1. 业务全景与能力概述

本模块承担小米互联网络中的**硬件上下文感知**与**跨端交互查找**双重职责：

1. **设备状态感知**：
   - 屏幕亮灭状态：来自 NetBus `ChangeNotify` 的 `ScreenState` 变体与同步帧，**不是** `deviceprofile`；
   - 电量与充电状态：来自 `deviceprofile` 响应帧（仅响应态）；
   - Wi-Fi SSID、局域网 IP、连接媒介与设备拓扑：来自同步帧中的设备信息与本地元数据。
2. **机型形象渲染 (`device_image_cache`)**：识别小米/红米机型代码（如 `corot`、`manet`、`houji`），异步拉取官方渲染图。
3. **双向响铃查找 (`ringfind`)**：
   - **电脑查找手机**：在电脑点击「响铃查找」，手机无视静音模式以最大音量循环播放预警音并震动；
   - **手机查找电脑**：手机端发起反向查找时，桌面端播放提醒音频并弹出通知。

---

## 2. 设备状态感知 (`deviceprofile`)

`deviceprofile` 是 `shared_channel`（`ServerChannelOptions(48)`）上的一个业务，服务类型
`DEVICE_INFO_SERVICE_TYPE = 128`（`serviceType & 0x80` 为真时响应才携带电量字节）。

### 2.1 协议数据帧格式

```text
请求： [0x00, serviceType]
响应： [0x01, serviceType, battery, chargingState]        // 4 字节形态
响应： [0x01, serviceType, battery, chargingState, 0,0,0,0,0,0]  // 10 字节零填充形态（Android 侧）
```

- **Byte 0: Command**：`0x00`（`CMD_REQUEST`）/ `0x01`（`CMD_RESPONSE`）；
- **Byte 1: ServiceType**：`0x80`（`DEVICE_INFO_SERVICE_TYPE`，`u8`）；
- **Byte 2: Battery**：电量百分比（`0..=100`）；
- **Byte 3: ChargingState**：`0` 放电 / 非 `0` 充电。

**帧内没有屏幕状态字节。** 早期文档把屏幕状态画在这个帧里是错的：码流里第 5 字节起只是零填充/保留扩展。

`RemoteDeviceInfo{dev_id, battery, charging_state, update_time}` 按对端缓存；`InitialSync`
会阻塞调用方直到首次同步完成或超时。

### 2.2 屏幕状态、网络拓扑与电量来源

| 展示项 | 真实来源 |
| --- | --- |
| 屏幕亮/灭 | NetBus `ChangeNotify` 的 `ScreenState` 变体与同步帧 screen state |
| 设备名/在线服务 | `ChangeNotify`（设备名变更、`onServiceOnline`） |
| Wi-Fi SSID / 局域网 IP / 拓扑 | 同步帧中的设备信息与本地 `networking` 元数据 |
| 电量、充电状态 | `deviceprofile` 响应帧 |

桌面端通过装配层注入平台电池状态探测；只有读取到有效百分比和充电状态时才响应电量请求，
没有系统电池或状态未知时不伪造 `0%`。多电池缺少统一总量时暂不响应。此变更尚未进行跨设备实测。
桌面端仍不主动发送 `build_device_info_request`，远端电量只来自手机主动推送/应答。

设备互联首页在设备名称下方仅用 Wi-Fi / 蓝牙图标表示活跃通道，并显示「已连接」或「未连接」，不重复展示设备类型和亮/熄屏文字。仅在线且确认熄屏时使用对应设备类型的黑屏轮廓，亮屏或状态未知时使用机型图。离线时淡化机型图，隐藏通道图标并显示「未连接」。响铃和停止响铃只作用于展开快捷操作的设备。详情页保留完整设备类型、连接通道以及「屏幕已点亮」和「已息屏」文案。

---

## 3. 双向响铃查找协议规范 (`ringfind`)

### 3.1 信令帧格式 (`packet.rs`)

```text
 0                   1                   2 ...
 0 1 2 3 4 5 6 7 8 9
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+--...
| Direction (0/1)|  Method (1..=4)| Payload ...
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+--...
```

- **Byte 0: Direction**：`0`（`REQUEST`）/ `1`（`RESPONSE`）；
- **Byte 1: Method**：`1`（`START_RING`）、`2`（`STOP_RING`）、`3`（`GET_STATUS`）、`4`（`STOP_SERVICE`）；
- **Payload**：
  - 请求时：UTF-8 字符串 `"user_name/device_name/timestamp"`（`StopRing` 只带 `timestamp`）；
- 响应状态码（大端最小长度整数）：`0 OK` / `100 RINGING` / `101 IDLE` / `200 ERROR` / `201 NOT_SUPPORT` / `300 RING_INTERRUPT` / `301 LOSS_AUDIO_FOCUS` / `302 RING_TIMEOUT` / `303 STOP_RING_BY_USER`。`304` 是停止请求处理器的内部哨兵，不是普通状态。

### 3.2 `shared_channel` 封装

发往 `shared_channel` 的业务载荷前有一个 1 字节 `caller_id`
（`CALLER_RINGFIND = 3`，响应 `CALLER_RINGFIND_RESPONSE = 6`），由
`shared_channel::protocol::wrap_caller_payload` 添加；对端 `SharedChannelImpl.resolvePacket`
读取后剥离。

---

## 4. 传输路径与执行时序

```mermaid
sequenceDiagram
    autonumber
    participant UI as PC 客户端 (GPUI)
    participant Core as 响铃中枢 (sync/ringfind.rs)
    participant KCP as 局域网 KCP 通道
    participant GATT as BLE GATT 通道
    participant Phone as 小米手机 (HyperOS)

    UI->>Core: 点击「响铃查找」或「停止响铃」
    alt 目标设备有活动 KCP 路由且命令已排队
        Core->>KCP: SDK 邮箱入队，关联通道租约
        KCP->>Phone: shared_channel + caller 3 + RingFind 业务帧
    else KCP 路由不可用、入队失败或本次开通失败
        Core->>GATT: 0xFCC0 连接 + shared_channel 握手 + D2D 加密写入
        GATT->>Phone: 同一 caller 3 + RingFind 业务帧
    end
    Phone->>Phone: 处理响铃/停止请求
    Phone-->>Core: caller 6 + [direction=1, method, status]
    Core-->>UI: 同步响铃状态；错误/终止状态显示 toast

    opt 本地响铃 30 秒超时
        Core->>Core: stop_for_timeout() 复位本地状态
    end
```

### 4.1 通道选择规则

1. **KCP 优先**：读取目标设备实际的 WLAN MessageCenter 就绪快照；入站服务运行且 SDK 认证会话邮箱成功接收命令时使用 KCP。业务等待期限与本机音频 30 秒播放窗口独立。
2. **BLE 兜底适用于 start 与 stop**：KCP 路由或 SDK 邮箱未接收指令时，通过 BLE GATT 下发相同的业务帧；已入队的开始/停止响铃指令按独立 `DeliveryReceipt` 追踪，只有确认未发送且用户未撤销时才允许回退。即使通知丢失或原租约被替换，也不从通道状态推断交付。已提交或结果未知时不盲目重发；已回退的会话优先在同一 BLE 连接上执行明确关联的停止操作。其他共享通道故障不得触发响铃。
3. **无 P2P 分支**：响铃的 GATT 路径不做 Wi-Fi P2P 升级；P2P 升级只属于 MiShare 的 GATT 路径（见模块 02）。

2026-12-10 Linux 回归排查：桌面发起响铃后，应用日志显示 WLAN 共享通道开通在约 30 秒后超时，未出现 BLE 回退日志。修复后已通过租约匹配和独立开通期限的回归测试；手机端响铃仍待重新验证。

### 4.2 手机响应与 UI 复位

- 手机响应按设备、操作实例、租约与方法关联，`ui.full_snapshot.ringfind_operations` 和 `ringfind.status.remote_operations` 暴露各设备的远端结果。本机音频不受远端响应影响。无法关联的重复响应不得确认新请求。
- [应用接口](12_application_api.md) 的响铃订阅由实例回调驱动。注册操作、手机回执、本机超时和后台失败会通知订阅者，工作台按事件序号去重提示。
- 本机 30 秒超时只停止本地音频；远端业务确认超时记录未知，不额外发送 STOP 命令或伪造停止应答。
- 本机收到查找响铃时会同时调用 `ringfind_alert` 发送「正在查找此设备（响铃中）」桌面提示；该提示受「系统桌面通知」与「设备查找」分项开关控制，关闭弹窗不会停止本机响铃。

### 4.3 BLE 细节

- GATT 服务 `0xFCC0`，写入特征 `00000001-09da-4bed-9652-f507366fcfc5`，通知特征
  `00000002-09da-4bed-9652-f507366fcfc5`（另有 primary `...0007...` / notify `...0009...`）。
- 必须先完成 `shared_channel` 握手（`com.xiaomi.continuity.messagecenter` 的 device-info 交换），
  再用 D2D 密钥加密业务帧，并带上 1 字节 caller 前缀。
- BLE GATT 响铃在 Linux 与 Windows 上共用同一份协议实现（`services/ringfind/ble_gatt.rs`），
  平台差异只在连接与写入（`gatt_client/linux_backend.rs` / `winrt_backend.rs`）。
  Windows 的前置条件是手机可被 WinRT 连接并成功订阅通知。若预先没有可用 KCP 路由，会尝试 BLE；BLE 失败不会再反向重试 KCP。

- BLE 响铃回复现在按 caller 6 和 RingFind 包结构解析；IDLE、304 哨兵和已知终止/错误状态会结束 GATT 会话。
- GATT notify 的通用四字节前缀回退规则仍未由原始 notify 抓包确认，不能视为已证实的协议格式。

---

## 5. 服务命名对照

| 层次 | 名称 |
| --- | --- |
| `shared_channel` 业务名（线协议） | `deviceprofile`、`ringfind`（及 `headset`、`open_note`、`open_camera_sharing` 等） |
| `caller_id` | `2` deviceprofile / `3` ringfind / `5` deviceprofileResponse / `6` ringfindResponse |
| Android 包名（仅作来源说明） | `com.milink.deviceprofile`、`com.miui.circulate.ringfind.sc` |

---

## 6. 调试与验证方法

当前仓库只有一个 bin target，没有 `tests/`、`[lib]` 与 `[[test]]`，不存在可运行的
`cargo test --test ...` 目标。

```bash
RUST_LOG=info,xiaomi_interconnect::runtime::sync::ringfind=debug,xiaomi_interconnect::continuity=debug \
  ./target/release/xiaomi_interconnect
```

1. 点亮/熄灭手机屏幕：观察 `Peer screen state updated via ChangeNotify`，`screen_state=` 随手机变化。
2. 在设备详情页点击「响铃查找」：观察 `Routed RingFind command over active WLAN KCP session`
   （有 KCP 会话）或 `Starting BLE GATT RingFind command`（回退 BLE）。
3. 点击「停止响铃」：观察本地 `stop_ring` 后 UI 立即复位；不依赖手机返回码。
4. 等待 30 秒不操作：`stop_for_timeout` 自动复位 UI 并停止本地播放。
