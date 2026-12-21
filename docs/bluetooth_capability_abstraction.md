# 蓝牙能力抽象与平台适配设计（提案）

> 文档状态：**Windows 侧已实现，P1 收口仍未做**。`BleStatus` / `BleCapabilities`
> （`src/bluetooth/capabilities.rs`）与 WinRT 的 adapter / GATT 客户端 / GATT 服务端
> （`src/bluetooth/winrt_adapter.rs`、`gatt_client/winrt_backend.rs`、`gatt_server_winrt.rs`）
> 均已落地，`start_ble_discovery` 在 Windows 上会真正启动扫描、广播与服务端，
> 状态进入 `service.snapshot` 的 `ble` / `ble_adapter_info` 与设置弹窗的「诊断」标签页。
> 仍是提案的部分：`BleLink` 角色化 trait、四个入口收敛、移除 `ble_adapter` 字段。
> 适用范围：`src/bluetooth/`（传输底座）、`src/runtime/sync/`（BLE 调度）与其调用方。
> 不在范围：协议帧编解码、D2D 加密、业务路由策略（这些已在模块文档中定稿）。

---

## 1. 为什么需要重新设计

当前 BLE 子系统不是「按能力建模」，而是「按 BlueZ 的会话模型建模 + 在 Windows 上打桩」。三个后果：

1. **Windows 上整条通路曾经不可达（2026-11 已修复）**。修复前唯一入口
   `start_ble_discovery()`（`src/runtime/sync/mod.rs`）第一句就是 `BluezController::new().await`，
   非 Linux 实现直接 `bail!`，函数随即返回，扫描器/广播器/GATT 服务端一次都不会启动。
   现在 Windows 的 `BluezController` 由 WinRT 实现（`src/bluetooth/winrt_adapter.rs`），
   启动路径会真正创建 GATT 服务端、广播器与扫描器，并把结果写入 `BleStatus`；
   真机日志为 `BLE runtime started capabilities=BleCapabilities { observe: true, connect: true,
   serve: true, advertise_manufacturer: true, advertise_connectable: true, … }`。
2. **状态不可观测**。`Transport` 里 BLE 状态散成 10 个字段
   （`src/runtime/sync/mod.rs:24-38`：`ble_scanner`、`ble_advertiser`、`ble_adapter`、
   `ble_adv_update_tx`、`ble_gatt_server`、`ble_authenticated_devices`、
   `ble_device_addresses`、`ble_learned_d2d`、`ble_running`、`ble_clipboard_ready`），
   共 7 处 `ble_adapter.lock()` 分布在 5 个文件。`Option<Arc<Adapter>>` 只有一个 bit，
   「没有适配器 / 硬件不支持外设角色 / 用户关了蓝牙 / 启动失败」在运行时无法区分，
   快照与 UI 也就无法解释「为什么没有 BLE」。
3. **失败被静默吞掉、能力探测形同虚设**：

| 位置 | 现有写法 | 问题 |
| --- | --- | --- |
| `ble_inbound.rs`（原 `:49`） | `let _ = controller.ensure_powered().await;` | 上电失败继续往下走 → **已修复**（`warn!` + 状态记录） |
| `ble_inbound.rs`（原 `:50`） | `controller.register_agent().await.ok()` | 配对代理注册失败被丢弃 → **已删除**（配对不由本进程管理，见 §6 第 6 条） |
| `ble_inbound.rs`（原 `:62`） | `if let Ok(gatt_srv) = GattServer::start(..)` | 无 `else`，失败无日志、无状态 → **已修复**（`serve_started` + `warn!`） |
| `ble_inbound.rs`（原 `:84`） | `if let Ok(adv) = BleAdvertiser::start(..)` | 同上 → **已修复**（`advertise_started` + `warn!`） |
| `ble_inbound.rs`（原 `:78`） | `uid_hash.unwrap_or([0xa8, 0x6e])` | 账号哈希未知时广播一个**假**哈希 → **已修复**（未知时跳过 `0xFCC0` 账号哈希，引导完成后由 `account.rs` 主动刷新广播） |
| `bluez_adapter.rs` | `supports_le_advertising()` | 全仓库无调用点 → **已修复**（结果进入 `advertise_manufacturer`） |

历史上有过一份「`traits.rs` + `backend/{linux,windows,stub}`」的目录蓝图，从未实施，已从
`docs/` 移出归档。本设计**不沿用**那种「把 BlueZ 的类型换个名字分目录」的做法，而是从
「运行时到底需要什么能力」出发。

> **进展**：上表第 2 条已部分改善——`BleStatus`/`BleCapabilities` 已落地并在
> `service.snapshot` 的 `ble` / `ble_adapter_info` 可读，设置弹窗新增「诊断」标签页；
> 但 `ble_adapter: Option<Arc<Adapter>>` 仍与 `BleStatus` 并存，7 处 `lock()` 尚未收敛（见 §7 的
> P0'' 与 P1）。Windows 的脚本角色已全部落地，见 §7.1。

### 1.1 实测能力边界：请求上下文决定能否拉取（2026-11）

能力探测只能回答「本机能不能做 central/peripheral/advertising」，**不能**替代具体机型与请求路径的业务验证。当前证据（Windows + WinRT，K60 Pro，手机 Wi-Fi 关闭）：

| 事实 | 证据 |
| --- | --- |
| 短文本走 BLE 可用 | 广播 A2 解密成功，日志 `Decrypted and extracted inline clipboard text from BLE advertisement!` |
| 广播触发的长文本可走 BLE GATT | 将广播携带的 `sequence_id` / `item_id` / MIME 直接用于 `RequestTextContent`；PC 收到 161 字节，日志 `Successfully fetched and decrypted long text via GATT! text_len=161` |
| 没有广播条目上下文的兜底查询可能为空 | 旧路径用 `sequence_id = 0` 请求 `RequestThumbnailInfo` / `RequestTextContent` 曾返回 `status = 1` 或无正文；这不代表按真实广播条目发起的请求不可用 |
| 长文本走 WLAN 可用 | `MessageCenter` 发布 → 反向通道取正文，日志 `小米长文本剪贴板已通过通道拉取完成 bytes=801` |

结论：`BleCapabilities::connect/serve` 为真只代表链路层能力就绪；**请求必须带上广播中的条目元数据**。因此：

- 广播触发的拉取用 `sequence_id` / `item_id` / MIME 直接发送 `RequestTextContent`；不要先用 `sequence_id = 0` 的 thumbnail 查询替代该请求；
- 两次拉取仍无正文时记录为数据状态（`ble_long_text_refusals` 诊断计数），不能据此判定本机 BLE 能力不支持，也不能断言手机对 BLE 长文本一律拒绝；
- 同一设备的广告拉取采用单飞和有限退避；空响应不得永久封禁可回绕的序列号；
- WLAN 刚投递过某个条目不等于下一条 BLE 公告已投递，不能仅按设备和时间抑制 BLE；
- Windows 扫描同一广播包含厂商数据和 `0xFCC0` 服务数据时，优先解析服务数据，避免漏掉 A2 载荷。

---

## 2. 设计原则

1. **能力是数据,不是 trait 里的 `bail!`**。平台没有某项能力是正常状态，不是错误；
   调用方应看到「该角色不可用」，而不是收到一个需要特殊处理的 `Err`。
2. **角色拆分**。扫描、连接（central）、服务端（peripheral）、广播是四个独立能力。
   Windows 常见「有 central、无 peripheral」；Linux 也可能「能广播，但不能同时发自定义厂商数据又可连接」。
   不能用单一的 `has_adapter: bool` 代表全部。
3. **状态必须可观测**。启动结果、失败原因、当前能力集合要进服务快照，UI 才能说清话。
4. **连接与地址归 link 层**。notify 订阅、MTU、连接保活、RPA 轮换后的重扫策略都收进链路对象，
   上层只认 `PeerId`，不再各自 `lock()` 查地址表。
5. **平台差异用实现隐藏,不用调用点分支**。`#[cfg]` 只出现在工厂函数里。

---

## 3. 目标结构（提案）

### 3.1 状态与能力

```rust
/// 启动结果。Unsupported 与 Failed 必须分开：前者是平台/硬件事实，后者是运行期故障。
pub enum BleStatus {
    Unsupported(&'static str),   // 无适配器 / 无外设角色 / 无扩展广播 …
    Disabled,                    // 有硬件，用户关闭了蓝牙
    PermissionDenied,            // 权限/配对授权被拒
    Running { capabilities: BleCapabilities, since: Instant },
    Failed(String),
}

pub struct BleCapabilities {
    pub observe: bool,              // 扫描 0x038F 厂商数据
    pub connect: bool,              // GATT central
    pub serve: bool,                // GATT peripheral（手机写 PC）
    pub advertise_manufacturer: bool, // 自定义厂商数据广播
    pub advertise_connectable: bool,  // 可连接广播
    pub extended_advertising: bool,   // 扩展广播（>31 字节 / 长厂商数据）
    pub mtu_hint: u16,
}
```

### 3.2 角色接口

```rust
pub trait BleObserver {
    /// 返回的句柄 drop 即停止扫描。
    async fn watch(&self, sink: AdvSink) -> Result<BleWatch>;
}

pub trait BleCentral {
    /// 没有可用链路时返回 Ok(None)（对端不可达 / 该平台无 central），只有真实故障才 Err。
    async fn link(&self, peer: &PeerId) -> Result<Option<BleLink>>;
}

pub trait BlePeripheral {
    async fn serve(&self, service: XiaomiGattService) -> Result<Option<BleServer>>;
    async fn advertise(&self, payload: AdvPayload) -> Result<Option<BleAdvert>>;
}

/// 一条已建立的 GATT 链路：把 notify 订阅、MTU、保活、分片收进对象内。
pub struct BleLink { /* 平台句柄 */ }

impl BleLink {
    pub fn mtu(&self) -> u16;
    pub async fn write(&self, data: &[u8], ack: AckMode) -> Result<()>;
    pub fn notifications(&mut self) -> &mut NotifyStream; // ValueChanged / 特征通知
}
```

### 3.3 上层调用面收敛

目标：runtime 侧只保留 4 个入口，替代现在 9 个字段 + 7 处 `lock()`

| 入口 | 用途 | 现在的等价物 |
| --- | --- | --- |
| `ble.status()` | 快照/UI 展示能力与原因 | 无（只有 `Option<Arc<Adapter>>`） |
| `ble.observe()` | 启动/停止广播观测 | `start_ble_discovery()` 内联 |
| `ble.link(peer)` | 取一条到对端的 GATT 链路 | `ble_device_addresses` + `GattClient::connect` |
| `ble.peripheral()` | 起停服务端与广播 | `ble_gatt_server` / `ble_advertiser` / `ble_adv_update_tx` |

---

## 4. 平台映射

| 角色 | Linux（`bluer`，现状） | Windows（WinRT） | 备注 |
| --- | --- | --- | --- |
| 观察 | `DiscoveryFilter` + `AdapterEvent` | `BluetoothLEAdvertisementWatcher`（**已实现**，`ble_scanner.rs`：厂商数据 0x038F + 服务数据 0xFCC0 + 扩展广播） | 0x038F 过滤与 `XiaomiBleAdvertisement::parse` 复用 |
| Central | `gatt::remote` | `BluetoothLEDevice` + `GattSession`（**已实现**，`gatt_client/winrt_backend.rs`） | 保存 notify 特征、`MaintainConnection`、按 `MaxPduSize` 分片均已补齐 |
| Peripheral | `gatt::local::Application` | `GattServiceProvider`（**已实现**，`gatt_server_winrt.rs`） | 0xFCC0 / 0xFDAA / MiShare 三组服务 + 可连接广播，写入走 deferral |
| 广播 | `adv::Advertisement` | `BluetoothLEAdvertisementPublisher`（**已实现**，`ble_advertiser.rs`） | 与 GATT 可连接广播并存（同一射频能否同时可见待真机确认） |
| 上电/授权 | BlueZ `Adapter::set_powered` | `Radio` 只读检查 | Windows **不能静默上电**，只能检查并提示；配对不由本进程参与 |

---

## 5. 降级与错误语义

| 场景 | 旧行为 | 新行为 |
| --- | --- | --- |
| 平台无 BLE | 入口 `bail!` → 整段跳过，日志一行 | `BleStatus::Unsupported(..)`，业务侧看到 `link() == None` |
| 有 BLE 但无外设角色 | 静默失败 | `capabilities.serve == false`，UI 可解释「本机不能接收 BLE 写入」 |
| 长文本拉取平台不支持 | `bail!("Long text over BLE GATT …")`（`gatt_client/mod.rs:818` 等） | `Ok(None)`，调用方按「走 LAN」处理，不记为错误 |
| 广播启动失败 | `if let Ok(..)` 无 else | `BleStatus::Failed(..)` + `warn!` 带原因 |
| 账号哈希未知 | 广播假哈希 `[0xa8, 0x6e]` | 不广播（或广播不可被同账号匹配的形态），并记录原因 |

原则：**「不支持」走 `None`/状态，「故障」走 `Err`**。业务代码只对后者做错误处理。

---

## 6. 需要真机验证的开放问题

1. **外设角色**：`BluetoothAdapter.IsPeripheralRoleSupported` 为 false 时，GATT 服务端无解（硬件/驱动限制）。
2. **厂商数据 + 可连接**：`BluetoothLEAdvertisementPublisher` 能发 0x038F 但不负责可连接；
   `GattServiceProvider` 可连接但广告只带服务 UUID。小米广播要求二者同时成立，
   需要交错启动两个广播器，且 legacy 31 字节可能装不下——必须真机验证手机能否按 0x038F 发现我们。
3. **扩展广播**：0xFCC0 服务数据（A2 剪贴板载荷）约 46 字节起，legacy 31 字节放不下。
   现状：Windows 在 `IsExtendedAdvertisingSupported` 时把 0xFCC0 服务数据 + 0x038F 厂商数据一起发，
   并 `SetUseExtendedAdvertisement(true)`；启动失败则回退“只发厂商数据”的 legacy 广播。
   Linux 先尝试长广播，BlueZ 拒绝就回退 legacy；扩展广播能力由**实际注册结果**写入
   `extended_advertisement_supported_runtime()`，诊断页据此显示（不再恒为 false）。
   仍未验证：手机是否真的能从扩展广播里读到我们的 A2 载荷（回退后走 GATT 拉取）。
4. **MTU**：Windows 侧 MTU 由栈协商，长文本/互传吞吐需实测；`mtu_hint` 只作展示，不能当作可设置值。
5. **RPA 轮换**：BlueZ 的「兄弟地址兜底」（`adapter.device_addresses()` / `alias()`）无 WinRT 等价物。
   已按「广播观测缓存 + 失败后 `winrt::forget_device` 重开句柄」实现（`gatt_client/winrt_backend.rs`）；
   RPA 变化后是否断链仍未在真机上验证。
6. **配对/加密要求**：本进程**不做蓝牙配对**，也不注册配对代理。
   依据是应用层认证（`logi_conn` + `SameAccount` + D2D）与链路加密无关：
   2026-11-06 的 Windows 真机日志显示一次完整 GATT 拉取
   （`max_write=514` → Quick-Connect SyncInfo → `SameAccount handshake complete!` →
   `Channel/Proxy opened by phone!` → `Received phone TrustedDeviceInfoFrame reply … Xiaomi 15S Pro`），
   系统「已配对设备」里并没有这台手机。
   - 我们自己的 GATT 服务端不设保护等级（默认 `Plain`），不会强制手机配对。
   - 历史实现（Linux BlueZ agent 自动确认、Windows 的 `CustomPairing` / `PairWithProtectionLevelAsync`
     与入站注册）已全部删除：Linux agent 会让任何近场设备静默绑定，Windows 两条路径在未打包进程中
     分别返回 `false` 与 `DevicePairingResultStatus(19)=Failed`，都不解决问题。
   - 若某机型单方面要求绑定，由操作系统弹窗处理；我们不参与、也无法代为确认。
7. **对端广播密钥（adv_key）刷新**：A2 密文用 32 字节 adv_key + AES-256-GCM（2B IV / 4B tag），
   key 过期就解不开广播里的剪贴板事件，GATT 拉取也只能用 `sequence_id=0` 去问（手机答“无记录”）。
   原实现只在 KCP 会话里刷新 key，**关 Wi-Fi 后彻底断供**。已改为在 BLE 的 `00150323` 路由上
   发起 `AdvKeyExchange::Request`：真机（K60P / 15S Pro）均在 100–350ms 内回 32 字节 key，
   学到后立即写入内存缓存与 `adv-keys.json`。验证：关 Wi-Fi 后复制文本，日志出现
   `Decrypted and extracted inline clipboard text from BLE advertisement!`，PC 剪贴板正常收到。

---

## 7. 迁移步骤（每步可独立合入）

| 阶段 | 内容 | 验证方式 | 风险 |
| --- | --- | --- | --- |
| **P0** | 能力探测 + 状态可观测：真的调用 `supports_le_advertising()`（及 WinRT 对应项），把 `Option<Arc<Adapter>>` 换成 `BleStatus`，状态进 `service.snapshot`/`plugin.capabilities` | Windows 快照出现 `Unsupported(..)` 而不是空；Linux 行为不变 | 低（不动协议） |
| **P0'（已完成）** | 上述的状态部分：新增 `BleStatus`/`BleCapabilities`，启动路径不再静默 `bail`，`service.snapshot` 暴露 `ble` + 三个计数，设置弹窗新增「诊断」标签页展示并复制 | Windows 真机日志出现 `status=NotStarted { capabilities: … }`；快照 `ble` 字段可读 | 低 |
| **P0''（未完成）** | 移除 `ble_adapter: Option<Arc<Adapter>>`（目前与 `BleStatus` 并存）、把状态加进 `plugin.capabilities` | 全仓库无 `ble_adapter.lock()` 的新增调用 | 低 |
| **P1** | 角色化收口：`observe()`/`link(peer)`/`peripheral()` 四个入口替换 9 个字段与 7 处 `lock()` | 现有 Linux BLE 功能回归（剪贴板 BLE 拉取、响铃、互传 GATT） | 中 |
| **P2（已完成）** | Windows central：保存 notify 特征、`GattSession.MaintainConnection`、通知流接入；协议层（剪贴板长文本 / MiShare / 响铃）与 Linux 共用同一份代码，平台差异只在 `gatt_client/{linux,winrt}_backend.rs` | 真机连接 FDAA/0xFCC0 → 收通知 → 解出剪贴板事件 | 中 |
| **P3（已完成）** | Windows peripheral：`GattServiceProvider` 注册 0xFCC0 / 0xFDAA / MiShare 0x9955+0x3331，`StartAdvertising(IsConnectable)`；写入事件走专职线程 + deferral | 真机日志 `已注册 Xiaomi 0xFCC0 / 0xFDAA / MiShare GATT 服务（WinRT） advertising=true` | 中高（§6.1/§6.2） |
| **P4（已完成）** | 业务补齐：`fetch_long_text*`、`send_mishare_file`、响铃 shared_channel 握手（含 D2D 加密与 1 字节 caller 前缀）——实现即 Linux 那份协议代码，Windows 只需提供 `write_payload` / 通知流 | 真机逐项：长文本、图片、互传、响铃 | 高 |

P0 完成即可回答「这台 Windows 为什么没有 BLE」，也是后续所有阶段的落点。

### 7.1 Windows 实现落点

| 角色 | 文件 | 关键 API |
| --- | --- | --- |
| 适配器/地址/设备句柄 | `src/bluetooth/winrt.rs`、`winrt_adapter.rs` | `BluetoothAdapter::GetDefaultAsync`、`BluetoothLEDevice`、`CoInitializeEx(MTA)` |
| 扫描（observe） | `src/bluetooth/ble_scanner.rs` | `BluetoothLEAdvertisementWatcher`（厂商数据 0x038F + 服务数据 0xFCC0） |
| 广播（advertise） | `src/bluetooth/ble_advertiser.rs` | `BluetoothLEAdvertisementPublisher` + `BluetoothLEManufacturerData` + `BluetoothLEAdvertisementDataSection`（0xFCC0 服务数据）+ `SetUseExtendedAdvertisement` |
| GATT central（connect） | `src/bluetooth/gatt_client/winrt_backend.rs` | `GetGattServicesForUuidAsync`、`WriteValueWithOptionAsync`、CCCD + `ValueChanged`、`GattSession::MaxPduSize` |
| 广播密钥刷新 | `src/bluetooth/gatt_client/clipboard_gatt.rs`、`runtime/sync/{ble_inbound,devices}.rs` | `AdvKeyExchange` over `00150323` → 内存缓存 + `adv-keys.json` |
| GATT peripheral（serve） | `src/bluetooth/gatt_server_winrt.rs` | `GattServiceProvider::CreateAsync`、`GattLocalCharacteristic`、`WriteRequested` + `GetDeferral`、`NotifyValueAsync` |

广播策略（两个平台一致）：优先发“厂商数据 + 0xFCC0 服务数据”的扩展广播；平台拒绝时回退到
仅厂商数据的 legacy 广播（保证可发现性），并把实测能力写入诊断页的「扩展广播」一行。

写路径的 MTU 差异：BlueZ 由协议栈自动分片，WinRT 必须按 `MaxPduSize - 3` 自己切；
0x55AA 帧还要再扣 8 字节头，否则 ATT 层二次分片会让手机的 `BleDataFormatter` 重组失败。

---

## 8. 明确不做的事

- 不再引入 `traits.rs` + `backend/{linux,windows,stub}` 那种按平台分目录的结构；
  平台差异通过工厂函数 + 能力标志表达。
- 不把「不支持」翻译成 `Err`，也不在业务层写 `#[cfg]`。
- 不为 Windows 复制 BlueZ 的 agent/`Session` 概念；上电按其平台语义处理并如实上报状态。
- 不实现蓝牙配对（bond）/配对代理：认证在应用层，链路无需绑定。若对端要求绑定，交给操作系统。
- 不实现经典蓝牙 RFCOMM：历史实现（BlueZ `Profile1` 服务端）从未被启动，已删除
  （连同 `bluer` 的 `rfcomm` 特性）。Lyra 能力协商里的 `support_rfcomm` 固定为 `false`，
  对端不会再尝试这条通路；它不属于诊断页展示范围。
