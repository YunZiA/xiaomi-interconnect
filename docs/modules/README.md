# 小米互联 (Xiaomi Interconnect) 核心模块技术实现文档集

本文档集记录 Linux、Windows 与 macOS 平台的核心业务实现及历史真机验证。2026-12-11 的可靠性架构收口另见 [SDK 可靠性契约](../../interconnect-sdk/docs/reliability.md)。表内历史状态仅适用于各模块注明的平台与身份，MacBook 模式的验证边界见[模块 13](13_macbook_identity.md)。

所有文档均基于当前仓库实际 Rust 源码编写，包含数据流时序、二进制与 Protobuf 报文布局、状态机转换规则、桌面宿主集成机制与调试验证指令。

---

## 模块技术文档索引

| 序号 | 模块文档 | 业务领域 | 核心协议服务 / Topic | 运行状态 |
| :---: | :--- | :--- | :--- | :---: |
| **01** | [**跨端剪贴板同步 (`universalClipboard`)**](01_clipboard_sync.md) | 双向文本、富文本 HTML、图片、大文件剪贴板同步与按需拉取（WLAN 与 BLE GATT 长文本均有实测） | `com.milink.service:universalClipboard`<br>MessageCenter 静态 `topic_id = 2` | **✅ 生产可用（BLE 长文本实测范围见模块文档）** |
| **02** | [**小米互传与隔空投送 (`MiShare`)**](02_mishare_file_transfer.md) | 局域网 KCP / Express TCP / BLE GATT、三档单网卡直连策略、闭环限速与物理直连共享 | `com.xiaomi.mirror:CrossFileShare`<br>`miShareBasic` GATT | **✅ WLAN/Express 可用；单网卡并发策略与离线回归已落地，多品牌真机 P2P 待验证** |
| **03** | [**跨端通知流转 (`notifi_trans`)**](03_notification_relay.md) | 手机短信/微信/QQ实时通知转发、AES-256-GCM解密、应用商店高清图标解析 | `com.xiaomi.dist.notification.trans`<br>动态 Topic `notifi_trans`（`topic_id = 0xFE`，名称随帧下发） | **✅ 生产可用** |
| **04** | [**设备发现、账号身份与安全认证 (`discovery_and_auth`)**](04_discovery_and_auth.md) | mDNS/BLE 广播发现、Passport STS、X.509 证书链与 Type 4 D2D 动态密钥协商 | `_lyra-mdns._udp.local.`<br>`AuthType4` / `AccountPairType4` | **✅ 生产可用** |
| **05** | [**设备状态感知与双向响铃查找 (`device_status_and_ringfind`)**](05_device_status_and_ringfind.md) | 手机屏幕亮灭感知、网络拓扑/机型渲染图解析、双通道蜂鸣响铃查找（KCP 优先，BLE 回退；Linux/Windows 同实现） | `shared_channel` 业务 `deviceprofile` / `ringfind`<br>（Android 包名 `com.milink.deviceprofile` / `com.miui.circulate.ringfind.sc`） | **✅ 生产可用（Linux）；Windows BLE 通路待真机验证** |
| **06** | [**妙享投屏与反向控制 (`screen_mirroring`)**](06_screen_mirroring.md) | Lyra `00070727` 广播、`miplayService` 信令、WFD RTSP 1.0 M1–M7、MPEG-2 TS 解复用、反向触控、播放期禁扫描与物理直连共享 | `com.milink.service:miplayService`<br>`com.xiaomi.mirror:cast` | **⚠️ 协议栈、独立渲染窗与播放期禁扫描/带宽退让已落地；待多机型与真机并发回归** |
| **07** | [**NetBus 会话与业务出站边界**](07_netbus_session_architecture.md) | 公共物理同步、逻辑路由、对端身份及业务通道邮箱 | `NetBusSessionEngine` / `SessionHandle` | **⚠️ 共享基础与 WLAN 投递入口已接入；保留专用传输适配器，待真机回归** |
| **08** | [**持久化、UI 与模块职责边界**](08_storage_and_ui_boundaries.md) | 账号隔离、数据目录、原子写入、角色与前后端分层 | `data_dir` / `BleRoles` | **已落地；待真机回归** |
| **09** | [**模块依赖反转与会话装配**](09_dependency_inversion.md) | 互传确认、通道业务注册、平台分层与实例隔离 | `P2pServices` / `ServiceEventSink` | **已落地；待真机回归** |
| **10** | [**互联 SDK 迁移与验收记录**](10_sdk_migration.md) | Core/驱动编译边界、Engine 原生模式、业务兼容适配与独立构建 | `interconnect-sdk/` / `InterconnectEngine` / `ServiceRegistry` | **同仓独立 Workspace，剩余兼容路径及真机回归待验收** |
| **11** | [**运行时与 SDK 的资源所有权**](11_runtime_ownership.md) | 介质独立性、桌面状态、发布回执、专用路线与生命周期 | `Runtime` / `InterconnectEngine` / `P2pClient` | **桌面模拟驱动与本地回环已覆盖，待真机回归** |
| **12** | [**应用接口与业务订阅**](12_application_api.md) | 强类型命令、分页读取、任务合并、投屏会话与兼容入口 | `AppClient` / `Domain` / `AppError` | **已接入 GPUI，跨端业务待真机回归** |
| **13** | [**MacBook 身份与验收**](13_macbook_identity.md) | 身份隔离、签发授权、投屏反控、WLAN 互传与原网恢复 | `DeviceMode` / `miLyraShareTransfer` | **类型 14 同网投屏反控、同网及热点双向互传通过，类型 4 无热点蓝牙发送通过。类型 14 无热点 P2P 仍未通过** |
| **14** | [**日志与诊断**](14_logging_and_diagnostics.md) | 异步落盘、跨进程追踪、等级和备份管理、无线网卡并发能力画像、两阶段自检与脱敏导出 | `tracing` / `DiagnosticsApi` | **本地多进程、GPUI 与两阶段网卡自检离线回归覆盖；多品牌真机自检待验证** |
| **15** | [**其他电脑主身份**](15_other_pc_identity.md) | 类型 21 主副角色切换、局域网互传、剪贴板与远程文件 | `OtherPc` / `universalClipboard` / `DistributedFile` | **本地认证回环通过，主身份待真机验证** |
| **16** | [**多身份与业务分配**](16_identity_routing.md) | 主副组合、服务归属、实例隔离和旧配置恢复 | `IdentityPlan` / `Business` / `IdentityManager` | **六种组合通过本地回归，待真机验证** |

---

## 模块间调用拓扑与层次关系

```mermaid
graph TD
    UI[GPUI 页面和窗口] --> Store[按业务订阅的 Store]
    Store --> API[Application API]
    Tray[托盘] --> API
    Compat[Unix 单实例与 JSON v1 适配器] --> API
    API --> RP[Runtime 装配、控制面与服务线程]

    subgraph 互联业务服务层 [业务服务与协议适配]
        M1[模块 01: 跨端剪贴板 universalClipboard]
        M2[模块 02: 小米互传 MiShare]
        M3[模块 03: 跨端通知流转 notifi_trans]
        M5[模块 05: 设备状态 deviceprofile / 响铃 ringfind]
        M6[模块 06: 妙享投屏与反向控制 mirror]
    end

    subgraph SDK_CORE [跨平台互联内核: interconnect-sdk/crates/interconnect-core]
        M4[模块 04 & 10: 发现 / 认证 / 证书 / 会话 / KCP / Channel RPC / MessageCenter]
    end

    subgraph SDK_DRIVERS [可插拔平台驱动: interconnect-sdk/crates/interconnect-driver-*]
        DRV[BlueZ/WinRT BLE 驱动 & NM/WLAN API Wi-Fi P2P 驱动]
    end

    RP --> M1
    RP --> M2
    RP --> M3
    RP --> M5
    RP --> M6

    M1 --> M4
    M2 --> M4
    M3 --> M4
    M5 --> M4
    M6 --> M4

    M4 --> DRV
```

---

## 相关补充规范

- [《GPUI 桌面端 UI 架构与模态弹窗设计规范》](../ui_architecture_and_modal_invariants.md)：规定了视图状态机、正交路由、导航栈保持与 LIFO 键盘退栈规范。
- [《GPUI 表单焦点与 Tab 导航》](../gpui_focus_navigation.md)：规定了 `FocusScope`、`with_tab_index` 与 Tab/Shift+Tab 的接入方式。
- [《小米连续性底层协议逆向记录》](../xiaomi_protocol.md)：底层 Lyra 协议与抓包验证点细节。
- [《小米连续性线路不变量规范》](../xiaomi_continuity_wire_invariants.md)：字节级不变量与反回归约束。
- [《进程内服务 API 契约》](../service_api.md)：版式化 JSON 请求/响应信封（`{"version":1,"method":...,"params":...}`）的方法与字段说明。
- [《蓝牙能力抽象与平台适配设计（历史提案）》](../bluetooth_capability_abstraction.md)：BLE 角色拆分早期提案与 2026-11 实测证据；当前 SDK 驱动契约与角色实现见 [《BLE 驱动契约》](../../interconnect-sdk/docs/ble-driver.md) 与 [模块 10 文档](10_sdk_migration.md)。
- [《Windows Wi-Fi Direct（P2P）实施方案》](../windows_wifi_direct_implementation_plan.md)：用 WLAN API 以 legacy 客户端加入手机 GO，替代当前“声明支持却只能回退 WLAN”的路径。
- [《单网卡并发直连适配实施方案》](../single_nic_concurrent_direct_plan.md)：单物理无线网卡并发能力五态模型、动作级切网门控、`WifiDirectMode` 三档单源配置、主网络保护守卫、闭环限速与两阶段自检规范。
- [《性能优化提交记录与前后实测对比报告》](../performance_optimization_report.md)：2026-12-31 两批 11 项性能优化的 6 个分组提交、Release 模式前后对照实测数据、回归验证结果及跨平台/真机待测边界。

---

## 平台差异

| 能力 | Linux | Windows |
| :--- | :---: | :---: |
| WLAN KCP 剪贴板 / MiShare / 响铃 | ✅ | ✅ |
| BLE 广播扫描与广播注册 | ✅ (`bluer`) | ✅ (WinRT) |
| BLE GATT 剪贴板 | ⚠️ 短文本可（广播 A2 内联）；长文本未在 Linux 实测 | ✅ 短文本内联；K60 Pro 已通过 GATT 接收 20,812 字节，并在手机 Wi-Fi 关闭时验证 161 字节（2026-11）；其他机型待验证 |
| BLE GATT MiShare 代理 | ✅ | ⚠️ 协议与 WinRT 驱动已实现，真机发送流程待验证（失败自动回退 LAN / P2P） |
| BLE GATT 响铃查找 (`ringfind`) | ✅（shared_channel 握手 + D2D 加密） | ⚠️ 协议与 WinRT 驱动已实现，真机蓝牙通路待验证（当前生产主走 WLAN KCP） |
| mDNS 局域网发现 | ✅ | ✅ |
| Wi-Fi P2P 直连升级 | ✅（NetworkManager / `nmcli`） | ⚠️ WLAN API 后端已实现；手机 GO 入组成功路径待验证 |
