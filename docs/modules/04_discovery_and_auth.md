# 模块 04：设备发现、账号身份与安全认证 (`discovery_and_auth`)

## 独立 MacBook 身份

应用 `DeviceMode` 与宿主快照决定 mDNS、可信设备帧和业务声明。MacBook 使用设备类型 14、`os_type=5`、独立证书主体 14。WLAN 主被动、BLE 及 P2P 物理连接取当前认证身份，签发入口显式传入设备类型。认证算法沿用 `AccountPairType4`。连接前校验当前账号、设备档案、证书及快照代次。切换与回滚规则见[模块 13](13_macbook_identity.md)。

平板兼容模式的 BLE 编码与可信声明使用 2，mDNS 和物理握手沿用证书类型 4。`0x038F` 的 Tag 5 对 13、14 使用扩展编码 `E5 <类型> 00 00`，编解码回归验证类型不会变成 16。现有 macOS 驱动仅发布服务 UUID 和可选本地名称，参见 [CoreBluetooth 广播实现](../../interconnect-sdk/crates/interconnect-driver-macos/src/ble/advertiser.rs)。编码测试不能证明系统发出了厂商数据。

BLE 与 mDNS 观察独立过期。短标识一致且两侧账号摘要存在并匹配时才合并，优先使用当前 mDNS 的完整地址和端口。缺少账号摘要的广播不能刷新已知账号的蓝牙端点，旧 IP 不与新端口拼接。组合介质位图仅供本地展示，mDNS TXT 仍使用 256。发现摘要只用于候选筛选，连接后还要校验证书。自动发现、扫码及休眠唤醒仍需真机回归。

自动连接按本次服务运行期间的设备发现标识和端点节流。同一端点 30 秒内不重复尝试。实时观察的地址或端口发生变化时，距上次尝试满 1 秒即可重试。缓存端点不能抢占近期的实时尝试。多地址候选跳过指向本机监听器的地址，继续选择其他 IPv4 端点。已有认证别名或可信短标识时仍须校验目标身份。

## 既有平台记录

> 文档状态：已跑通验证（生产可用）
> 核心协议服务：`_lyra-mdns._udp.local.` / Passport `miconnect` / `AuthType4` / `AccountPairType4`
> 涉及关键源码（底层已迁入 `interconnect-sdk/crates/interconnect-core/src/`，主仓 `src/continuity/` 保留过渡重导出）：
> - `interconnect-sdk/crates/interconnect-core/src/discovery/mdns.rs`：局域网 mDNS 发现、TXT `AppData` 解析与同账号哈希初筛
> - `interconnect-sdk/crates/interconnect-driver-{linux,windows}/src/ble/` 与 `ble_proto/advertisement.rs`：`0xFCC0` / `0xFDAA` 蓝牙低功耗广播发现、注册与帧编解码
> - `interconnect-sdk/crates/interconnect-core/src/identity/{account.rs,bootstrap.rs}`：小米账号 STS 凭据兑换与云端身份引导
> - `interconnect-sdk/crates/interconnect-core/src/identity/{cert_enrol.rs,x509.rs}`：P-256 CSR 证书生成、云端签发与证书链校验
> - `interconnect-sdk/crates/interconnect-core/src/auth/chain.rs`：`AuthType4` → `AccountPairType4` 握手链
> - `interconnect-sdk/crates/interconnect-core/src/auth/key_agree.rs`：ECDH 基元与 `HandshakeFrame` 帧类型（**不是**独立握手阶段）
> - `interconnect-sdk/crates/interconnect-core/src/auth/{account_pair.rs,trusted_auth.rs}`：Type 4 证书级身份认证实现
> - `interconnect-sdk/crates/interconnect-core/src/auth/{d2d_store.rs,d2d_cipher.rs}`：D2D 会话密钥落盘与报文加解密

---

## 1. 业务全景与同账号安全体系

小米互联严格建立在**「同账号零信任」**的安全模型之上：

1. **防跨账号窃听**：只有绑定在同一个小米账号下的手机、平板与电脑才能完成握手；
2. **防局域网伪造**：mDNS 探测结果仅作为线索，在通过 X.509 证书链强认证之前，对端始终被标记为不可信；
3. **前向安全**：传输报文使用基于 ECDH 协商生成的每设备独立 D2D 动态密钥加密，私钥绝不出机。

```mermaid
sequenceDiagram
    autonumber
    participant Cloud as 小米云端 (Passport / IDM)
    participant PC as PC (Generic PC Type 4)
    participant Phone as 小米手机 (HyperOS)

    Note over PC,Cloud: 1. 账号登录与证书签发
    PC->>Cloud: Passport serviceLogin (账号密码 / 2FA)
    Cloud-->>PC: 下发 serviceToken + ssecurity
    PC->>PC: 生成本地 P-256 密钥对与 CSR
    PC->>Cloud: 提交 CSR 申请设备证书
    Cloud-->>PC: 签发 X.509 设备证书

    Note over PC,Phone: 2. 双模设备发现
    Phone->>PC: mDNS 广播 _lyra-mdns (含 2 字节账号哈希) 或 BLE 0xFCC0 广播
    PC->>PC: 比对账号哈希 (不符则仅记录，不发起认证)

    Note over PC,Phone: 3. 认证与 D2D 密钥建立
    PC->>Phone: 物理连接 (KCP / TCP / BLE) 建立
    Phone-->>PC: HandshakeFrame 交换临时公钥与 X.509 设备证书
    PC->>PC: 验证证书链有效期与云端签名
    PC->>Phone: AccountPairType4 签名验签
    Phone-->>PC: 握手成功，最终会话密钥由最后一次 AccountPair 决定
    Note over PC,Phone: 进入全加密连续性数据会话 (MessageCenter / KCP)
```

---

## 2. 设备发现层规范 (mDNS 与 BLE)

### 连接状态与缓存边界

「设备互联」可见设备列表仅展示当前实时发现（mDNS 或有效观测窗口内的 BLE 广播）或存在活跃 WLAN、BLE 认证路由的设备。
`ble-wlan-endpoints.json` 中的离线历史缓存不再合成为设备卡片，只用于后台自动重连线索以及在线/实时发现设备的名称、型号等元数据补全。
实时发现窗口内尚无活跃认证路由的设备，卡片通道徽标显示「未连接」，详情不宣称正在连接，并隐藏缓存的屏幕亮灭状态；一旦设备既无活跃认证路由又退出实时发现窗口，便不再出现在设备列表中。在线设备保留实时通道和屏幕状态展示。

2026-11-11：四项回归测试通过，覆盖带旧地址的 BLE 发现记录无路由时离线、双通道逐一断开及重新连接，以及卡片离线与在线的徽标和屏幕状态。REDMI K90 Pro Max / HyperOS 4 离开电脑、未连接原局域网时，初版运行时修复后用户截图仍显示「局域网」与旧亮屏状态，定位为界面默认文案与缓存屏幕展示未受连接状态约束。补充界面修复并重启测试版后，用户确认卡片显示「未连接」；手机返回电脑身边后，用户确认连接状态显示正常。重新连接后再次离开的自动断开切换仍待真机验证。

### 2.1 局域网 mDNS 发现 (`_lyra-mdns._udp.local.`)

- **服务类型**：`_lyra-mdns._udp.local.`（默认 UDP 端口 `5353`）。
- **TXT `AppData`**：设备短 ID、平台、`kcp_port`（固定 `52117`）、`wifi_lan1` 链路地址等。
- **账号哈希初筛**：
  `account_hash_for_uid(uid)` = `SHA256(raw_account_uid)` 的**前两个字节**（`[0..2]`），随 AppData 下发。
  收到局域网内小米设备广播时，先比对这 2 字节；不一致只记录、不发起认证。
  这只是发现阶段的预过滤（2 字节可能碰撞、也可能被伪造），**不是**信任凭据。

### 2.2 蓝牙低功耗广播 (BLE 5.0)

- **服务 UUID**：
  - `0xFCC0`：小米澎湃互联基础控制与唤醒广播；
  - `0xFDAA`：加密广播拓扑交换（GATT 服务）；
  - `0x038F`：小米蓝牙 SIG **制造商 / 公司 ID**（`XIAOMI_MANUFACTURER_ID`），用于厂商自定义数据字段，不是服务 UUID。
- **广播解析**：提取设备短 ID、广播序列号与 Wi-Fi 拓扑标志位，用于局域网不可达时快速唤醒对端。

---

## 3. 账号体系与云端证书链 (X.509 PKI)

桌面端模拟小米通用电脑（`deviceType = 4`），在小米云端注册为对等合法端点。

### 3.1 Passport 与 STS 凭据对

- **Service ID**：`miconnect`。
- **凭据配对完整性**：`serviceToken` 与 `ssecurity` 必须来自同一轮 STS 认证交换；系统严格保存 Session Cookies，在二次验证（2FA）通过后原子更新凭据对。

### 3.2 密钥生成与 CSR 规范

- **算法曲线**：`P-256`（`prime256v1` / `secp256r1`），私钥以 `0600` 权限保存在本地。
- **CSR 主题（CN）格式**：

  ```text
  CN=lyra.<pairwiseUid>.<didB64>.<deviceType>[.<ability>]
  ```

  - `pairwiseUid` = `Base64UrlNoPad(SHA256(cloudDid || rawAccountUid))`，即证书作用域的成对账号标识，不是原始账号 UID；
  - `didB64` = `Base64UrlNoPad(SHA256(DeviceId))`（`DeviceModuleImpl::GetDeviceIdHashBase64()`）；
  - `deviceType` = `4`（PC）；
  - `ability` 为可选段，仅在证书携带该字段时出现（四段或五段）。
- **只接受 `lyra.` 前缀**：`idm.<rawUid>.<did>.<type>` 是早期错误形态。当前代码在
  `cert_enrol` 的迁移路径上拒绝并重签旧 `idm.` CSR，证书校验也只接受 `lyra.` 主题。
- **云端签发**：向小米 IDM 服务器提交 CSR，云端 CA 签发 X.509 叶子证书；握手时双方互验证书链是否由小米官方根证书签名并在有效期内。

### 3.3 持久化文件

| 文件 | 位置 | 内容 |
| --- | --- | --- |
| `linux-device-profile.json` | `<data_dir>/xiaomi/` | 本地 DeviceId、机型描述等身份档案 |
| `device-identity.json` | `<data_dir>/xiaomi/` | 已登记的证书链与私钥引用 |
| `d2d-keys.json` | `<data_dir>/xiaomi/` | 见 §4.2 |

`<data_dir>` 在 Linux 为 `$XDG_DATA_HOME/clipboard-sync`（回退 `~/.local/share/clipboard-sync`），
在 Windows 为 `%LOCALAPPDATA%\XiaomiInterconnect`，因此 Windows 的 D2D 密钥位于
`%LOCALAPPDATA%\XiaomiInterconnect\xiaomi\d2d-keys.json`。

---

## 4. D2D 会话密钥协商与认证链路

证书就绪后，双端在物理连接（KCP / TCP / BLE）建立时执行端对端认证链：

```text
       ┌────────────────────────┐
       │ HandshakeFrame 交换    │ ──► 交换临时 P-256 公钥（ECDH 基元，来自 key_agree.rs）
       └───────────┬────────────┘
                   ▼
       ┌────────────────────────┐
       │ 认证链 (chain.rs)       │
       └───────────┬────────────┘
                   ├── 已保存过对端密钥 ──► 先跑 AuthType4（可选快速认证）
                   └── 无论如何 ─────────► 再跑 AccountPairType4（证书级同账号互信）
                   ▼
       ┌────────────────────────┐
       │ 最终会话密钥            │ ──► 由**最后一次** AccountPair 交换决定
       └────────────────────────┘
```

### 4.1 认证握手阶段

1. **ECDH 基元（`key_agree.rs`）**：提供 `HandshakeFrame` 帧类型与 P-256 ECDH 派生函数。
   它本身**不是**一个独立的握手阶段，只被 `AuthType4` / `AccountPairType4` 复用。
2. **`AuthType4`（快速认证，可选）**：仅当本地已保存对端 D2D 密钥时先执行，用于快速复用已有信任。
3. **`AccountPairType4`（同账号配对，必跑）**：双方用各自私钥对协商散列签名，互相验证证书中的
   `pairwiseUid` 属于同一账号；首次连接只跑这一步。最终会话密钥与 D2D 密钥都取自这一次交换，
   前序 `AuthType4` 的会话密钥不保留为最终密钥。

### 4.2 D2D 密钥持久化与会话复用 (`d2d_store.rs`)

- 握手成功后派生专属于该设备对的 32 字节对称会话密钥。
- 存储是**单一 JSON 文档**：`<data_dir>/xiaomi/d2d-keys.json`，记录以
  `(peer_did, peer_key_index)` 为键（`record_id(peer_did, peer_key_index)`），不是每设备一个目录。
- 记录包含 `local_key_index`、`peer_did`、`peer_key_index`、方向性派生密钥等字段；
  `local_key_index == 0` 或 `peer_key_index == 0` 的记录被拒绝。
- 快速连接时若找不到对应 key index，会跨该对端的所有已存 `D2dKeyRecord` 回退解密。
- 后续所有 NetBus 通道报文均用该密钥做 AES-GCM 封装传输。

---

## 5. 安全审计与回归验证

当前仓库只有一个 bin target，没有 `tests/`、`[lib]` 与 `[[test]]`，因此不存在可运行的
`cargo test --test evolution_foundation_tests`。

```bash
RUST_LOG=info,xiaomi_interconnect::continuity=debug,xiaomi_interconnect::runtime::sync=debug \
  ./target/release/xiaomi_interconnect
```

实际可观察的事件（`tracing`）：

- `Decoded logical protocol frame with fallback D2D key`（`fallback_key_index=<n>`）：命中回退密钥解密；
- `Failed to persist subroute Auth D2D key`（`local_key_index`、`peer_key_index`）：子路由密钥落盘失败；
- `Peer device name changed via ChangeNotify` / `Peer screen state updated via ChangeNotify`：设备信息与屏幕状态更新；
- `Peer service online state changed via ChangeNotify`：业务服务上下线。

确认私钥、账号密码与明文会话密钥绝不输出至控制台或系统日志：审计时对日志做 `d2d`、`ssecurity`、
`serviceToken` 关键字检索，应只出现字段名而不出现值。
