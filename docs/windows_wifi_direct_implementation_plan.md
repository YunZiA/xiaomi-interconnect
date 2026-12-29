# Windows Wi-Fi Direct（P2P）架构与验证规范

> 目标：让 Windows 版本真正能加入小米手机建立的 Wi-Fi Direct 组（GO），从而
> 在 MiShare 传输时走 P2P KCP，而不是先在 WLAN 上等手机自己 ~15 秒建组超时。
>
> 结论：**用 `wlanapi.dll` 把手机的 GO 当成普通 WPA2-PSK AP 关联**（手机下发的
> `WifiP2pConfig` 里本来就带 `ssid` + `pwd`，就是给 legacy 客户端用的）。
> **不采用** WinRT `Windows.Devices.WiFiDirect` 作为接入手段：它绕开手机给出的
> SSID/口令自己做 GO 协商，与协议模型不符（其能力另作诊断展示，见 §2.2）。

> - 2026-12-06 后续迁出：`src/platform/wifi_p2p/` 原生后端（Linux NetworkManager / Windows `wlanapi`）已迁入 `interconnect-sdk/crates/interconnect-driver-{linux,windows}/src/wifi_p2p/`，P2P 协商与会话已迁入 `interconnect-sdk/crates/interconnect-core/src/transport/p2p/`，主仓 `src/platform/wifi_p2p/mod.rs` 与 `src/continuity/transport/p2p/` 保留桥接/重导出。以下保留设计原文与历史实测证据。
> - 2026-12-26 架构演进（虚拟网卡 Autonomous GO 优先 + `wlanapi` 自动回退）：新增 `interconnect-sdk/crates/interconnect-driver-windows/src/wifi_p2p/virtual_go.rs`，在保留原有 `wlanapi` 客户端入组作为回退路径的前提下，优先使用 WinRT `WiFiDirectAdvertisementPublisher`（Autonomous GO + LegacySettings）在 Wi-Fi Direct 虚拟网卡上建组，从而不切换主物理 Wi-Fi；详见 §2.3。当前仅完成纯 Rust 逻辑单测与本地协议回环测试，Windows 真机实测仍待验证。

## 实施状态（2026-11-06）

| 阶段 | 状态 | 证据 |
| --- | --- | --- |
| Phase 0 决策门（手工 `netsh` 加入手机组） | 未执行（需要手机现场建组） | — |
| Phase 1 后端 `src/platform/wifi_p2p/windows.rs` | 已实现 | 当前 `cargo test` 覆盖接口探测、profile 编码等单测；此前适配器探测返回 `ready`。缺失 SSID 的手动失败路径记录 `ConnectTimeout` 并清理 profile；手机 GO 成功关联仍待验证 |
| Phase 2 诊断界面 | 已实现 | 设置 →「诊断」页显示 P2P 卡片；`ready` 文案为「后端可用」，不会声称 GO 入组已成功；`复制诊断` 输出 `p2p.*` |
| Phase 3 文档 | 已落地 | 本文、`docs/service_api.md`、`docs/modules/README.md` |
| 真机加入 GO 组（成功路径） | **待验证** | 需手机建组后用 `MISHARE_P2P=always` 实测一次 MiShare |
| 实测“拒绝 P2P”的代价 | 约 9.2 s / 15.0 s | 只回 `ServerQuery` 应答约 9.2 s 后重开路由；额外补 `ClientIntroductionAck` 的两次日志约 15 s 后断开。07:23 复测仍见 `Disconnect status=15006`，不能靠拒绝/ack 保证立即回落 |
| 官方 PC 客户端对照 | 不切 Wi-Fi、立即开传 | 用户实测；新建链通常由设备信息里的 P2P 能力决定是否询问，但手机缓存的设备能力/设置可能继续触发旧请求 |

Windows 成功加入手机 GO 的路径仍未验证：还缺一次 `WlanConnect` 成功、获得 P2P DHCP 地址并重开 KCP 的真机记录。AX201 `probe() == ready` 仅证明 WLAN API 与接口可用，不代表已通过手机 GO 入组验证。失败路径与清理曾在本机跑过；安全边界和成功路径见后文。

---

## 1. 现状（代码事实）

| 接口 | 当前实现 | Windows 上的实际行为 |
|---|---|---|
| `wifi_p2p::p2p_supported()` | Linux 检查 `nmcli`；Windows 调用 `wlanapi` 探测接口 | AX201 接口返回 `ready`；具体手机 GO 关联成功尚未验证 |
| `wifi_p2p::connect_to_phone_p2p_group()` | Linux 用 `nmcli`；Windows 建临时 WLAN profile 并调用 `WlanConnect` | Windows profile 使用进程/会话唯一名称；目标网段 IPv4 与 KCP 重连代码已实现 |
| `wifi_p2p::local_wifi_mac_and_freq()` | Linux 从 `/sys/class/net` 与 `iw` 读取；Windows 通过 WLAN API / 网络接口信息读取 | 当前机器可返回真实 MAC/信道；加入 GO 成功路径待验证 |
| `wifi_p2p::local_bluetooth_mac()` | Linux `bluetoothctl`；Windows WinRT `BluetoothAdapter` | Windows 由实际适配器查询 |
| `wifi_p2p::spawn_p2p_client_upgrade_worker()` | 平台无关：连接 P2P KCP → PhysConn → ClientIntroduction → ResponseOfPeerPort | 逻辑已落地；Windows GO 接入未实测 |
| `wifi_p2p::advertised_medium_types()` | 由 `p2p_advertise_medium()` 决定 bit 32 | Auto 同网抑制；非同网且后端探测 ready 时会尝试 P2P |

协议侧证据：`WifiP2pConfig`（`src/continuity/wire/netbus_frame.rs`）含有
`ssid / pwd / auth_type / band_type / device_type / channel / kcp_server / local_ip / mac_addr`。
Android 组主机将 SSID/口令下发给客户端；Windows 用 WLAN API 的普通 profile 关联实现。
这一路径的协议语义与代码已核对，但实际手机 GO 兼容性还需真机成功测试。

`online_codes` 与 `medium_types` 均由 `advertised_online_media()` / `advertised_medium_types()` 派生，
不再无条件宣称 medium `32`。

### 1.1 本机能力实测（2026-11-06，开发机）

```text
netsh wlan show interfaces
  名称: WLAN  说明: Intel(R) Wi-Fi 6 AX201 160MHz  状态: 已连接
  SSID: CMCC-…-5G  波段: 5 GHz  通道: 149  WPA2-个人/CCMP
netsh wlan show drivers
  驱动程序版本: 23.150.0.4
  支持的承载网络: 否
  支持的无线显示器: 是 (图形驱动程序: 是，WLAN 驱动程序: 是)
```

结论：

- **P2P 栈可用**。「支持的无线显示器」为“是”意味着 WLAN 驱动实现了 Wi-Fi Direct
  （Miracast 与我们的场景共用同一套 P2P 客户端/GO 能力）。
- **「支持的承载网络: 否」不影响本方案**：那是旧的 SoftAP / Hosted Network 特性，
  与 Wi-Fi Direct 无关。
- 单网卡会切走当前 AP（5 GHz 149），加入 GO 后本机 WLAN 会话断开。
- **官方 PC 客户端不切 Wi-Fi 且立即开传**（用户实测）。对应到本实现：默认（`Auto`）
  在**确认对端就在本机局域网内时不声明 medium 32**（判据是 mDNS / BLE 下发的同网段
  端点 / 已认证 KCP 路由，与 PC 自己是有线还是无线无关），新建或刷新后的设备记录不会声明 medium 32，手机通常直接走 WLAN；但手机仍可能按旧缓存/设置发起一次 P2P 请求。

## 2. 三条技术路线

| 路线 | 原理 | 前提 | 结论 |
|---|---|---|---|
| **A. WLAN API legacy 关联** | `WlanSetProfile`(WPA2-PSK) + `WlanConnect`，把手机 GO 当 AP | 驱动允许普通 STA 关联 P2P BSS；单网卡会断开原 Wi-Fi | 自动回退方案 |
| B. WinRT `WiFiDirectDevice.FromIdAsync` 主动入组 | 通过 WinRT 设备枚举与配对协商加入手机组 | 发现周期 >5 s 且绕开手机下发的 SSID/口令模型 | 不采用（仅保留诊断探针） |
| **C. Windows 虚拟网卡 Autonomous GO（推荐优先）** | `WiFiDirectAdvertisementPublisher`（Autonomous GO + LegacySettings）+ `WiFiDirectConnectionListener` + IP Helper 非 APIPA 网关自检 | 无线网卡与驱动支持 Wi-Fi Direct 虚拟适配器；无移动热点资源冲突 | 主方案（失败/APIPA 时自动回退路线 A） |

### 2.1 路线 A 的 API 序列（零位置权限）

> 为避免触发 Windows 位置权限审计，Windows 驱动在后台刷新与主动入组/自检全路径均**零位置权限 API 调用**：不再调用 `WlanScan`、`WlanGetAvailableNetworkList`、`WlanGetNetworkBssList` 或 `wlan_intf_opcode_current_connection`（由 `scripts/check_arch.sh` 静态门禁锁死）。

| 步骤 | API | 说明 |
|---|---|---|
| 打开会话 | `WlanOpenHandle(2, NULL, &ver, &h)` | 普通用户可调用，无位置权限要求 |
| 选接口 | `WlanEnumInterfaces` | 排除描述含 `Wi-Fi Direct` / `Hyper-V` 的虚拟适配器 |
| 订阅通知 | `WlanRegisterNotification(h, WLAN_NOTIFICATION_SOURCE_ACM, ...)` | 仅订阅 ACM 连接生命周期事件，不触发位置权限 |
| 写 profile | `WlanSetProfile(h, &guid, WLAN_PROFILE_USER, xml, NULL, true, NULL, &reason)` | **`WLAN_PROFILE_USER` 是免提权的关键**；profile 可直连隐藏 SSID，无需前置扫描 |
| 发起关联 | `WlanConnect` | 直接按 profile 名发起关联 |
| 等连接 | `WlanRegisterNotification(ACM)` 事件 + `GetConnectedSsid()` | 通过 ACM 关联完成/失败通知与 `GetConnectedSsid()` 核对目标 SSID，不再轮询 `wlan_intf_opcode_current_connection` |
| 等地址 | `ConvertInterfaceGuidToLuid` + `GetAdaptersAddresses(AF_UNSPEC)` | 只看已加入接口的无线地址；优先手机声明的 `/24` 网段，默认 `192.168.49.0/24` 仅回退 |
| 清理 | 仅当 `GetConnectedSsid()` 仍连着本次目标 SSID 时 `WlanDisconnect`，随后删除唯一临时 profile 并关闭句柄 | 避免 Drop 断开用户已经切换到的其它 WLAN；Windows 尝试回连原网络 |

profile XML 的 `name` 为 `xiaomi-p2p-gc-<pid>-<serial>`（每会话唯一，避免覆盖或删除用户已有的同名 profile）；下例仅展示 SSID/认证结构：

```xml
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>xiaomi-p2p-gc-1234-0</name>
  <SSIDConfig><SSID><name>DIRECT-xx-...</name></SSID><nonBroadcast>true</nonBroadcast></SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>auto</connectionMode>
  <MSM><security>
    <authEncryption>
      <authentication>WPA2PSK</authentication>
      <encryption>AES</encryption><useOneX>false</useOneX>
    </authEncryption>
    <sharedKey><keyType>passPhrase</keyType><protected>false</protected>
      <keyMaterial>明文口令</keyMaterial></sharedKey>
  </security></MSM>
</WLANProfile>
```

注意：SSID 含非 ASCII 时必须写成 `<hex>`；XML 需转义 `& < > " '`。

### 2.2 路线 B 的实测与结论

微软文档写着 “You must enable the **Proximity** capability to communicate with
Wi-Fi Direct devices.”（`Windows.Devices.WiFiDirect.WiFiDirectDevice`），按理需要
MSIX 包身份。**实测（2026-11-06，本机便携 exe）**：

```text
WiFiDirectDevice::GetDeviceSelector()            -> Ok
DeviceInformation::FindAllAsyncAqsFilter(...)    -> Ok（耗时 5.27 s）
```

即**枚举**并未被包身份拦下，只是要等系统的 P2P 发现周期（5 s 以上）。因此：

- 诊断里的 `p2p.winrt_p2p` 已改为直接反映 `P2pCapabilities::host_autonomous_go` 能力（即 `WiFiDirectAdvertisementPublisher` 建组能力），**不再启动后台 `FindAllAsyncAqsFilter` 枚举**；
- 依旧不用它做**接入**：`FromIdAsync` 会走微软自己的 GO 协商与配网，而协议要求
  加入手机已经建好、且用 `ssid`/`pwd` 明文下发的那一组，并连 `192.168.49.1` 的 KCP。
  两条路即使都“连上”，地址与路由模型也不一致，收益不抵成本。

### 2.3 路线 C：Windows 虚拟网卡 Autonomous GO 与自动回退（2026-12-26）

为避免单网卡 Windows 设备在 P2P 互传时断开主物理 Wi-Fi，`interconnect-driver-windows` 新增 `wifi_p2p/virtual_go.rs` 实现 `WifiP2pDriver::host_group`（`P2pCapabilities::host_autonomous_go`），与路线 A 的 `wlanapi` 客户端入组形成「虚拟网卡优先、失败自动回退」双层架构：

1. **能力探测与切网语义**：`native::probe()` 在检测到可用无线网卡后同步检测 `WiFiDirectAdvertisementPublisher::new()`，可用时声明 `host_autonomous_go = true`，此时 `switches_primary_wifi()` 返回 `false`；不可用时仍保留 `join_legacy_ap = true` 作为回退。
2. **凭据与 WinRT 建组**：
   - `generate_go_credentials` 确保 SSID 以 `"DIRECT-"` 开头且长度 `<= 32`（默认 `DIRECT-XM-<4 位大写字母数字>`），WPA2 口令为 `8..=63` 字节 ASCII 可打印字符；
   - 启用 `SetIsAutonomousGroupOwnerEnabled(true)`、`ListenStateDiscoverability::Normal` 与 `LegacySettings`（通过 `PasswordCredential` 写入 SSID/口令），并注册 `WiFiDirectConnectionListener::ConnectionRequested` 接纳非 legacy P2P 对端；
   - 注册 `publisher.StatusChanged` 监听 `Aborted` 状态及 `WiFiDirectError`（如移动热点占用的 `ResourceInUse`、`RadioNotAvailable`），一旦中止立刻失败而不空等超时。
3. **IP Helper 非 APIPA 网关自检（2.2 s 预算，80 ms 轮询）**：
   - 启动前先快照全部非虚拟网卡的既有 IPv4 集合，防止误选主物理 STA 网卡地址；
   - 启动后轮询 `GetAdaptersAddresses`，通过 `select_virtual_go_adapter_ipv4` 仅接受处于 `IfOperStatusUp` 状态、且拥有有效私网单播 IPv4（如 `192.168.137.1`）的 Wi-Fi Direct 虚拟适配器（或新上线且不复用主网卡 IP 的无线接口）；
   - **明确拒绝 `169.254.0.0/16` APIPA 链路本地地址**、回环、未指定、组播与广播地址。若 2.2 s 内虚拟网卡仅有 APIPA 地址或未分配有效网关，立即释放 RAII 守卫 `WindowsVirtualGoGuard`（反注册事件回调、`Stop()` 广播并关闭已连 `WiFiDirectDevice`）并返回错误，由 `WlanRpcSession` 无缝回退至路线 A（`wlanapi`）。
4. **当前验证边界**：
   - **已验证**：跨平台纯 Rust 单元测试（`virtual_go.rs` 覆盖 `192.168.137.1` 选中、拒绝主 STA 既有 IP、拒绝 `169.254.x.x` APIPA、拒绝 Down 态适配器及 SSID/口令约束）以及核心层协议回环测试；
   - **待验证**：Windows 物理真机上 `WiFiDirectAdvertisementPublisher` 实际拉起虚拟网卡、手机以客户端入组并完成 KCP 传输，以及与 Windows 移动热点冲突时的 `ResourceInUse` 自动回退实测。

## 3. 方案设计

### 3.1 模块划分

```
src/platform/wifi_p2p/mod.rs        # 平台能力、入组契约、诊断与恢复守卫
src/platform/wifi_p2p/linux.rs      # NetworkManager 后端
src/platform/wifi_p2p/windows.rs    # Windows WLAN 后端
src/continuity/transport/p2p/      # 升级策略、NetBus 协商、KCP 会话及业务通道交接
```

`platform/wifi_p2p/mod.rs` 提供平台无关入口。协议层将 WifiP2pConfig 转换为 P2pJoinConfig 后调用：

```rust
pub fn p2p_supported() -> bool;
pub fn join_group(cfg: &P2pJoinConfig) -> anyhow::Result<(String, Option<JoinGuard>)>;
pub fn local_wifi_mac_and_freq() -> (String, u32);
```

`JoinGuard` 把现在的 `P2pNmConnectionGuard` 泛化（Linux 包 nmcli guard，Windows 包 WLAN
句柄 + profile 名）。协议升级工作线程位于 `continuity/transport/p2p/session.rs`，
持有守卫直至业务传输结束。

### 3.2 能力探测

照抄 BLE 的语义分层（`src/bluetooth/capabilities.rs`）：

```rust
pub enum P2pStatus {
    Unsupported { reason: String },              // 无 WLAN 网卡 / 射频关闭 / 无 nmcli
    Ready {
        backend: P2pBackend,                     // Nmcli | WlanApi
        interface: String,                       // 网卡友好名
        interface_guid: String,                  // Windows 才有，Linux 为空
        capabilities: P2pCapabilities,
    },
    Failed { error: String },                    // 探测过程本身失败
}

pub struct P2pCapabilities {
    pub join_legacy_ap: bool,      // WlanSetProfile + WlanConnect 可用
    pub host_autonomous_go: bool,  // WiFiDirectAdvertisementPublisher 虚拟网卡建组可用
}

// `winrt_p2p` 直接反映 `host_autonomous_go` 能力，不再启动后台 `FindAllAsyncAqsFilter` 枚举。
pub fn winrt_p2p_available() -> bool;
```

探测结果缓存 **60 秒**（`WlanOpenHandle` + `WlanEnumInterfaces` 实测 < 1 s），
`p2p_supported()` 只读缓存；用户开关 Wi-Fi、切换飞行模式后最多 60 秒内生效，
不再像 `LazyLock` 那样把启动瞬间的结论锁定到进程结束。

### 3.3 关联流程与时序

```mermaid
sequenceDiagram
    participant P as 手机 (GO)
    participant L as WLAN 会话
    participant W as xiaomi_interconnect (Windows)
    participant H as wlanapi
    P->>L: frame_type=1 ServerQuery (has_upgrade)
    W->>P: frame_type=2 Client 能力 (can_be_client=true)
    P->>W: LogiConnServerAvailableFrame (ssid/pwd/kcp_server)
    W->>H: WlanSetProfile(WLAN_PROFILE_USER) + WlanConnect
    H-->>P: 关联 DIRECT-xx
    H-->>W: CURRENT_CONNECTION = connected + DHCP 192.168.49.x
    W->>P: P2P KCP 192.168.49.1:port + PhysConn + ClientIntroduction
    P->>W: ClientIntroductionAck
    W->>P: ResponseOfPeerPort (MiShare socket channel)
    Note over P,W: 文件走 P2P，不再等 15 s
```

时间预算（**整体硬上限 12 秒**，各阶段只使用剩余时间）：

| 阶段 | 上限 | 典型 |
|---|---|---|
| 扫描（仅诊断） | 2 s | 0.7 s |
| `WlanSetProfile` + 关联（WPA2PSK/AES） | 6 s | 1.5–3 s |
| 关联重试（WPAPSK/TKIP） | 剩余时间 | — |
| 等 DHCP 地址（仅认 P2P 网段：默认 `192.168.49.0/24`，或手机在 `kcp_server`/`local_ip` 里声明的那个 /24） | 6 s（受总预算约束） | 0.5–1.5 s |

为什么是 12 秒：手机在 WLAN 上只等约 15 秒就放弃 P2P 回落，而 `WlanConnect` 已经把
单网卡从原 AP 摘下来；超过 15 秒的失败等于“既没连上 P2P、也回不到 WLAN”。

失败必须分级写 `reason`：`ScanMiss` / `AuthFailed`（扫描见过 SSID 但关联没完成）/
`ConnectTimeout`（观测到 associating/authenticating 但超时）/ `NoDhcpLease`
（关联成功却没拿到 P2P 网段地址）。口令不为空时先试 `WPA2PSK/AES`，还有预算再试
`WPAPSK/TKIP`（`auth_type` 目前代码未解释，见 §7）。

### 3.4 断网与恢复

- 加入 P2P 会让选中的无线网卡离开当前 WLAN；若存在空闲无线网卡，`pick_interface` 优先选择它，主网卡可保持连接。
- `Auto`（默认）：对端在同一局域网时不声明 medium 32；对端不在同一局域网时才声明并尝试升级。Windows 的成功加入路径尚未验证，不应据此承诺离网快速传输。
- `MISHARE_P2P=always`：后端探测 ready 时即使同 LAN 也声明/接受升级；Windows 真机成功路径待验证，尝试时可能切断当前 WLAN。
- `MISHARE_P2P=never`：不声明或接受 P2P；若手机仍按缓存询问，日志显示约 9–15 s 后才回落，见上表。
- `Drop`：写过 profile 就删除；只有确认网卡仍连本次目标 SSID 才调用 `WlanDisconnect`，之后关闭句柄。临时 profile 名唯一，不覆盖用户配置。
- **同一时刻只允许一条 P2P 关联**（`P2pSessionToken`，进程内互斥）：Windows 使用唯一 profile 避免覆盖用户/其它会话配置；单网卡仍不能同时加入两条 P2P 组。拿不到 token 的请求直接降级。
- worker 在独立线程里持有 guard，guard 生命周期 = worker 生命周期（与 Linux 一致）。
- 同一 `logi_conn_id` 只尝试一次，失败直接回 WLAN，不进重试环（避免反复断网）。
- P2P KCP 会话按**空闲**保活：10 秒无帧才收尾，整条会话上限 30 分钟。固定期限会在大文件传输中途断开网卡。

### 3.5 MAC 与频率

| 数据 | Windows 实现（零位置权限） |
|---|---|
| Wi-Fi MAC | 通过 `GetAdaptersAddresses(AF_UNSPEC, GAA_FLAG_SKIP_ANYCAST \| GAA_FLAG_SKIP_MULTICAST, …)` 读取目标无线网卡（`IF_TYPE_IEEE80211`）的 `PhysicalAddress`，以大写十六进制表示，各字节用冒号分隔。读取地址不需要查询 BSS 列表。 |
| SSID | 统一通过 WinRT `ConnectionProfile::GetConnectedSsid()` 读取（不调用 `wlan_intf_opcode_current_connection`），跨身份共享 `SsidCache`。 |
| 频率 | 优先通过免位置权限的 `WlanQueryInterface(..., wlan_intf_opcode_realtime_connection_quality, ...)` 读取当前链路频率，不可用时回退至 `wlan_intf_opcode_channel_number` 换算中心频率（MHz）；不再调用 `WlanGetNetworkBssList`。无法确认时用 `0` 表示未知。 |
| 蓝牙 MAC | `BluetoothAdapter::GetDefaultAsync()?.BluetoothAddress()`（`Devices_Bluetooth` 特性已有，`winrt_adapter.rs` 已在用）→ `u64` 转 `AA:BB:CC:DD:EE:FF` |

入组前，驱动在同一次 WLAN 接口枚举中选择候选网卡并观察主网连接态。多网卡时优先用空闲网卡入组。`WifiInterfaceInfo` 的 MAC 与频率始终绑定候选接口，候选接口空闲时频率为 `0`，不借用另一张已连接网卡的频率。主网频率由独立的主网快照供网络保护和信道规划使用，详见[无线网卡诊断](modules/14_logging_and_diagnostics.md#并发能力画像诊断视图)。

入组后，`ClientIntroduction` 握手使用实际入组接口 GUID 对应的 MAC。频率优先采用手机在 `WifiP2pConfig.channel` 中明确指定的中心频率或可识别的信道号。该字段缺失或无法识别时，只使用实际入组接口的实测频率，不能借用另一张网卡的主网频率。

### 3.6 依赖

`Cargo.toml` 的 windows 依赖新增五个特性（已对 `windows-0.62.2` 源码核对，且已编译通过）：

```toml
"Win32_NetworkManagement_WiFi",      # WlanOpenHandle / WlanSetProfile / WlanConnect / WlanQueryInterface
"Win32_NetworkManagement_IpHelper",  # GetAdaptersAddresses / IF_TYPE_IEEE80211 / PhysicalAddress
"Win32_NetworkManagement_Ndis",      # WLAN_CONNECTION_PARAMETERS 的 Default 实现依赖它
"Win32_Networking_WinSock",          # IP_ADAPTER_ADDRESSES_LH / SOCKADDR_IN / AF_INET
"Devices_WiFiDirect",                # 仅用于诊断探针（后台线程）
```

命名细节（都在 `windows::Win32::NetworkManagement` 下）：

- 接口枚举：`WlanEnumInterfaces` → `WLAN_INTERFACE_INFO_LIST`，状态判 `wlan_interface_state_connected`。
- 频率与连接事件：使用免位置权限的 `WlanRegisterNotification(WLAN_NOTIFICATION_SOURCE_ACM)`、`wlan_intf_opcode_realtime_connection_quality`（回退 `wlan_intf_opcode_channel_number`）及 `GetConnectedSsid()`；禁止调用 `wlan_intf_opcode_current_connection`、`WlanScan`、`WlanGetAvailableNetworkList`、`WlanGetNetworkBssList`（由 `scripts/check_arch.sh` 静态门禁阻断）。
- `IF_TYPE_IEEE80211 = 71` 在 `IpHelper` 模块里，不在 `Ndis`。
- 结构体字段是 camelCase（`wlanConnectionMode` / `strProfile` / `dot11BssType` / `dwFlags`）。

### 3.7 声明一致性

- `p2p_advertise_medium()`：`probe().is_ready() && preference != Never && !lan_peer_visible()`。
  `lan_peer_visible()` 由 mDNS、BLE 下发的同网段 KCP 端点与已认证 KCP 路由刷新（2 分钟窗口）；
  一旦声明，手机必定先问一次 P2P，而不是直接走 WLAN。
- 修 `identity.rs` 与 `runtime/sync/mod.rs` 里的 `for medium in [256, 128, 32, 16384, 2]`
  → 由 `advertised_medium_types()` 派生，避免“medium_types 没声明 32、online_codes 却
  在说 32 在线”的矛盾。

### 3.8 诊断界面接入

诊断页是这类“平台能力 + 运行时状态”的唯一可见入口（现有的 BLE 卡片就是先例：状态
数据化、视图只读 snapshot、不碰 `Transport` 句柄）。Wi-Fi Direct 按同一套做。

#### 3.8.1 snapshot 结构

`service.snapshot` 与 `ble` 同级新增 `p2p`（`src/runtime/control_plane.rs`）：

```json
"p2p": {
  "state": "ready",                       // ready | unsupported | failed | unknown
  "reason": "",                           // unsupported/failed 时的中文原因
  "backend": "wlanapi",                   // wlanapi | nmcli | "-"
  "interface": "WLAN",                    // 网卡友好名
  "interface_guid": "4563c7c1-…",         // 排障用
  "advertised_medium": true,              // 本次同步帧是否声明 medium 32
  "preference": "auto",                   // auto | always | never（MISHARE_P2P）
  "wifi_mac": "AA:BB:CC:DD:EE:FF",
  "wifi_frequency": 5745,
  "winrt_p2p": false,                     // 反映 host_autonomous_go 能力（不启动后台 FindAllAsyncAqsFilter）
  "joins": 3,                             // 成功 + 失败
  "failures": 1,
  "last_join": {
    "ssid": "DIRECT-xx-AndroidShare_1234",
    "result": "ok",                       // ok|scan_miss|auth_failed|connect_timeout|no_dhcp_lease|aborted
    "elapsed_ms": 2340,
    "error": "",
    "at_ms": 1762400000000
  }
}
```

| 字段 | 来源 | 缺失/为空时 |
|---|---|---|
| `state` / `reason` | `P2pStatus` 探针缓存（`LazyLock`） | `unknown` |
| `backend` | 探针命中的后端常量 | `-` |
| `interface` / `interface_guid` | `WlanEnumInterfaces`（Linux 侧填网卡名） | `-` |
| `advertised_medium` | `p2p_advertise_medium()`，与介质声明同源，避免“显示支持但没声明” | `false` |
| `preference` | `p2p_preference()` | `auto` |
| `wifi_mac` / `wifi_frequency` | `local_wifi_mac_and_freq()` | `""` / `0`（Windows 无法确认时；Linux 仍回退 `2437`） |
| `joins` / `failures` | 进程内计数（`AtomicU64`） | `0` |
| `last_join` | 最近一次 `connect_to_phone_p2p_group` 的结果 | `null` |

#### 3.8.2 运行时记录

`src/platform/wifi_p2p/mod.rs` 维护运行记录（进程内、`LazyLock<Mutex<…>>`，不落盘）：

```rust
pub struct P2pJoinRecord {
    pub ssid: String,
    pub result: P2pJoinResult,   // Ok / ScanMiss / AuthFailed / ConnectTimeout / NoDhcpLease / Aborted
    pub elapsed_ms: u64,
    pub error: String,
    pub at_ms: u64,
}
```

写入点（三个，与 Linux 的退出路径一一对应）：

| 时机 | 写入 |
|---|---|
| `connect_to_phone_p2p_group` 入口 | `started = Instant::now()`，SSID 记入 pending |
| 关联 + 拿到地址成功 | `result=Ok`，`elapsed_ms` |
| 任一 `bail!` / 超时分支 | 对应 `result` + `error`（原始 Windows 错误码一并写进 `error`） |

`joins` / `failures` 是 `AtomicU64`，探针失败不计入。

#### 3.8.3 视图模型（`src/application_api/models/diagnostics.rs`）

照 `BleView` 的形状写 `P2pView`：

```rust
pub struct P2pView {
    pub state: String,
    pub reason: String,
    pub backend: String,
    pub interface: String,
    pub advertised_medium: bool,
    pub preference: String,
    pub wifi_mac: String,
    pub wifi_frequency: u32,
    pub winrt_p2p: bool,
    pub joins: u64,
    pub failures: u64,
    pub last_join: Option<P2pJoinView>,   // ssid / result / elapsed_ms / error
}
```

三个方法：

- `from_snapshot(&Value)`：缺 `p2p` 整段时退化为 `state="unknown"`，其余保持默认——
  老快照不能 panic，也不能显示成“不支持”。
- `state_label() -> &str`：`ready → 可用`、`unsupported → 平台/硬件不支持`、
  `failed → 探测失败`、`unknown → 未探测`。
- `diagnostic_line() -> String`：见 §3.8.5。

#### 3.8.4 界面布局（`src/gpui_app/views/control_center/diagnostics.rs`）

位置：**蓝牙卡片与「已发现的 BLE 设备」卡片之间**，新增一张 `ui_grouped_card`，标题
`Wi-Fi Direct (P2P)`，副标题 `手机建组、本机以 Wi-Fi 客户端加入`。行用现有的
`row(title_color, divider, label, value, value_color, last)`，不新增任何组件。

| # | 行标签 | 显示规则 | 颜色 |
|---|---|---|---|
| 1 | 状态 | `可用` / `平台/硬件不支持` / `探测失败` / `未探测` | 可用绿 `0x34C759`；其余灰 `0x8E8E93`；`探测失败` 用 `palette.danger`（与 `ui_danger_pill` 同源，不写死色值） |
| 2 | 原因 | `reason`，空则 `—` | 灰 |
| 3 | 后端 | `wlanapi (Windows)` / `nmcli (NetworkManager)` / `—` | 灰 |
| 4 | 网卡 | `interface`，空则 `—` | 灰 |
| 5 | 本机 Wi-Fi 地址 | `wifi_mac`，空则 `—` | 灰 |
| 6 | 当前信道 | `5 GHz · 149 · 5745 MHz`；未知时 `—` | 灰 |
| 7 | 声明 P2P 介质 | 是 / 否（附原因：`策略 MISHARE_P2P=never` 或 `平台不支持`） | 是绿 / 否灰 |
| 8 | 介质优先级 | `自动（同网不升级）` / `始终` / `从不` | 灰 |
| 9 | 上次加入 | `DIRECT-xx-… · 成功 · 2.3 s` / `… · 失败（密钥错误）· 5.9 s` / `未发生` | 成功绿 / 失败红 / 未发生灰 |
| 10 | 加入统计 | `尝试 3 / 失败 1` | 灰 |
| 11 | 最近错误 | `error`，空则 `—` | 灰，`last=true` |

细节：

- **不可用态**：`state != ready` 时第 4–6、9–11 行仍显示但值为 `—`，第 2 行给出原因；
  不要隐藏行（否则高度跳动，且用户不知道自己缺什么）。
- **截断**：SSID 与错误文本按字符数截断（SSID 24、错误 60），完整值进 `复制诊断`。
- **不新增按钮**：蓝牙卡片头上的 `复制诊断` 复用，复制内容改为合并串（§3.8.5）。
- **刷新**：沿用看板现有快照轮询；P2P 段不额外触发探测（探测走 60 秒 TTL 缓存，
  只有 `WlanConnect` 之后的计数会变）。

#### 3.8.5 `复制诊断` 输出格式

单行、空格分隔、缺值 `-`；含空格的取值加双引号（与现有 `ble.*` 同一风格，便于贴 issue）：

```text
version=0.1.10 build=… platform=windows service_running=true
ble.state=running ble.reason=- ble.adapter=Intel … ble.mtu_hint=Some(247) …
p2p.state=ready p2p.backend=wlanapi p2p.interface="Intel(R) Wi-Fi 6 AX201 160MHz"
p2p.advertised_medium=true p2p.preference=auto p2p.wifi_mac=AA:BB:CC:DD:EE:FF
p2p.freq=5745 p2p.winrt_p2p=true p2p.joins=0 p2p.failures=0 p2p.last_join=-
p2p.last_ssid="-" p2p.error="-"
```

`p2p.freq` 读不到时输出 `-`（不是 `0`）。实现上把 `P2pView::diagnostic_line()` 拼在
`BleView::diagnostic_line()` 之后，用 `\n` 分隔（`diag_line` 变量名不变）。

#### 3.8.6 相关实现模块映射

| 文件 | 职责 |
|---|---|
| `src/platform/wifi_p2p/mod.rs` | `P2pJoinRecord` / `P2pJoinResult`、计数与接入接口 |
| `src/platform/wifi_p2p/windows.rs` | Windows `wlanapi` 探测、临时 profile 关联、DHCP 网段等待与 `P2pWlanGuard` 清理 |
| `src/continuity/transport/p2p/` | P2P 介质升级协商、KCP 会话、业务通道交接 |
| `src/runtime/control_plane/` | `service.snapshot` 输出 `p2p` 诊断段 |
| `src/application_api/models/diagnostics.rs` | `P2pView` / `P2pJoinView` 快照解析与诊断行格式化 |
| `src/gpui_app/views/control_center/diagnostics.rs` | 设置中心「诊断」页 P2P 状态卡片与一键复制诊断 |
#### 3.8.7 验收

1. 无无线网卡的机器：诊断页「Wi-Fi Direct (P2P)」状态行=`平台/硬件不支持` + 原因，
   同时同步帧 `medium_types` 不含 32（两处一致）。
2. `MISHARE_P2P=always` 启动：介质优先级行=`始终`，声明行=`是`。
3. 完成一次 P2P 传输后：上次加入=`DIRECT-xx-… · 成功 · N.N s`，统计 `成功 1 / 失败 0`。
4. 注入错误口令：上次加入=`… · 失败（密钥错误）· <6 s`，最近错误含 `WLAN reason` 码。
5. `复制诊断` 含完整 `p2p.*` 段，可直接据此判断后端与上次失败原因。

**实现备注（2026-11-06 实测）**：本机（Intel AX201）诊断页显示

| 行 | 实测值 |
| --- | --- |
| 状态 | 可用（绿） |
| 后端 | wlanapi (Windows) |
| 网卡 | Intel(R) Wi-Fi 6 AX201 160MHz |
| 本机 Wi-Fi 地址 | AA:BB:CC:DD:EE:FF |
| 当前信道 | 5 GHz · 149 · 5745 MHz |
| 声明 P2P 介质 | 是（绿） |
| 介质优先级 | 自动（同网不升级） |
| 上次加入 / 加入统计 | 未发生 / 尝试 0 / 失败 0 |

`p2p_supported()` 由探测结果驱动后，`local_wifi_mac_and_freq()` 与
`local_bluetooth_mac()` 在 Windows 上不再返回空串，同步帧里的 `wifi_mac` /
`br_mac` 因此有值。

## 4. 真机入组验证步骤與日志判据

### 4.1 手工 `netsh` 入组验证（排除代码干扰）

在手机发起“发送到电脑”并建立 GO 热点时，可在 PC 上手工执行验证无线驱动与手机 GO 的兼容性：

```powershell
netsh wlan show networks mode=bssid | Select-String "SSID|DIRECT"
# 将手机下发的 SSID/口令写入 p2p.xml（格式见 §2.1），然后：
netsh wlan add profile filename="p2p.xml" user=current
netsh wlan connect name="xiaomi-p2p-gc-1234-0"
ipconfig                                   # 期望分配 192.168.49.x
ping 192.168.49.1
```

判据：`ping` 通 → 记录为首个成功 GO 入组，再验证 DHCP 与 P2P KCP；SSID 不可见或关联被拒 → 记录失败类型，保持该路径未验证，不宣称离网 P2P 可用。验证前不要把 `MISHARE_P2P=always` 当作生产保证。

### 4.2 客户端端到端日志判据

- `Connected Windows PC to phone's Wi-Fi Direct P2P Group Owner ssid=… ip=192.168.49.x`
- `Sent P2P ClientIntroduction on upgraded KCP session`
- `Sent MiShare ResponseOfPeerPort over P2P KCP session`
- 手机侧不再出现 `Disconnect status=15006`，`ServerQuery` 后 ≤ 3 s 进入传输
## 5. 测试矩阵

| 场景 | 期望 |
|---|---|
| Win 11 + 手机同一 WLAN（`MISHARE_P2P=auto`） | 新鲜设备信息不声明 medium 32，走 WLAN；缓存旧能力可能仍触发 P2P 请求，需记录 |
| 手机关 Wi-Fi，只用 BLE/蜂窝（`auto`） | 目标：升级成功并走 P2P KCP；Windows GO 成功路径待验证 |
| `MISHARE_P2P=always` | 即使同 LAN 也尝试升级；Windows GO 成功路径目前待真机验证 |
| 口令错误 | `last_join.result=auth_failed`，≤ 6 s 内明确失败并回退 |
| 传输中拔网卡 / 关 Wi-Fi | worker 报错退出，guard 不 panic，DL 不残留 `xiaomi-p2p-gc-<pid>-<serial>` profile |
| 无 WLAN 网卡 / 飞行模式 | `p2p.state=unsupported`，`medium_types` 不含 32 |
| 5 GHz 通道（channel ≥ 36） | 关联成功，`wifi_frequency` 正确 |
| 传输中 PC 休眠 | 传输失败但进程存活（不新增行为，仅回归） |
| 诊断页（无 P2P 后端时） | 「Wi-Fi Direct (P2P)」卡片显示 `平台/硬件不支持` + 原因，其余行 `—` |
| 诊断页（一次成功传输后） | 上次加入=`SSID · 成功 · N.N s`，统计 `成功 1 / 失败 0` |
| 诊断页（错误口令后） | 上次加入=`… · 失败（密钥错误）· <6 s`，最近错误含 reason 码 |
| `复制诊断` | 输出含 `ble.*` 与 `p2p.*` 两段，缺值 `-` |

**已在真机（本机 AX201）验证的部分**：`probe()` 返回 `ready`；目标 SSID 不存在时
`join()` 在 **12.04 s** 内失败（`ConnectTimeout`），诊断记录写入 `last_join`、计数 +1，
且 `netsh wlan show profiles` 里没有本进程前缀 `xiaomi-p2p-gc-<pid>-` 的残留，退出后 WLAN 自动回到原 SSID。
该场景固化为手动回归：

```text
cargo run --manifest-path interconnect-sdk/Cargo.toml -p interconnect-driver-windows --example p2p_join_probe
```

（手动示例：会临时写入并清理本机 WLAN profile 存储。）

## 6. 风险与回退

| 风险 | 影响 | 缓解 |
|---|---|---|
| Windows 拒绝关联 P2P BSS（驱动/策略过滤） | 整条路线不可用 | Phase 0 决策门先验证；`MISHARE_P2P=never` 一键关闭 |
| 关联后断 LAN，失败无法回连 | 单次传输失败 | 12 s 上限 + guard 恢复 + 单次尝试不重试 |
| GO 不跑 DHCP | 拿不到地址 | `NoDhcpLease` 明确失败；如后续需要，再加可选 `netsh` 静态 IP（需提权，默认不做） |
| 5 GHz / DFS 通道驱动不支持 | 关联超时 | 按 `band_type/channel` 记录并提示；必要时手机侧固定 2.4 GHz |
| VPN / 虚拟网卡干扰选接口 | 选错适配器 | 排除描述含 `Wi-Fi Direct`、`Hyper-V`、`TAP` 的接口 |
| P2P 吞吐不如预期 | 体验下降 | 保留 `Auto`：同 LAN 不升级 |

## 7. 待真机确认

1. `WifiP2pConfig.auth_type` 的取值含义（代码目前忽略）。默认按 `WPA2PSK/AES`，失败用
   `WPAPSK/TKIP` 重试一次；把实测值记进本文件。
2. 小米 GO 是否真跑 DHCP（Android 原生有，定制可能关掉）。地址只认 P2P 网段：
   默认 `192.168.49.0/24`，同时接受 `kcp_server.ip_addr` / `local_ip` 声明的那个 /24。
   若 GO 换网段，改的是 `declared_subnet()` 的来源，不是硬编码常量。
3. P2P 通道的 KCP 端口是否随会话变化（当前按 `kcp_server.port` 直连）。
4. Phase 0 若失败：15 s 的成因就只剩手机侧策略，此时正解是继续调 decline 帧
   （待试：`server_query=None` 的空 `frame_type=2`；`frame_type=2` + `server_available`
   声明 `medium_type=256`；直接回 `LogiConnResponseFrame{status≠0}`），而不是本项目范围。

