# 单网卡并发直连适配实施方案

> **定位与基线说明**：本规范面向仅配备**单张物理无线网卡**的 Windows、Linux 与 macOS 桌面设备，承接并扩展 [Windows Wi-Fi Direct（P2P）架构与验证规范](windows_wifi_direct_implementation_plan.md) §2.3，系统解决 Intel、Realtek、MediaTek、Qualcomm、Broadcom、Apple 及 USB 无线网卡在小米互传与妙享投屏时的兼容性、不断网并发直连、主网络保护与跨业务带宽调度问题。
>
> **当前状态**：阶段 1～9 工程实现、模拟驱动单元测试与离线防回退架构门禁已基于 `main` 在独立分支 `feat/single-nic-concurrent-direct` 全量落地；基于 `main` 时类型 21 副身份保持独立未混入（小米电脑/平板纯局域网无切网接收引导使用已验证的 MacBook 身份）。阶段 10 多品牌（Intel / Realtek / MediaTek / Qualcomm / Broadcom / Apple / USB）真机实测与定向兼容规则准入尚未执行，文中所列公开型号均为待验证重点，**不代表已在本项目通过真机认证**。

---

## 核心目标与优先级

所有架构设计、策略裁决与异常处理严格遵循以下优先级顺序：

1. **保持电脑当前 Wi-Fi 与互联网连接（默认不断网）**：将「不断网」确立为全平台默认基线策略。
2. **保证互传与投屏能够正常建立**：在协议约束允许范围内优先保障业务成功率。
3. **尽可能提高传输速度、降低投屏延迟**：优先同信道并发（SCC），并按业务特性差异化调优。
4. **硬件或驱动能力不足时自动降级**：避免因驱动虚报能力导致断网或长达 15 秒的协议黑洞。
5. **只有用户明确允许，才切换当前主 Wi-Fi**：任何破坏性主网卡切换均须经过显式策略授权。

---

## 一、单物理无线网卡的并发工作模式与物理约束

一张物理无线网卡在不同操作系统、芯片固件与驱动组合下，可能呈现以下六种工作模式：

| 模式 | 含义 | 能否保持原网上网 | 典型工程说明 |
| :--- | :--- | :---: | :--- |
| `STA` | 电脑正常连接路由器 | ✅ | 日常上网基线态 |
| `STA + LAN` | 通过现有路由器与手机通信（WLAN KCP / Express TCP） | ✅ | 方案 A：零切网风险，同网默认首选 |
| `STA + P2P GO` | 电脑保持上网，同时创建直连热点（Autonomous GO / Virtual AP） | ✅ 取决于驱动 | 方案 B 主路径：Windows 虚拟适配器 / Linux `nl80211` 并发接口 |
| `STA + P2P GC` | 电脑保持上网，同时以独立虚拟接口作为客户端加入手机直连组 | ✅ 取决于驱动 | 方案 B 备选路径：依赖独立虚拟接口与驱动并发组合 |
| `STA + STA` | 同时维持两个无线客户端连接（如 Win11 Dual-STA） | ⚠️ 受系统限制 | 由操作系统同步管理，不能假定可任意关联手机 GO |
| `STA 切换到手机 GO` | 离开当前路由器，主无线接口临时接入手机创建的直连网络 | ❌ | 破坏性切网路径，仅在用户明确授权（`AllowSwitch`）时启用 |

### 两种目标通信架构

**方案 A：局域网通信（同网默认首选）**

```text
互联网
  │
路由器
 ╱  ╲
电脑 ─── 手机（同局域网 KCP / Express TCP）
```

**方案 B：单网卡并发直连（本次重点完善的增强能力）**

```text
互联网
  │
路由器
  │  STA 正常上网（保持默认路由与 DNS）
  │
┌──────────────────────────────┐
│        一张物理无线网卡        │
├──────────────┬───────────────┤
│   Wi-Fi STA  │ Wi-Fi Direct  │
│  （主网络）   │   GO / GC     │
└──────────────┴───────────────┘
                 │  P2P 高速直连（无默认路由）
                手机
```

### 独立能力维度与外部规范边界

无线芯片的并发能力必须拆分为多个独立维度评估，不能用单一布尔值笼统代表：

- **并发 STA 数量**、**并发 Autonomous GO 数量**、**独立 P2P 接口数量**、**同时工作信道数量（`max_concurrent_channels`）**（决定是单信道并发 SCC 还是多信道时分复用 MCC）。
- **Windows**：驱动层能力由 [Microsoft WDI 无线虚拟化能力规范](https://learn.microsoft.com/en-us/windows-hardware/drivers/network/wdi-tlv-virtualization-capabilities) 定义；注意免提权用户态应用无法直接读取原始 NDIS/WDI TLV，必须结合 `wlanapi`、WinRT、PnP 总线属性与受控实测分层验证（详见 §7.1）。
- **Linux**：内核通过 [Linux cfg80211 接口组合规范](https://docs.kernel.org/6.18/driver-api/80211/cfg80211.html)（`NL80211_ATTR_INTERFACE_COMBINATIONS`）明确公布可同时运行的接口类型组合与 `num_different_channels`（详见 §7.2）。
- **macOS**：公开 [Apple CoreWLAN 接口文档](https://developer.apple.com/documentation/corewlan/cwinterface) 仅提供主接口扫描、关联与管理能力，项目现有实现无法据此保证与小米手机建立独立的并发 Wi-Fi Direct 接口，应以局域网与保守恢复为主（详见 §7.3）。

---

## 二、当前仓库现状盘点与四大 P0 代码断层根因分析

### 2.1 现有实现能力盘点

| 功能 | 当前分支状态（`feat/single-nic-concurrent-direct`，基于 `main`） | 阶段 10 待真机验证项 |
| :--- | :--- | :--- |
| Windows 虚拟网卡建组 | 已落地加固（[virtual_go.rs](../interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/virtual_go.rs)）：`Advertised` 保守降级、移动热点与 `192.168.137.0/24` 冲突预检、主网复核与防火墙联动 | 多品牌 Windows 真机并发建组、APIPA 退避与 Public 防火墙联动实测 |
| Windows WLAN API 入组 | 已落地加固（[native.rs](../interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/native.rs)）：动作级 `switches_primary_wifi_for` 门控，封死虚拟 GO 失败后静默回退与 15 秒黑洞 | 真机验证 `ConcurrentOnly` / `AllowSwitch` 故障回退与切网授权路径 |
| Linux 并发 P2P 与 NM 入组 | 已落地双后端（[interconnect-driver-linux/src/wifi_p2p/](../interconnect-sdk/crates/interconnect-driver-linux/src/wifi_p2p/)）：`nl80211` 能力解析与独立虚拟 GO/AP（`ipv4.never-default=yes`），`nmcli` 传统入组受 `AllowSwitch` 门控 | Linux 真机 `nl80211` 并发建组、同信道锁定与原网路由保持实测 |
| macOS CoreWLAN 入组 | 已落地保守门控（[native.rs](../interconnect-sdk/crates/interconnect-driver-macos/src/wifi_p2p/native.rs)）：动作级切网判定与投屏禁扫描接入 | macOS 真机复核原网保持与 `AllowSwitch` 显式授权入组 |
| 同网局域网互传与策略门控 | 已落地（`WifiDirectMode` 单源、`LanOnly` 零 P2P 零 BLE 文件回退、出站/入站双轨策略） | 多机型同网/异网双向互传与策略切换真机回归 |
| 局域网投屏接管与禁扫描 | 已落地（[native.rs](../src/runtime/sync/mirror_cast/native.rs)）：播放期 `set_background_scan_suppressed(true)` 全局禁扫描、反向 `WLAN (128)` 接管与同对端物理直连共享 | 30 分钟连续投屏稳定性、禁扫描效果与投屏/互传并发退让实测 |
| 纯局域网接收身份策略 | 基于 `main` 保持类型 21 副身份独立未混入；小米电脑/平板无切网纯局域网接收统一引导使用已验证的 MacBook（类型 14）身份 | 确认无切网引导文案与 MacBook 身份切换流程真机体验 |
| 无线芯片能力识别与五态模型 | 已落地（`WifiConcurrencyCapabilities`、免提权硬件/驱动探测、`CapabilityState` 五态迁移与脱敏持久化） | 多厂商 PCIe / USB 网卡 Vendor/Driver 采集准确性实测 |
| 主网络健康监控 | 已落地（`PrimaryNetworkSnapshot` 与 `NetworkProtectionGuard` 7 类异常止损，模拟驱动单测覆盖） | 真机验证主网断开、路由抢占止损及用户手动换网不抢回 |
| 厂商兼容性策略 | 已落地框架与匹配器（`WifiCompatibilityRule`，当前静态规则表保持空白待实测准入） | 仅在取得可复现真机证据后按 §4.3 铁律登记修正规则 |
| 传输带宽动态控制 | 已落地（`TransferRateCoordinator` 闭环限速、投屏优先退让、KCP + Express TCP 出站限速与入站窗口反压） | 1 GB 大文件与投屏并发场景下主网延迟及吞吐真机压测 |
| 无线网卡诊断与两阶段自检 | 已落地（[diagnostics.rs](../src/gpui_app/views/control_center/diagnostics.rs)）：并发能力矩阵、两阶段自检（`LocalGoVerified` vs `Verified`）与脱敏导出 | 多平台真机端到端自检体验与脱敏诊断包复核 |

### 2.2 源码走查确认的四大 P0 断层（第一阶段优先修复）

#### 断层 1：Windows 并发能力判断过于乐观
- **代码位置**：[virtual_go.rs](../interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/virtual_go.rs)（`winrt_advertisement_publisher_available`）与 [native.rs](../interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/native.rs)（`probe`）。
- **根因**：当前仅以 `WiFiDirectAdvertisementPublisher::new().is_ok()` 直接将 `P2pCapabilities::host_autonomous_go` 置为 `true`。WinRT 类对象激活成功只说明系统组件可调用，既无法证明驱动支持 STA + Autonomous GO 稳定并发，也无法排除移动热点资源占用、虚拟接口只拿 `169.254.0.0/16` APIPA 或建组瞬间踢断主 Wi-Fi 的情况。
- **治理方向**：将该结果降级为 `CapabilityState::Advertised`，只有经本机受控建组、主网保持与业务联通验证后才晋升为 `Verified`，发生断网或异常即降级为 `Unstable`。

#### 断层 2：`switches_primary_wifi()` 为驱动级静态布尔，而非动作级语义
- **代码位置**：[wifi_p2p.rs](../interconnect-sdk/crates/interconnect-core/src/driver_api/wifi_p2p.rs)（`WifiP2pDriver::switches_primary_wifi`）与 [host_adapter.rs](../src/runtime/host_adapter.rs)（`authorize_p2p_join`）。
- **根因**：当前 `switches_primary_wifi()` 只要 `self.capabilities().host_autonomous_go` 为 `true` 就恒返 `false`。当 Windows 虚拟 GO 建组失败并回退至 `P2pPolicy::join_for_service`（实际执行 `wlanapi` 物理切主网）时，`authorize_p2p_join` 读取到的 `switches_primary_wifi` 仍是 `false`，导致 `requires_network_switch_confirmation` 被误判为「免切网」而跳过切网确认。
- **治理方向**：将接口升级为动作级判定 `switches_primary_wifi_for(&self, action: P2pAction) -> bool`，严格区分 `HostAutonomousGo`、`JoinConcurrentGc` 与 `JoinLegacySwitchSta`。

#### 断层 3：虚拟 GO 失败回退存在「先诱发手机建组、15 秒后本地才拒入组」的协议黑洞
- **代码位置**：[wlan_rpc.rs](../interconnect-sdk/crates/interconnect-core/src/session/wlan_rpc.rs) 中 `RouteStage::PreparingLocalP2pGo` 失败/超时处理分支及建组线程拉起失败分支，以及 [association.rs](../interconnect-sdk/crates/interconnect-core/src/transport/p2p/association.rs)（`join_for_service`）。
- **根因**：上述两处失败回退仅检查了 `driver.capabilities().join_legacy_ap`，**未前置校验 `p2p.allow_client_join()`** 就直接向手机回发了 `can_be_client = true` 的 `ServerQuery` 应答。手机据此建立 GO 并干等约 15 秒，直到发来 `ServerAvailable`、桌面进入 `join_for_service` 时才被 `allow_client_join()` 拒绝，虽然最终未断主网，但制造了 15 秒业务卡死。
- **治理方向**：`PreparingLocalP2pGo` 失败准备回退 `ClientReply` 之前，必须前置检查 `allow_client_join()`（即用户策略允许破坏性切网或物理接口已空闲）；未获授权时直接丢弃升级路由并按策略回退局域网/BLE 或明确提示，绝不回发 `can_be_client = true`。

#### 断层 4：禁止切网与禁止 P2P 存在双源分裂（静态注册期截断动态策略）
- **代码位置**：
  - [device_profile.rs](../src/host/device_profile.rs)（已提供 `permits_p2p_for_path`）
  - [file_transfer/channel_adapter.rs](../src/services/file_transfer/channel_adapter.rs)（`configure`）
  - [mirror/channel_adapter.rs](../src/services/mirror/channel_adapter.rs)（`configure_wlan_profile`）
  - [p2p_upgrade.rs](../interconnect-sdk/crates/interconnect-core/src/session/wlan_rpc/p2p_upgrade.rs)（`decide_inbound_p2p_upgrade`）
  - [mishare.rs](../src/runtime/sync/mishare.rs)（出站介质回退门控）
- **根因**：`file_transfer` 与 `mirror` 仍在配置期用 `preferences.permits_p2p()` 静态覆盖 `WlanChannelProfile.allow_p2p_upgrade`；而 `decide_inbound_p2p_upgrade` 首行检查 `!profile.allow_p2p_upgrade` 直接返回 `None`，提前短路了 `HostAdapter::allow_p2p_upgrade` 中的免切网路径判断，导致开启「禁止切网」后连 Windows 虚拟 GO 和「有线联网 + Wi-Fi 空闲」路径也被封死；同时 `mishare.rs` 用 `!permits_p2p()` 提前返回，误拦了 MacBook 在允许异网但禁止切网时的非切网路径。
- **治理方向**：遵循单一数据源准则，`WlanChannelProfile.allow_p2p_upgrade` 只表达**该业务协议契约是否支持 P2P 升级**，运行时是否准许升级统一收口到 `P2pPolicy` + `HostAdapter` 单源动态裁决，彻底删除注册期对用户切网偏好的二次镜像。

---

## 三、统一无线网卡能力层架构与 Rust 接口契约

### 3.1 模块组织（保留现有 SDK 分层，避免空壳转发）

在 `interconnect-core` 既有 `driver_api/wifi_p2p/` 与 `transport/p2p/` 目录上内聚演进，保留现有 `WifiP2pDriver`、`P2pPolicy`、`P2pJoinGuard` 与全部上层业务协议：

```text
interconnect-sdk/crates/interconnect-core/src/
├── driver_api/
│   └── wifi_p2p/
│       ├── mod.rs           # WifiP2pDriver 演进（P2pAction、动作级切网判定、主网快照入口）
│       ├── capabilities.rs  # 五态并发能力模型 WifiConcurrencyCapabilities / WifiVendor / WifiBusType
│       ├── connection.rs    # 主网络状态快照 PrimaryNetworkSnapshot / RouteInfo / NetworkAnomaly
│       └── diagnostics.rs   # 现有诊断扩展（并发建组统计、主网中断计数、最近虚拟 GO 记录）
└── transport/
    └── p2p/
        ├── mod.rs           # 统一重导出，保持现有调用方兼容
        ├── negotiation.rs   # 现有 NetBus 协商帧与 P2pPolicy 核心
        ├── association.rs   # 现有入组/建组唯一出口（接入动作级切网判定与保护守卫）
        ├── control.rs       # 现有控制面编解码
        ├── strategy.rs      # 出站选路与入站升级双轨连接策略（P0～P7）
        ├── channel_plan.rs  # 同信道 SCC / 跨信道 MCC 信道规划
        ├── compatibility.rs # 经真机回归确认的厂商/驱动兼容性修正规则表
        ├── protection.rs    # 主网络保护守卫 NetworkProtectionGuard 与自动止损恢复
        ├── quality.rs       # 闭环限速令牌桶、投屏优先调度与扫描抑制门禁
        └── history.rs       # 脱敏本机兼容性运行记录模型（经 HostAdapter 持久化）
```

> **边界约束**：`interconnect-core` 不直接执行磁盘文件读写；`history.rs` 的持久化通过 `HostAdapter` 新增的脱敏读写回调落盘至宿主账号无关的本机硬件缓存目录，且严禁在落盘内容与诊断导出中写入真实 MAC、SSID 或设备序列号。

### 3.2 核心数据模型与五态能力状态机

```rust
/// 具体 P2P 物理动作类别，用于精确判断该动作是否会打断当前主 Wi-Fi 连接。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P2pAction {
    /// 在本机独立虚拟网卡上建立 Autonomous GO 组（不切换主 STA）。
    HostAutonomousGo,
    /// 通过独立虚拟 P2P 客户端接口加入对端 GO 组（不切换主 STA）。
    JoinConcurrentGc,
    /// 复用主无线网卡以 Legacy STA 方式切换加入手机 GO（可能中断主 Wi-Fi）。
    JoinLegacySwitchSta,
}

/// 无线网卡芯片厂商分类（由免提权 PCI/USB/SDIO Vendor ID 归类，不依赖本地化网卡名称）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WifiVendor {
    Intel,
    Realtek,
    MediaTek,
    Qualcomm,
    Broadcom,
    Apple,
    #[default]
    Unknown,
}

/// 无线网卡物理总线类型，用于区分内置 PCIe/CNVi 网卡与外接 USB 无线网卡。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WifiBusType {
    Pcie,
    Usb,
    Sdio,
    Integrated,
    #[default]
    Unknown,
}

/// 无线工作频段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WifiBand {
    Band24Ghz,
    Band5Ghz,
    Band6Ghz,
}

/// 单项并发能力的五级可信状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CapabilityState {
    /// 无法确定硬件或驱动是否支持：默认优先局域网，不盲目建组。
    #[default]
    Unknown,
    /// 硬件、驱动或系统明确不支持：直接跳过该路径。
    Unsupported,
    /// 操作系统 API 或驱动声明支持，但尚未在本机完成真机闭环验证：允许在主网保护下受控探测。
    Advertised,
    /// 本机已实际完成并发建组、业务通信且主网络零中断：优先启用。
    Verified,
    /// 本机实测曾触发主网断开、默认路由被抢占或连续异常：短期熔断暂停，冷却或驱动更新后重评。
    Unstable,
}

/// 当前物理无线网卡及驱动的并发能力画像。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiConcurrencyCapabilities {
    pub vendor: WifiVendor,
    pub bus_type: WifiBusType,
    pub driver_version: Option<String>,
    pub sta_go: CapabilityState,
    pub sta_gc: CapabilityState,
    pub dual_sta: CapabilityState,
    pub same_channel: CapabilityState,
    pub multi_channel: CapabilityState,
    pub bands: Vec<WifiBand>,
    /// 驱动未公开同时工作信道上限时为 `None`。
    pub max_concurrent_channels: Option<u8>,
}
```

#### 五态能力迁移规则

```mermaid
stateDiagram-v2
    [*] --> Unknown
    Unknown --> Unsupported: "硬件/系统探测明确不支持"
    Unknown --> Advertised: "系统API或nl80211声明支持"
    Advertised --> Verified: "受控实测建组+业务成功且主网零中断"
    Advertised --> Unstable: "受控实测触发主网掉线或连续失败"
    Verified --> Unstable: "运行期触发主网断开/路由抢占/驱动重置"
    Unstable --> Advertised: "驱动升级/OS升级/频段变更/冷却期满重评"
    Verified --> Advertised: "驱动升级或OS大版本变更需复验"
```

### 3.3 静态硬件能力与本机运行记录双维度解耦

每张无线网卡通过**脱敏硬件指纹**（`SHA-256(vendor_id | device_id | bus_type | interface_guid_salt)`，不存明文 MAC/SSID）分别维护两层事实：

1. **硬件/驱动静态能力**：每次探测从系统实时采集，决定理论上允许尝试哪些路径（例如无虚拟接口能力则为 `Unsupported`）。
2. **本机运行兼容性记录（`AdapterCompatibilityRecord`）**：持久化记录本机在当前 `(driver_version, os_build, band_class)` 下的验证结果、连续成功次数、主网中断次数及熔断冷却截止时间戳。
3. **自动失效重评条件**：检测到驱动版本号变更、操作系统大版本升级、无线工作频段从 2.4 GHz 切换至 5/6 GHz（或反之）、或 `Unstable` 指数退避冷却期（如 24 小时，亦可由用户手动点击自检立即重评）到期时，自动重置历史记录回 `Advertised` 重新受控验证。

### 3.4 `WifiP2pDriver` 契约演进（向后兼容）

```rust
pub trait WifiP2pDriver: Send + Sync + 'static {
    fn capabilities(&self) -> P2pCapabilities;
    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo>;
    fn join_group(&self, config: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation>;

    /// 返回无线网卡的并发能力画像；默认由旧 `capabilities()` 保守派生。
    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        let caps = self.capabilities();
        WifiConcurrencyCapabilities {
            sta_go: if caps.host_autonomous_go {
                CapabilityState::Advertised
            } else {
                CapabilityState::Unsupported
            },
            ..Default::default()
        }
    }

    /// 按具体动作判断是否会打断当前主 Wi-Fi 连接。
    /// - `HostAutonomousGo` / `JoinConcurrentGc`：仅在对应并发能力可用时返回 `false`；
    /// - `JoinLegacySwitchSta`：除非主无线网卡已明确处于 `Disconnected`，否则恒返回 `true`。
    fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        match action {
            P2pAction::HostAutonomousGo => {
                !matches!(
                    self.concurrency_capabilities().sta_go,
                    CapabilityState::Advertised | CapabilityState::Verified
                )
            }
            P2pAction::JoinConcurrentGc => {
                !matches!(
                    self.concurrency_capabilities().sta_gc,
                    CapabilityState::Advertised | CapabilityState::Verified
                )
            }
            P2pAction::JoinLegacySwitchSta => self
                .local_wifi_info()
                .is_none_or(|info| info.state != WifiConnectionState::Disconnected),
        }
    }

    /// 采集当前主网络快照，供 `NetworkProtectionGuard` 建组前后比对；不支持时返回 `None`。
    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        None
    }

    /// 抑制或恢复本进程主动发起的后台无线扫描（投屏播放期设为 `true`）。
    fn set_background_scan_suppressed(&self, _suppressed: bool) {}
}
```

---

## 四、跨厂商识别与兼容性修正规则设计

### 4.1 免提权硬件与驱动识别规范

| 平台 | 厂商与总线识别方式 | 驱动版本获取方式 |
| :--- | :--- | :--- |
| Windows | PnP `CM_Get_DevNode_Registry_PropertyW` 读取 `DEVPKEY_Device_HardwareIds` 提取 `VEN_xxxx` / `VID_xxxx` 及总线前缀（`PCI\`、`USB\`、`SD\`） | 同节点读取 `DEVPKEY_Device_DriverVersion` |
| Linux | 读取 `/sys/class/net/<iface>/device/{vendor,device,subsystem}` 与 `ethtool` / `nl80211` 属性 | 读取 `/sys/class/net/<iface>/device/driver/module/version` 与内核版本 |
| macOS | IOKit / 系统接口属性识别内置无线网卡与外接 USB 网卡 | 系统 `CoreWLAN` 与操作系统版本号 |

标准厂商 ID 映射：`0x8086` → Intel、`0x10EC` → Realtek、`0x14C3` → MediaTek、`0x17CB` / `0x168C` → Qualcomm、`0x14E4` → Broadcom。

### 4.2 各厂商公开型号优先验证关注点

> 以下所列仅为公开市场型号与测试验证重点，**不代表已在本项目完成真机认证**，严禁按品牌名称直接推定支持或禁用。

| 厂商 | 代表公开型号 | 优先验证重点 |
| :--- | :--- | :--- |
| Intel | AX200、AX201、AX210、AX211、BE200 | `STA + GO` 并发、同信道工作、驱动版本差异、休眠恢复 |
| Realtek | RTL8822CE、RTL8852AE、RTL8852BE、RTL8852CE | 虚拟接口就绪耗时、APIPA 概率、建组稳定性、休眠恢复 |
| MediaTek | MT7921、MT7922、MT7925 | 并发建组、5 GHz/2.4 GHz 频段切换、长时间投屏抖动 |
| Qualcomm | QCA 系列、FastConnect 系列 | 并发角色切换、跨频段 MCC 表现、驱动能力上报准确性 |
| Broadcom | BCM 系列 | 系统直连能力边界、同网局域网兼容性 |
| Apple | Apple 内置无线网卡 | 局域网投屏、个人热点互传与原网恢复 |
| USB 无线网卡 | 各厂商 USB 无线适配器 | 驱动是否暴露独立虚拟接口、USB 带宽与供电稳定性 |
| 未知厂商 | 通用无线网卡 | 保守探测（`Unknown`），默认局域网优先 |

### 4.3 兼容性修正规则结构与准入铁律

```rust
/// 经可重复真机回归确认的驱动兼容性修正规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiCompatibilityRule {
    pub vendor: WifiVendor,
    pub bus_type: Option<WifiBusType>,
    /// 命中的驱动版本区间；为 `None` 时表示该厂商/总线下的已知通病。
    pub driver_version_range: Option<VersionRange>,
    /// 强制优先同信道并发（SCC），尽量避免跨信道切换。
    pub prefer_same_channel: bool,
    /// 禁用不稳定驱动的并发 Autonomous GO。
    pub disable_concurrent_go: bool,
    /// 禁用不稳定驱动的并发独立 P2P GC。
    pub disable_concurrent_gc: bool,
    /// 禁用跨信道并发（MCC），仅允许同信道或回退局域网。
    pub disable_mcc: bool,
    /// 覆盖虚拟接口等待有效 IPv4 的超时预算（例如慢启动驱动放宽至 3500 ms）。
    pub readiness_timeout: Option<Duration>,
    /// 限制文件互传空口占空比上限（百分比，例如 `60`），防止低端驱动吞吐打满掉线。
    pub max_airtime_ratio_pct: Option<u8>,
}
```

**准入铁律**：
1. 只有可重复的真机测试日志证明某 `(vendor, bus_type, driver_version_range)` 存在确定性缺陷后，才允许向静态规则表新增条目，并在注释中记录复现环境（仅公开型号 + 系统/驱动版本）。
2. 不因厂商品牌一刀切跳过探测，也不硬编码任何真实设备序列号、MAC 或个人测试环境信息。

---

## 五、双轨智能连接策略（主动出站选路 + 被动入站升级准入）

### 5.1 连接路径分级（P0～P7）

| 优先级 | 路径枚举 | 连接方式 | 断网风险 |
| :---: | :--- | :--- | :---: |
| **P0** | `ReuseAuthenticated` | 复用已认证的可用局域网或共享物理连接 | 极低 |
| **P1** | `SameSubnetLan` | 同一局域网 KCP / Express TCP | 极低 |
| **P2** | `ConcurrentStaGoScc` | 已验证（或受控探测）的 `STA + GO` 同信道并发 | 较低 |
| **P3** | `ConcurrentStaGc` | 已验证的 `STA + 独立 P2P GC` 并发 | 较低 |
| **P4** | `ConcurrentMultiChannel` | 已验证的跨信道（MCC）并发直连 | 中等 |
| **P5** | `BleGatt` | BLE GATT 数据传输（仅限支持的业务与允许该路径的模式） | 极低 |
| **P6** | `LegacySwitchToPhoneGo` | 临时切离路由器，主网卡加入手机 GO | 高（断原网） |
| **P7** | `PersonalHotspot` | 连接手机个人热点（仅用户显式触发或确认） | 高（改变当前网络） |

### 5.2 三档网络模式（`WifiDirectMode`）严格准入矩阵

| 连接模式 | 允许路径 | 文件互传无局域网时的行为 | 轻量蓝牙业务（剪贴板/通知/响铃） |
| :--- | :--- | :--- | :--- |
| **`LanOnly`（仅使用局域网）** | 仅 **P0、P1** | **严格不建任何 P2P、不回退 P5（BLE GATT 传文件）**；无可用局域网路由时立即快速失败并提示用户接入同一局域网 | 照常运行，不受影响 |
| **`ConcurrentOnly`（智能连接 · 默认推荐）** | **P0～P5**（严禁自动执行 P6、P7） | 优先 P0/P1；不可用或协议强制时按能力尝试 P2/P3/P4 无损并发，失败后按业务支持回退 P5 BLE GATT，绝不静默切主网 | 照常运行 |
| **`AllowSwitch`（允许切换网络）** | **P0～P6**（P7 个人热点仍由独立入口触发） | P0～P5 均不可用时，允许执行 P6 临时切入手机 GO，传输结束后在安全前提下恢复原 Wi-Fi | 照常运行 |

### 5.3 轨道 A：桌面端主动出站（Outbound）选路状态机

```mermaid
flowchart TD
    A["发起互传或投屏 (Outbound)"] --> B{"已有可复用的认证链路 (P0)?"}
    B -->|"是"| C["复用现有链路"]
    B -->|"否"| D{"局域网可用且协议允许 (P1)?"}
    D -->|"是"| E["建立局域网连接"]
    D -->|"否"| M0{"当前模式为 LanOnly?"}
    M0 -->|"是"| S0["保持原网并快速失败: 提示接入同一局域网"]
    M0 -->|"否"| F{"允许并发直连且非 Unstable?"}
    F -->|"是"| G{"支持 STA + GO (P2/P4)?"}
    G -->|"是"| H["电脑虚拟接口建组 (受 NetworkProtectionGuard 保护)"]
    G -->|"否"| I{"支持独立 P2P GC (P3/P4)?"}
    I -->|"是"| J["独立接口加入手机组 (受 NetworkProtectionGuard 保护)"]
    H --> K{"主网络与默认路由保持正常?"}
    J --> K
    K -->|"是"| L["建立直连业务并记录 Verified"]
    K -->|"否"| M["释放直连、保护原网并标记 Unstable"]
    F -->|"否"| N["检查其余允许路径"]
    I -->|"否"| N
    M --> N
    N --> O{"允许 BLE 且业务支持 (P5)?"}
    O -->|"是"| P["BLE GATT 数据传输"]
    O -->|"否"| Q{"当前模式为 AllowSwitch 且通过切网授权 (P6)?"}
    Q -->|"是"| R["临时切入手机 GO 并在结束后恢复原网"]
    Q -->|"否"| S["保持当前网络并明确提示原因"]
```

### 5.4 轨道 B：手机端被动入站（Inbound Upgrade）协议适配矩阵

小米手机在部分身份下会主动发起 `connectMediumType = 32 (WIFI_P2P)`，桌面端不能假设所有入站请求都能靠 `52020` 回退局域网，必须按**设备身份 + 完整线路名**精确裁决（协议依据见 [negotiation.rs](../interconnect-sdk/crates/interconnect-core/src/transport/p2p/negotiation.rs) 与 [p2p_upgrade.rs](../interconnect-sdk/crates/interconnect-core/src/session/wlan_rpc/p2p_upgrade.rs)）：

| 设备身份与入站线路 | 手机侧真实协议行为 | `LanOnly` 处理 | `ConcurrentOnly`（默认不断网）处理 | `AllowSwitch` 处理 |
| :--- | :--- | :--- | :--- | :--- |
| **小米电脑（类型 4）**<br>`pcmanager:miLyraShareTransfer` | 即使同网也固定调 `p2pConnect()`；收到 `52020` 无 `wlanConnect()` 回退（会循环重试失败）；剥离握手 P2P 位报 `36018`「PC正忙」 | 不应答 P2P 升级，引导用户启用类型 21「纯局域网接收」副身份 | **即使同网也优先拉起无损虚拟 GO (`PrepareLocalGo`)**；若虚拟 GO 不可用或建组失败，**严禁回发 `can_be_client = true`**，直接中止升级并提示启用纯局域网接收 | 优先虚拟 GO；虚拟 GO 失败后经 `allow_client_join()` 校验通过才回发 `can_be_client = true` 走物理入组 |
| **小米电脑（类型 4）**<br>`com.miui.mishare.connectivity:miLyraShareTransfer` | 收到 `52020` 后立即回落同网 `WLAN (128)` | 同网立即回复 `52020` 回落 WLAN；异网拒绝升级 | 同网且 `prefer_lan` 时回复 `52020` 走 WLAN；异网走虚拟 GO（失败不静默切网） | 同网优先 `52020` 走 WLAN；异网优先虚拟 GO，失败后授权切网入组 |
| **小米电脑（类型 4）**<br>`com.xiaomi.mirror:cast` | 同网 `RemoteDevicePC` 先发 `medium = 32`；收到 `52020` 不自回退，需桌面反向发起 `WLAN (128)` 接管 | 同网回复 `52020` 并触发桌面反向 `WLAN (128)` 接管；异网拒绝升级 | 同网优先回复 `52020` + 反向 `WLAN (128)` 接管；异网仅在虚拟 GO 可用时升级 | 同网优先反向接管；异网优先虚拟 GO，失败后按授权入组 |
| **小米电脑副身份（类型 21）**<br>`LanReceiver` | 纯同账号 `WLAN (128)` 入站，不走 P2P | 正常受理（零切网风险） | 正常受理（零切网风险） | 正常受理（零切网风险） |
| **MacBook（类型 14）**<br>互传 / 投屏 | 同网原生走 `WLAN (128)`；异网互传经 BLE `Basic` 确认后另开 P2P 数据通道协商 `gc:go (1)` / `sta:soft-ap (4)` | 同网正常走 `WLAN (128)`；异网直接快速失败提示 | 同网正常走 `WLAN (128)`；异网仅在非切网路径可用时继续（否则提示连接热点或同网） | 同网正常走 `WLAN (128)`；异网授权后临时入组并在结束后恢复原网 |

---

## 六、同信道并发（SCC）优先与多信道（MCC）优化

### 6.1 SCC 与 MCC 空口物理特性

- **SCC（Single-Channel Concurrency，同信道并发）**：主 STA 与 P2P GO/GC 工作在同一频段、同一中心信道（例如均为 5 GHz 信道 149），单张射频前端无需切换信道，无离信道静默空窗，延迟与抖动最低。
- **MCC（Multi-Channel Concurrency，多信道并发）**：主 STA 与直连网络处于不同信道或不同频段（例如主网 5 GHz、直连 2.4 GHz），不支持真双射频 DBS（Dual-Band Simultaneous）的网卡只能通过时间片轮转切换信道，易造成投屏帧抖动与吞吐下降。微软在 [WiFiCx ECSA 规范](https://learn.microsoft.com/en-us/windows-hardware/drivers/netcx/wificx-extended-channel-switch-announcement-ecsa) 中同样建议驱动尽量收敛至同信道并发。

### 6.2 统一信道规划模型

```rust
/// 并发直连的信道协同模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChannelConcurrency {
    /// 与主 STA 工作在同一中心频率（最优）。
    SameChannel,
    /// 同频段但不同信道（存在射频切信道开销）。
    SameBandDifferentChannel,
    /// 硬件支持双频独立射频并发（DBS）。
    DualBandSimultaneous,
    /// 跨频段时分多信道复用（MCC，延迟波动风险最高）。
    TimeSlicedMultiChannel,
    #[default]
    Unknown,
}

/// 一次并发直连建组前后的信道规划与实测快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiChannelPlan {
    pub primary_frequency_mhz: Option<u32>,
    pub peer_frequency_mhz: Option<u32>,
    pub preferred_frequency_mhz: Option<u32>,
    /// 建组完成后从系统实际观测到的 GO 工作频率；严禁把期望频率伪填为此字段。
    pub actual_go_frequency_mhz: Option<u32>,
    pub concurrency: ChannelConcurrency,
}
```

### 6.3 六步信道协商与平台约束

1. 采集当前主 STA 实际工作频率 `primary_frequency_mhz`（规避 DFS 雷达信道时记录标记）。
2. 解析手机在 `ServerQuery` 中声明的 `ConnectMediumClientConfig.frequency` 与 `band_or_cap`。
3. 计算双方均支持的同信道期望频率 `preferred_frequency_mhz`（优先匹配主 STA 的 5 GHz 非 DFS 信道，其次 2.4 GHz）。
4. 若无法同信道，检查 `WifiConcurrencyCapabilities::multi_channel` 及兼容性规则 `disable_mcc`：不支持或被规则禁用时自动降级，不强行拉起不稳定 MCC。
5. **尊重平台 API 边界**：Windows 公共 WinRT [WiFiDirectAdvertisement](https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisement?view=winrt-26100) 不提供强制指定 GO 工作信道的属性，因此必须允许系统自主选频，并在虚拟接口就绪后通过 `native::hosted_channel` 反查真实频率写入 `actual_go_frequency_mhz`；若系统未返回真实频率，则向协议回填 `0` 而不伪造期望信道。Linux 虚拟 AP/GO 后端则可直接把接口锁定到主 STA 当前信道以强制达成 SCC。
6. 依据 `actual_go_frequency_mhz` 与 `primary_frequency_mhz` 判定最终 `ChannelConcurrency`，写入诊断与质量调度器（若落入 `TimeSlicedMultiChannel`，自动启用更保守的互传速率上限）。

---

## 七、三大操作系统具体适配实现

### 7.1 Windows（重点适配平台）

#### 第一步：增强能力探测与硬件信息采集
在 `interconnect-driver-windows/src/wifi_p2p/native.rs` 中扩展探测管线（60 秒缓存，支持网络切换或手动自检时主动失效刷新）：
- 组合调用 `WlanEnumInterfaces`、`WlanGetInterfaceCapability`、`WlanQueryInterface`（当前连接、工作信道）、`GetAdaptersAddresses`、`GetIfEntry2`、`WlanRegisterNotification`。
- 通过 PnP `CM_Get_DevNode_Registry_PropertyW`（免管理员权限）提取无线接口对应的 **PCI/USB Vendor ID**、**总线类型**与**精确驱动版本号**，构造 `WifiConcurrencyCapabilities`。
- 对 Windows 11 的 [Dual-STA 能力](https://learn.microsoft.com/en-us/windows/win32/nativewifi/dual-sta-query-config)（`wlan_intf_opcode_secondary_sta_synchronized_connections`）仅做独立记录（写入 `dual_sta` 字段）；因 Windows 第二 STA 连接由系统同步管理，不假定可直接用它任意关联手机 GO。

#### 第二步：加固 `virtual_go.rs` 建组全链路
将现有 [virtual_go.rs](../interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/virtual_go.rs) 的建组流程升级为 9 步闭环：

```text
1. 采集 PrimaryNetworkSnapshot（主 STA 关联态、IPv4、默认路由与出口接口）
   ↓
2. 资源与子网冲突预检：
   - 检查 Windows 移动热点与 Legacy Wi-Fi Direct 冲突（移动热点优先，防 ResourceInUse）
   - 检查非虚拟适配器是否已占用 192.168.137.0/24（如 Hyper-V / WSL2 / ICS），
     修正现有 select_virtual_go_adapter_ipv4 中 `ip == 192.168.137.1` 的无条件豁免隐患
   ↓
3. 启动 WiFiDirectAdvertisementPublisher（Autonomous GO + LegacySettings）与 ConnectionListener
   ↓
4. 监听 PublisherStatus::Aborted 与 WiFiDirectError（ResourceInUse / RadioNotAvailable 立即失败）
   ↓
5. 在兼容性规则允许的超时预算内（默认 2200 ms，慢启动驱动可按规则放宽）轮询虚拟接口就绪
   ↓
6. 校验虚拟接口取得有效非 APIPA 私网 IPv4，并反查实际工作信道 actual_go_frequency_mhz
   ↓
7. 复核主 Wi-Fi 仍处于 wlan_interface_state_connected 且原有默认路由出口未被篡改
   ↓
8. 防火墙公用网络（Public Profile）入站联动检查：
   - 新拉起的 Microsoft Wi-Fi Direct Virtual Adapter #N 常被系统归入 Public Profile；
   - 若本机防火墙诊断检测到 Public Profile 未放行本程序 UDP 入站，记录结构化告警并引导诊断页「一键放行防火墙」
   ↓
9. 交接 XiaomiKcpListener 完成手机连接与业务认证 → 首次闭环成功标记 Verified，并全程受 NetworkProtectionGuard 监控
```

参考：[Microsoft Wi-Fi Direct 官方资源冲突说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/partnerapps/wi-fi-direct)。

#### 第三步：封死静默切走主 Wi-Fi 的回退路径
当 `PreparingLocalP2pGo` 失败或超时时，在 `wlan_rpc.rs` 中严格执行以下分支（不再无条件回发 `can_be_client = true`）：

```text
虚拟 GO 建组失败或超时
  ├── 支持其他无损并发方式（如独立 P2P GC）且非 Unstable → 尝试其他并发方式
  ├── 当前线路支持 52020 局域网回退且同网可达 → 回复 52020 走局域网
  ├── 出站/支持业务允许 BLE 且非 LanOnly → 回退 BLE GATT
  ├── 当前策略为 AllowSwitch 且通过 allow_client_join() 与确认授权 → 走 wlanapi 物理入组
  └── 禁止切网（ConcurrentOnly / LanOnly）→ 立即释放升级路由、保持原网并向用户明确提示
```

### 7.2 Linux

#### 协议适配纠偏与双后端架构
手机通过认证通道下发 `DIRECT-xx` SSID 和 WPA2-PSK 口令。[NetworkManager 1.54.3 的 P2P 接口](https://github.com/NetworkManager/NetworkManager/blob/1.54.3/src/core/supplicant/nm-supplicant-interface.c#L2958-L2984) 使用 WPS 和角色协商，不能直接消费这份凭据。

```text
LinuxWifiP2pDriver
├── ConcurrentP2pBackend（默认不断网优先）
│   ├── nl80211 Netlink 能力探测（解析 NL80211_ATTR_INTERFACE_COMBINATIONS）
│   ├── 独立虚拟 GO/AP 接口（锁定主 STA 同信道实现 SCC，配置 ipv4.never-default=yes 与 ipv4.ignore-auto-dns=yes）
│   ├── 独立 managed 客户端（要求双 managed 组合和创建接口的权限）
│   └── 原生 P2P 客户端（要求同一组合容纳 STA、P2P_CLIENT、P2P_DEVICE）
└── LegacyWifiBackend（切换主网须获模式或本次显式授权）
    └── 现有 nmcli 临时连接与原连接 UUID 恢复（interconnect-driver-linux/src/wifi_p2p/native.rs）
```

通过 `nl80211` 解析并校验：`interface_combinations`、`max_interfaces`、`num_different_channels`、`NL80211_IFTYPE_STATION`、`NL80211_IFTYPE_AP` / `NL80211_IFTYPE_P2P_GO`、`NL80211_IFTYPE_P2P_CLIENT`。任何并发虚拟接口获得 IPv4 后，强制禁止接管系统默认路由与 `/etc/resolv.conf` DNS。

原生入组需要 `wpa_supplicant` 的独立 `p2p-dev` 控制端点、`iw`、`ip`、Polkit 和随包提供的 `xiaomi-p2p-client`。`advertised` 表示可以申请本次入组，仍需系统授权及手机实际准入。只有用户发起的出站互传可以弹出系统授权框。拒绝或超时后，同网普通发送仅在尚未提交文件请求时使用已有认证 WLAN，显式直连终止。

辅助程序通过控制套接字提交一次客户端组模板，不保存配置，不在主接口执行 `SELECT_NETWORK`。关联完成后校验组、信道和有效 BSSID，只在新增组接口配置本机地址与指向组主的主机路由。取消、失败和会话结束通过关闭管道释放本次组。验证时需区分收到入组参数、独立接口关联、KCP 控制连接和文件正文完成四个阶段。

### 7.3 macOS

macOS 坚持**保守不断网、局域网体验优先**策略，利用已验证成熟的同网链路与个人热点恢复能力（详见 [模块 13 文档](modules/13_macbook_identity.md)）：

1. MacBook（类型 14）同网互传（`WLAN 128`）；
2. MacBook（类型 14）同网投屏与反控；
3. 小米电脑（类型 4）同网投屏 `52020` 拦截 + 反向 `WLAN (128)` 接管；
4. 类型 21 纯局域网副身份接收；
5. 非 `LanOnly` 模式下支持的 BLE GATT 文件传输；
6. 用户手动触发的手机个人热点连接与关闭后原网安全恢复；
7. 仅在 `AllowSwitch` 明确授权下，才调用 `CoreWLAN` 临时加入手机 GO。

---

## 八、主网络保护机制（`NetworkProtectionGuard`）

`NetworkProtectionGuard` 贯穿每一次并发直连建组与业务传输的完整生命周期。

### 8.1 建组前主网络快照

```rust
/// 并发直连启动前采集的主网络基线状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryNetworkSnapshot {
    pub connected: bool,
    pub interface: NetworkInterfaceId,
    /// 当前主网卡的脱敏连接标识（仅用于进程内比对是否发生用户手动换网，不落盘、不输出日志）。
    pub network_fingerprint: [u8; 32],
    pub local_addresses: Vec<IpAddr>,
    pub default_route: Option<RouteInfo>,
    pub frequency_mhz: Option<u32>,
    pub connectivity: ConnectivityState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    pub interface: NetworkInterfaceId,
    pub gateway: Option<IpAddr>,
    pub metric: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectivityState {
    Online,
    LocalOnly,
    Disconnected,
    #[default]
    Unknown,
}
```

### 8.2 运行期异常检测与自动处置矩阵

检测严格基于**操作系统原生网络事件通知**（Windows `WlanRegisterNotification` + `NotifyIpInterfaceChange` / `NotifyRouteChange2`、Linux Netlink / NM D-Bus、macOS `SCDynamicStore`）与现有 KCP 会话 RTT 度量，**严禁后台轮询第三方公网服务**。

| 异常事件 | 判定依据 | 自动处置动作 |
| :--- | :--- | :--- |
| 主 Wi-Fi 意外断开 | 主 STA 关联态变为 `Disconnected` 且非用户手动切换 | 立即停止本次虚拟 GO / 并发连接，启动原网保护与恢复，记录 `Unstable` |
| 默认路由被 P2P 接管 | 默认网关出口变为虚拟/P2P 接口或原默认路由消失 | 立即释放异常直连路径与临时接口，恢复原路由表，记录 `Unstable` |
| 原主网 IPv4 地址丢失 | 主接口原地址从适配器列表消失 | 等待短暂宽限窗口（如 1500 ms）观察 DHCP 续租，未恢复则释放直连退出 |
| 上网质量明显恶化 | 主网/KCP `srtt` 相对 `min_rtt` 持续膨胀或重传突增 | 触发 `TransferRateCoordinator` 快速压低文件互传速率（不断开连接） |
| 网卡驱动重置 / 消失 | 接口移除或驱动重启事件 | 立即清理本次临时资源与会话句柄，失效能力缓存并重新探测 |
| 用户主动切换 Wi-Fi | 主 STA 关联到与快照不同的新网络指纹 | **完全尊重用户操作**，立即停止恢复旧网络逻辑，按新网络状态重新评估 |
| 用户撤销直连许可 | 用户在设置中切换至 `LanOnly` 或关闭流转 | 立刻取消正在进行的建组/关联并释放守卫 |

### 8.3 自动止损与恢复红线

发生异常时的清理序列：停止虚拟 GO 广播 → 关闭已连对端句柄与临时 KCP 监听 → 释放 `P2pSessionToken` 与临时 Profile → 必要时在未发生用户换网的前提下尝试恢复原 Wi-Fi → 刷新局域网 mDNS 发现 → 将该 `(adapter_fingerprint, driver_version, band)` 组合写入本机 `Unstable` 熔断缓存。

**两条绝对红线**：
1. **绝不**为恢复网络而禁用/重启整张物理无线网卡；
2. **绝不**在用户手动切换到新 Wi-Fi 后强行把电脑抢回旧 Wi-Fi。

---

## 九、互传与投屏差异化性能调度及物理直连共享

### 9.1 文件互传：闭环拥塞限速（双向流控）

不通过窥探系统进程或音视频设备来猜测「是否在开视频会议」，而是基于**真实网络排队延迟与重传信号做闭环低优先级退让（类 LEDBAT Scavenger 策略）**，并直接复用 [bulk_control.rs](../interconnect-sdk/crates/interconnect-core/src/wire/kcp/bulk_control.rs) 中已有的双桶 `min_rtt_us`、`srtt_us`、`ack_gap_us` 与 `retransmitted_segments` 统计：

| 实时空口 / 业务状态 | 触发信号（闭环观测） | 互传目标带宽配额（初始调试基线） |
| :--- | :--- | :--- |
| 空闲状态 | 无活跃投屏、`srtt <= 1.25 * min_rtt`、零突发重传 | 约 80%～85% 可持续吞吐 |
| 普通并发上网 | 主网存在活跃流量、`srtt` 轻度抬升（`1.25x～1.6x`） | 约 60%～70% |
| 高敏低延迟竞争（如会议/游戏） | `srtt` 持续高于 `1.75 * min_rtt + 1.5 ms` 或重传率抬升 | 自动退让至 30%～40% |
| 正在妙享投屏 | `CastSessionState::Streaming` 活跃 | 优先保障投屏，互传退让至低配额并限制单次突发 |
| 严重拥塞 / 丢包突增 | 单 RTT 突发丢包或主网抖动告警 | 乘性快速降速（0.6x），网络稳定后加性平滑爬升 |

**双向差异化执行入口**：
- **出站（桌面 → 手机）**：在 `interconnect-core/src/transport/p2p/quality.rs` 提供统一轻量令牌桶 `TransferRateCoordinator`，同时接入 SDK 的 `EncryptedChannelStream::send_from_reader`（[stream.rs](../interconnect-sdk/crates/interconnect-core/src/channel_rpc/stream.rs)）与主仓 Express TCP 发送（[outbound_express.rs](../src/services/file_transfer/engine/outbound_express.rs)）。
- **入站（手机 → 桌面）**：**严禁**在 KCP 入站写盘前简单 `sleep`（否则内核 UDP 接收缓冲溢出将触发手机端 KCP 重传风暴，反而彻底堵死无线空口）；入站限速必须通过协议层动态收敛 KCP 接收通告窗口（`wnd`）以及 Express TCP（[inbound_tcp.rs](../src/services/file_transfer/engine/inbound_tcp.rs)）的套接字接收缓冲/读取节拍实施平滑反压。

### 9.2 投屏低延迟与稳定性保护

- **硬性禁扫描门禁**：只要任一设备处于 `CastSessionState::Streaming`，通过 `WifiP2pDriver::set_background_scan_suppressed(true)` 全局禁止本进程主动触发 `WlanScan`、`nmcli device wifi rescan` 或 `CoreWLAN` 全信道扫描，消除单网卡每数秒一次 50～150 ms 的离信道卡顿。
- **连接稳态保持**：同网优先已认证 WLAN；保留反向发起局域网投屏接管机制；已正常出流播放时不主动切换网络。
- **媒体指标反馈**：持续观测 RTP 丢包率、重排队列深度（[rtp_reorder.rs](../src/services/mirror/session/rtp_reorder.rs)）与视频解码队列积压；在手机协议支持的前提下动态请求降码率/关键帧，同时联动 `TransferRateCoordinator` 立即压缩同机文件互传配额。

### 9.3 同对端互传与投屏的物理直连共享

```text
                单张物理无线网卡
                       │
              TransferRateCoordinator
        ┌──────────────┼──────────────┐
        │              │              │
   主网日常上网      妙享投屏媒体     文件互传流
    (最高优先)       (高优先/禁扫描)  (闭环动态限速)
```

在现有 [p2p_services.rs](../src/runtime/p2p_services.rs)（`shared_link_active` 与 `renew_on_keepalive`）基础上，为 `P2pPolicy` 的活跃 P2P 物理关联增加**按已认证对端索引的引用计数租约**：
- 同一手机已通过虚拟 GO 或并发直连建立物理链路时，后续开启的投屏或互传直接复用该物理连接地址，各自维持独立的加密逻辑通道与会话代次；
- 仅当该物理链路上全部关联业务（投屏与互传）均结束后，才按空闲宽限期回收虚拟网卡与 P2P 租约，避免互传结束把正在进行的投屏一并断开。

---

## 十、网络设置单一数据源重构、无损迁移与网卡诊断 UI

### 10.1 单一数据源配置模型（消除双份开关语义冲突）

遵循仓库单一数据源架构准则，避免「三档模式」与「允许并发直连 / 保护当前网络」两组独立布尔值互相打架：

```rust
/// 核心网络与直连连接模式（单一事实源，三选一互斥）。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WifiDirectMode {
    /// 仅使用现有局域网：不建任何 P2P，互传不回退 BLE 文件传输；剪贴板/响铃等轻量蓝牙业务照常。
    LanOnly,
    /// 智能连接（默认推荐）：优先局域网，支持时启用不切主网的并发直连与 BLE，严禁自动切走主 Wi-Fi。
    #[default]
    ConcurrentOnly,
    /// 允许切换网络：局域网与并发直连均不可用时，允许临时切入手机直连网络并在结束后尝试恢复原网。
    AllowSwitch,
}

/// 与 `WifiDirectMode` 严格正交的高级网络体验调节项。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkAdvancedSettings {
    /// 即使硬件支持并发直连，同局域网时仍优先走现有路由器局域网（默认 `true`）。
    pub prefer_lan_when_concurrent: bool,
    /// 文件互传根据主网排队延迟与重传自动限速，保护上网体验（默认 `true`）。
    pub adaptive_rate_limit: bool,
    /// 投屏播放期间优先保障投屏并自动抑制文件互传与后台无线扫描（默认 `true`）。
    pub prioritize_mirror: bool,
}
```

> 小米电脑身份的「纯局域网接收（类型 21）」继续直接读取并操作既有 `LanReceiverState` 单一状态源，不在 `NetworkAdvancedSettings` 中再建平行布尔字段。

### 10.2 旧版 `TransferPreferences` 无损迁移规则

| 旧配置状态（`TransferSettings::explicit(mode)`） | 迁移后的 `WifiDirectMode` | 迁移后的 `prefer_lan_when_concurrent` | 说明 |
| :--- | :--- | :---: | :--- |
| `None`（用户从未显式修改过该身份偏好） | `WifiDirectMode::ConcurrentOnly` | `true` | 全平台统一默认不断网 |
| `Some(p)` 且 `!p.allow_cross_network` | `WifiDirectMode::LanOnly` | `p.prefer_lan` | 完整保留「仅局域网」意图 |
| `Some(p)` 且 `p.allow_cross_network && p.prevent_wifi_switch` | `WifiDirectMode::ConcurrentOnly` | `p.prefer_lan` | 完整保留「允许非切网直连但禁止切主网」意图 |
| `Some(p)` 且 `p.allow_cross_network && !p.prevent_wifi_switch` | `WifiDirectMode::AllowSwitch` | `p.prefer_lan` | **绝不擅自撤销**用户已显式保存的切网授权 |

### 10.3 GPUI 设置页与无线网卡诊断卡片改造

- **设置 → 互联 → 网络与直连**（改造 [device_profile.rs](../src/gpui_app/views/control_center/device_profile.rs)）：
  - 顶部三档单选直接绑定 `WifiDirectMode`：「智能连接（推荐）」「仅使用局域网」「允许切换网络」，每档附一句清晰的行为边界说明；
  - 下方「高级设置」折叠/卡片区仅展示正交开关：同网始终优先局域网、自动调整传输速度、投屏优先、纯局域网接收（小米电脑身份）、以及跳转到诊断页的「无线网卡诊断 >」入口。
- **设置 → 诊断 → 无线网卡与 Wi-Fi Direct**（扩展 [diagnostics.rs](../src/gpui_app/views/control_center/diagnostics.rs)）：
  - 动态展示：芯片厂商与总线类型（如 `Intel · PCIe`）、驱动版本、当前频段与信道（如 `5 GHz · 信道 149`）、局域网状态、`STA + GO 并发` / `STA + GC 并发` / `同信道并发` / `跨信道并发` 五态标签、当前通信路径、主 Wi-Fi 与网络保护状态、Windows 防火墙（Private/Public Profile）状态、上次直连结果与主网中断次数。
  - 所有复制/导出诊断文本严格脱敏：不包含完整 MAC、路由器 SSID、设备序列号或个人本地路径。

---

## 十一、两阶段无线网卡兼容性自检设计

在诊断页「无线网卡与 Wi-Fi Direct」卡片提供**「检测无线网卡兼容性」**入口，拆分为严格隔离的两个阶段：

### 第一阶段：基础静态与环境检测（零断网风险，可自动执行）
1. 采集无线网卡芯片厂商、总线类型与驱动版本号；
2. 检查操作系统 Wi-Fi Direct / `nl80211` / `CoreWLAN` 服务与接口就绪态；
3. 检查驱动声明的虚拟接口与并发组合能力；
4. 检查当前主 Wi-Fi 频段、信道（是否 DFS）与默认路由基线；
5. 检查权限、Windows 移动热点占用与 `192.168.137.0/24` 子网冲突；
6. 检查 Windows 防火墙（含 Public Profile）入站 UDP/TCP 放行状态；
7. 读取本机历史兼容性记录与命中的 `WifiCompatibilityRule`。

### 第二阶段：受控并发实测（仅用户手动点击启动）
因真实拉起虚拟网卡在极少数问题驱动上仍可能造成瞬时抖动，必须由用户显式点击触发，并全程由 `NetworkProtectionGuard` 护航、随时可取消、结束后强制清理：

1. 系统无线接口与主网基线快照
2. Wi-Fi Direct 服务与热点冲突复核
3. 虚拟网卡 Autonomous GO 创建（无真实文件发送）
4. 虚拟网卡非 APIPA 私网 IPv4 分配与实际信道读取
5. 主 Wi-Fi 关联保持校验
6. 默认路由与原网出口保持校验
7. 本地 KCP 监听端口绑定与防火墙状态校验
8. *(可选，存在已认证在线手机时)* 手机直连入组与加密握手测试
9. *(可选，用户同意时)* 小样本往返校验与短时投屏稳定性探测
10. 临时虚拟接口与配置彻底清理复核

**严格结果分级**：
- **无手机参与**：第 1～7、10 步全部通过后，仅展示「本机并发建组与主网保持就绪（`LocalGoVerified`）」，**不得**直接将能力标记为完整业务验证通过；
- **有已认证手机完成第 8～9 步且主网中断次数为 `0`**：正式将本机该驱动版本的对应能力晋升为 `CapabilityState::Verified` 并写入持久化缓存。

---

## 十二、分阶段开发路线图（阶段 1～10 文件级改造清单）

严格按「先打透 P0 不断网基线，再扩 P1 并发能力与多平台生态」的顺序分里程碑推进；每个阶段完成后统一运行对应单元测试与架构门禁回归：

| 阶段 | 优先级 | 核心目标 | 涉及 Crate 与关键文件 | 核心新增/修改符号与回归门禁 |
| :---: | :---: | :--- | :--- | :--- |
| **1** | **P0** | 策略解耦与动作级切网收口 | `interconnect-core/src/driver_api/wifi_p2p.rs`<br>`interconnect-core/src/session/wlan_rpc.rs`<br>`interconnect-core/src/session/wlan_rpc/p2p_upgrade.rs`<br>`interconnect-core/src/transport/p2p/{negotiation.rs, association.rs}`<br>`src/host/device_profile.rs`<br>`src/runtime/host_adapter.rs`<br>`src/runtime/sync/mishare.rs`<br>`src/services/{file_transfer,mirror}/channel_adapter.rs` | 引入 `P2pAction` 与 `switches_primary_wifi_for`；清理静态 `permits_p2p()` 对 `WlanChannelProfile.allow_p2p_upgrade` 的截断；封死 `PreparingLocalP2pGo` 失败绕过 `allow_client_join()` 回发 `can_be_client = true`；落地 `WifiDirectMode::LanOnly` 严格零 P2P 零 BLE 文件回退；新增单元测试覆盖全部路径矩阵 |
| **2** | **P0** | 主网络快照与保护守卫 | `interconnect-core/src/driver_api/wifi_p2p/connection.rs`<br>`interconnect-core/src/transport/p2p/protection.rs`<br>`interconnect-driver-{windows,linux,macos}/src/wifi_p2p/` | 实现 `PrimaryNetworkSnapshot`、`NetworkProtectionGuard` 与 7 类异常止损状态机；模拟主网断开、路由被抢占与用户手动换网（绝不抢回）单测 |
| **3** | **P0** | Windows 虚拟 GO 并发校验加固 | `interconnect-driver-windows/src/wifi_p2p/{virtual_go.rs, native.rs}`<br>`src/platform/firewall.rs`（联动检查） | 将 `WiFiDirectAdvertisementPublisher::new().is_ok()` 降级为 `Advertised`；补齐移动热点与非虚拟接口 `192.168.137.0/24` 冲突预检、建组后主 STA/路由复核、Public 防火墙检测联动 |
| **4** | **P0** | 同网互传与投屏接管稳固 | `src/runtime/sync/mirror_cast/native.rs`<br>`src/services/mirror/session.rs`<br>`interconnect-driver-{windows,linux,macos}/src/wifi_p2p/` | 实现 `set_background_scan_suppressed` 投屏播放期全局禁扫描；加固 `52020` 同网拦截与反向 `WLAN (128)` 接管重试恢复 |
| **5** | **P1** | 无线能力模型、厂商识别与历史缓存 | `interconnect-core/src/driver_api/wifi_p2p/capabilities.rs`<br>`interconnect-core/src/transport/p2p/{compatibility.rs, history.rs}`<br>`interconnect-core/src/host_api.rs`<br>`interconnect-driver-windows/src/wifi_p2p/native.rs`<br>`src/runtime/host_adapter.rs` | 免提权 PnP/sysfs 厂商与驱动版本读取；五态迁移状态机；`WifiCompatibilityRule` 匹配器；脱敏历史缓存持久化与失效重评单测 |
| **6** | **P1** | 同信道优先（SCC）与跨信道（MCC）策略 | `interconnect-core/src/transport/p2p/channel_plan.rs`<br>`interconnect-core/src/transport/p2p/strategy.rs`<br>`interconnect-driver-windows/src/wifi_p2p/native/channel.rs` | `WifiChannelPlan` 计算与实测信道回填（禁止伪造期望信道）；双轨策略引擎（出站选路 + 入站协议适配）完整接入 |
| **7** | **P1** | Linux `nl80211` 原生并发 P2P 后端 | `interconnect-driver-linux/src/wifi_p2p/{mod.rs, nl80211.rs, concurrent_go.rs, native.rs}` | `nl80211` `interface_combinations` 解析器；同信道虚拟 GO/AP 建组与 `ipv4.never-default=yes` / `ignore-auto-dns=yes` 路由保护；`LegacyWifiBackend` 受 `AllowSwitch` 严格门控 |
| **8** | **P1** | 闭环动态限速、投屏优先与物理链路共享 | `interconnect-core/src/transport/p2p/quality.rs`<br>`interconnect-core/src/wire/kcp/bulk_control.rs`<br>`interconnect-core/src/channel_rpc/stream.rs`<br>`src/services/file_transfer/engine/{outbound_express.rs, inbound_tcp.rs}`<br>`src/runtime/p2p_services.rs` | 接入 `BulkStreamController` RTT/重传闭环退让；出站统一令牌桶（KCP + Express TCP）与入站窗口反压；同对端互传/投屏物理链路共享引用计数 |
| **9** | **P1** | 单源网络设置、无损迁移与两阶段自检 UI | `src/host/device_profile.rs`<br>`src/app_api/`<br>`src/gpui_app/views/control_center/{device_profile.rs, diagnostics.rs}` | 落地 `WifiDirectMode` + `NetworkAdvancedSettings` 单一数据源及旧 `TransferPreferences` 无损迁移测试；上线无线网卡诊断卡片与两阶段自检交互流水线 |
| **10** | **持续** | 多品牌真机回归与定向兼容修正 | `docs/` 实测记录与 `compatibility.rs` | 按 §13 统一验收矩阵在 Intel / Realtek / MediaTek / Qualcomm / Broadcom / Apple / USB 网卡上分批实测并按证据补充修正规则 |

---

## 十三、统一验收矩阵与防回退门禁

### 13.1 端到端验收标准

| 编号 | 验收场景 | 核心通过指标 |
| :---: | :--- | :--- |
| **T01** | 同网双向互传（含小文件与多文件批量） | 全程不切换主 Wi-Fi，SHA-256 逐字节一致，主网中断次数 `= 0` |
| **T02** | 同网妙享投屏持续 30 分钟 | 主 Wi-Fi 无异常断开，播放期本进程主动无线扫描次数 `= 0`，无周期性离信道卡顿 |
| **T03** | 单网卡并发直连互传（`ConcurrentOnly`） | 虚拟网卡建组成功且原有互联网出口、默认路由与 DNS 全程保持不变 |
| **T04** | 连续执行 10 次并发互传（含中途取消） | 每次结束后无虚拟适配器、无临时 WLAN/NM Profile、无残留 KCP 监听句柄 |
| **T05** | 传输 1 GB 大文件（双向） | 文件完整性校验通过，期间主网络网页浏览与低延迟通信保持可用 |
| **T06** | 投屏期间并发传输大文件 | 投屏不中断、不掉线，文件互传自动降速让出空口并在投屏结束后恢复 |
| **T07** | 虚拟 GO 建组失败 / 移动热点冲突 / APIPA | 在 `ConcurrentOnly` 下绝不静默切主网，也不向手机误发 `can_be_client = true` 造成 15 秒卡死 |
| **T08** | `LanOnly`（仅使用局域网）无同网路由 | 互传与投屏零 P2P、零 BLE 文件传输回退，快速失败并明确提示接入同一局域网；剪贴板/响铃蓝牙业务不受影响 |
| **T09** | 驱动不支持并发或命中 `Unstable` 熔断 | 自动选择其他允许路径，不进入死循环重试 |
| **T10** | 系统休眠唤醒与用户手动切换 Wi-Fi | 休眠唤醒后重新探测能力并恢复发现；用户手动切网时绝不强行抢回旧网络 |

### 13.2 统计口径、离线回归覆盖与防回退门禁

1. **分环境量化统计**：真机验证统一记录「芯片厂商、总线类型、驱动版本、操作系统版本、主网中断次数、默认路由变更次数、建组耗时、RTT 分布、丢包率、业务成功率」，所有日志与报告严格脱敏（严禁写入真实 MAC、SSID、DID、短 ID 或本地路径）。
2. **离线自动化回归覆盖映射（T01–T10，模拟驱动与协议回环，不等同于真机认证）**：

| 验收编号 | 离线覆盖状态 | 对应离线单元测试 / 静态门禁覆盖点 | 仍需阶段 10 真机确认 |
| :---: | :---: | :--- | :--- |
| **T01** | 已离线覆盖 | `interconnect-core` 策略选路与 `SameSubnetLan` 优先单测、同网双端回环传输单测 | 多机型同网双向大/小文件实际零切网与 SHA-256 核验 |
| **T02** | 已离线覆盖 | `set_background_scan_suppressed` 播放期启停单测、`52020` 拦截与反向 `WLAN (128)` 接管单测 | 30 分钟真机投屏连续播放与无离信道卡顿实测 |
| **T03** | 已离线覆盖 | `P2pAction::HostAutonomousGo` / `JoinConcurrentGc` 动作级切网判定、`NetworkProtectionGuard` 路由基线校验与 Linux `nl80211` 组合解析单测 | 多品牌真机虚拟 GO 建组与原互联网出口/DNS 保持实测 |
| **T04** | 已离线覆盖 | 虚拟 GO RAII 清理、`P2pSessionToken` 同对端引用计数释放与取消中止单测 | 真机连续 10 次建组/取消后网卡、Profile 与端口残留核查 |
| **T05** | 已离线覆盖 | `TransferRateCoordinator` 闭环限速（`BulkStreamController` RTT/重传退让、Express TCP 出站令牌桶与入站窗口反压）单测 | 1 GB 真机双向大文件与主网网页/会议并发体感压测 |
| **T06** | 已离线覆盖 | 投屏活跃态与 `TransferRateCoordinator` 联动降速/恢复、同对端物理直连引用计数共享单测 | 投屏期间真机并发传输大文件的帧率与不掉线实测 |
| **T07** | 已离线覆盖 | `PreparingLocalP2pGo` 失败在禁止切网下绝不回发 `can_be_client = true`（零 15 秒黑洞）、Windows 移动热点与 `192.168.137.0/24` 冲突预检单测 | 真机触发移动热点占用与 APIPA 场景下的零切网降级验证 |
| **T08** | 已离线覆盖 | `WifiDirectMode::LanOnly` 严格零 P2P 零 BLE 文件回退单测、旧 `TransferPreferences` 全组合无损迁移单测、`check_arch.sh` 服务层防绕过门禁 | 真机验证 `LanOnly` 异网快速失败提示且剪贴板/响铃不受影响 |
| **T09** | 已离线覆盖 | `CapabilityState` 五态迁移、`Unstable` 熔断冷却与 `WifiCompatibilityRule` 匹配器单测 | 驱动不支持或异常降级后真机不进入重试死循环验证 |
| **T10** | 已离线覆盖 | `NetworkProtectionGuard` 模拟主网断开、路由抢占止损、驱动版本/频段变更失效重评，以及用户手动换网绝不抢回旧网单测 | 系统休眠唤醒恢复与用户主动切换 Wi-Fi 真机验证 |

3. **静态架构防回退门禁（已接入 [scripts/check_arch.sh](../scripts/check_arch.sh)）**：
   - 禁止 `src/services/` 绕过 `P2pPolicy` / `HostAdapter` 直接读取 `permits_p2p`、`permits_p2p_for_path`、`prevent_wifi_switch`、`allow_cross_network`、`WifiDirectMode` 静态截断 `WlanChannelProfile`；
   - 禁止 `interconnect-core` 直接访问或硬编码 `wifi_compatibility.json` 磁盘文件，无线网卡兼容性缓存必须经 `HostAdapter` 脱敏回调持久化。

### 13.3 阶段 10 多品牌真机实测记录与 `WifiCompatibilityRule` 准入模板

> **实测边界说明**：下表当前均为「待实测」占位，**严禁预填未实测通过结论**，且后续填写仅允许记录公开市场型号、操作系统与驱动版本及脱敏指标，禁止写入真实 MAC、SSID、DID、短 ID 或个人本地路径。

#### 多品牌真机回归登记表（待执行）

| 厂商 | 总线 | 公开网卡型号 | 操作系统与驱动版本 | 手机型号与系统版本 | 覆盖用例（T01–T10） | 主网中断 / 路由变更 | 建组耗时与并发模式（SCC/MCC） | 实测结论与日期 |
| :--- | :--- | :--- | :--- | :--- | :--- | :---: | :--- | :--- |
| Intel | PCIe/CNVi | *待填（如 AX200 / AX210 / BE200）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| Realtek | PCIe | *待填（如 RTL8852AE / RTL8852BE / RTL8852CE）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| MediaTek | PCIe | *待填（如 MT7921 / MT7922 / MT7925）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| Qualcomm | PCIe | *待填（如 QCA / FastConnect 系列）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| Broadcom | PCIe | *待填（如 BCM 系列）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| Apple | Integrated | *待填（Apple 内置无线网卡）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |
| USB 适配器 | USB | *待填（公开外接 USB 无线网卡型号）* | *待填* | *待填* | *待测* | *待测* | *待测* | 待实测 |

#### `WifiCompatibilityRule` 准入登记模板（遵循 §4.3 准入铁律）

仅当出现**可稳定复现的真机缺陷日志**时，方可按以下模板提交至 `interconnect-core/src/transport/p2p/compatibility.rs` 并同步归档记录：

```markdown
- **规则编号**：COMPAT-YYYYMMDD-NN
- **硬件与环境（仅公开型号）**：厂商 `WifiVendor::...` / 总线 `WifiBusType::...` / 公开型号 / 操作系统版本 / 命中驱动版本区间 `VersionRange`
- **复现步骤与现象**：清晰步骤、连续复现次数、异常表现（主网断开 / 路由抢占 / APIPA / MCC 严重丢包等）
- **脱敏证据摘要**：主网中断次数、建组耗时、错误码或脱敏诊断包关键指标（不含 MAC/SSID/DID/短 ID/本地路径）
- **拟施加修正字段**：`prefer_same_channel` / `disable_concurrent_go` / `disable_concurrent_gc` / `disable_mcc` / `readiness_timeout` / `max_airtime_ratio_pct`
- **复验结果与验证日期**：应用规则后的对应 T01–T10 复测结果及日期
```

---

## 结语

软件无法保证每一张单物理无线网卡、每版老旧驱动与所有手机协议分支都能同时达成「高速直连」与「绝对不断网」——尤其当手机端协议强制要求 P2P 而本地网卡硬件/驱动确实不支持并发时，系统必须在「保持上网」与「完成本次业务」之间做出明确取舍。本方案将**默认保护当前网络（`ConcurrentOnly`）**确立为不可静默突破的底线，把单网卡并发直连作为经受控验证的渐进增强能力，并将破坏性切网的最终决定权完全留给用户。
