# Linux 接入小米设备互联与剪贴板同步：剩余实现设计文档

> 文档状态：实施设计稿  
> 最后更新：2026-07-27  
> 适用仓库：`clipboard_sync`  
> 目标平台：Linux 桌面  
> 目标能力：被小米设备识别、建立同账号可信连接、双向同步文本剪贴板

## 1. 文档目的

本文档描述当前项目在已经完成协议基础上的**剩余实现工作**，给出可直接执行的模块拆分、状态机、数据流、接口、测试方案、逆向验证点和验收标准。

本文不是“猜一个能跑的私有协议”。所有涉及账号、证书、设备信任和剪贴板内容的路径都必须遵守以下原则：

1. 只连接用户本人账号下的设备。
2. 不从手机提取或复用系统私钥、设备证书私钥、`adv_key`、会话密钥等机密。
3. 不把 mDNS 发现结果当作可信设备。
4. 未确认的传输封装不得主动发送到真机。
5. 所有协议解析必须有长度限制、严格字段验证和失败关闭行为。
6. 日志不得输出账号令牌、证书私钥、会话密钥、广告密钥、完整 DID、剪贴板正文。

---

## 2. 最终目标与 MVP 边界

### 2.1 最终目标

Linux 端应以“小米通用 PC 设备”的身份进入同账号设备体系，并完成：

- 发现局域网中的小米 Lyra 设备；
- 使用 mDNS 中的同账号哈希预过滤发现结果，再以认证后身份确认设备；
- 首次连接使用 `AccountPair Type 4`；
- 已信任设备连接使用 `Auth Type 4 -> AccountPair Type 4`；
- 在认证通道内交换 MessageCenter `adv_key`；
- 接收小米设备发布的 `universalClipboard` 文本；
- 将 Linux 本地文本剪贴板发布给小米设备；
- 支持断线重连、密钥轮换、多个同账号设备和回环抑制；
- Flutter 界面准确显示“发现、身份就绪、连接中、已认证、密钥已同步、剪贴板可用”等状态。

### 2.2 第一阶段 MVP

第一阶段只承诺：

- 同一局域网；
- 同一个小米账号；
- 文本 MIME；
- 单条 UTF-8 文本；
- 短消息通道；
- 一个或多个已认证手机/平板；
- Linux 与小米设备双向文本同步。

第一阶段暂不承诺：

- 图片、文件、富文本组合；
- 超过 20 KiB 的高级通道内容；
- 跨公网远程同步；
- 非同账号配对；
- 从其他小米 PC 记录复制或伪造 `deviceInfo`；
- 在没有字节级证据时自行发明 NetBus TCP 前导或 MessageCenter 外层帧。

---

## 3. 当前实现基线

### 3.1 已完成模块

| 能力 | 当前文件 | 状态 |
|---|---|---|
| Lyra mDNS 被动发现 | `rust/src/continuity/discovery.rs` | 已实现 |
| Linux 稳定设备身份与 Xiaomi 哈希 | `identity.rs` | 已实现 |
| 小米账号加密 HTTP 请求 | `xiaomi_http.rs` | 已实现 |
| P-256 CSR、Lv2/Lv3 证书申请与本地保存 | `idm_cert.rs`、`xiaomi_x509.rs` | 已实现 |
| mDNS 同账号候选过滤 | `discovery.rs`、`bootstrap.rs` | 已实现；不保留云端设备索引 |
| 基础 KeyAgree | `handshake.rs` | 已实现并有测试 |
| 首次同账号 AccountPair Type 4 | `account_pair.rs` | 已实现并有测试 |
| 已信任 Auth Type 4 | `auth_handshake.rs` | 已实现并有测试 |
| Auth4 -> AccountPair4 完整握手链 | `handshake_chain.rs` | 已实现并有测试 |
| 已信任设备凭据存储 | `trusted_peers.rs` | 已实现 |
| 本地/远端 `adv_key` 安全存储 | `adv_keys.rs` | 已实现 |
| `SyncFrame` / `ReplySyncFrame` AdvKey 载荷 | `sync_frame.rs` | 已实现并修正为真实空请求 |
| `universalClipboard` baseData/extendData | `message.rs` | 已实现并有测试 |
| SignalingHeader、TransHeader、广告 AES-GCM 原语 | `wire.rs` | 已实现，但尚未证明可以直接作为 NetBus TCP 会话层 |
| Flutter 状态展示与 FFI 基础框架 | `lib/providers/app_state.dart`、`native_bridge.dart`、`c_api.rs` | 已有基础，传输尚未接通 |

### 3.2 当前未完成模块

| 能力 | 主要缺口 | 优先级 |
|---|---|---|
| 真实 NetBus 连接建立 | 物理/逻辑连接协议、连接前导、连接 ID 与端口来源未确认 | P0 |
| PayloadModule 路由 | 已确认有 1 字节模块头，但模块数值映射仍需固定 | P0 |
| 握手载荷进入真实传输 | 当前 `channel.rs` 仍按裸 TCP + 自有封装发送，不能直接用于真机 | P0 |
| AdvKey 交换接入会话 | protobuf 已完成，尚未进入真实认证传输 | P0 |
| MessageCenter 外层帧 | topic/service、源设备、baseData/extendData 外层 protobuf 尚未完整恢复 | P0 |
| Linux 广播/订阅后端 | 需要确认小米当前版本实际使用的 BLE/WLAN/其他广告载体和调度规则 | P0 |
| 双向剪贴板协调器 | 去重、回环抑制、序列号、重连与多设备策略未实现 | P1 |
| 云端 `updateDevice` | 原生生成的安全敏感 `deviceInfo` 尚未恢复 | P1/P2，视真机是否要求注册决定 |
| 高级/长文本通道 | `shared_channel` 请求、响应、分块协议尚未实现 | P2 |
| Flutter 完整状态与操作 | 缺少真实 peer/session/event API | P1 |
| 真机端到端验证 | 尚无可重复的 pcap/字节 fixture 和双向测试记录 | P0 |

### 3.3 必须立即纠正的旧实现假设

`rust/src/continuity/channel.rs` 当前仍包含如下未证实假设：

- 发现到的地址可直接作为原始 TCP NetBus 地址；
- 握手可以直接包在 `SignalingHeader + TransHeader` 后写入 socket；
- AccountPair 最终会话密钥可以交给 `AdvertisingEncryptor`；
- `wire::MessageData` 中自定义的 `[base_len][base][extend]` 是 Xiaomi MessageCenter 外层格式。

这些假设不能进入生产路径。

特别注意：

- **AccountPair 最终会话密钥不是 MessageCenter `adv_key`。**
- `AdvertisingEncryptor` 只能用于已确认的 MessageCenter 广告加密格式。
- `message.rs` 的 `TopicMessage`/`MessageDataPayload` 才是当前可信的 `baseData`、`extendData` 模型。
- `wire.rs` 中兼容旧实现的 `MessageData` 和 `build_send_frames` 在真实传输确认前只能作为实验代码，不能作为真机发送依据。

---

## 4. 已确认的端到端协议分层

```text
Flutter UI
  |
  v
LinuxClipboardCoordinator
  |
  +-- Local clipboard monitor
  +-- Peer/session registry
  +-- Xiaomi MessageCenter codec
  |
  v
Authenticated Xiaomi session
  |
  +-- First contact: AccountPair4
  +-- Trusted peer: Auth4 -> AccountPair4
  +-- AdvKey SyncFrame / ReplySyncFrame
  |
  v
PayloadManager compatible payload
  |
  +-- 1 byte PayloadModule
  +-- module-specific protobuf bytes
  |
  v
NetBus classic local transport OR authenticated remote transport
  |
  v
Wi-Fi / Bluetooth / Xiaomi signaling channel
```

需要把“协议载荷”和“承载通道”严格分开：

- `AccountPair`、`Auth`、`SyncNetworkingFrame`、`universalClipboard` 都是载荷层；
- NetBus logical/physical connection、MessageCenter 广播介质属于承载层；
- 当前项目载荷层完成度较高，真正的阻塞点是承载层。

---

## 5. 关键协议事实

### 5.1 设备发现

- mDNS service：`_lyra-mdns._udp.local.`
- 发现结果只能标记为 `Observed`，不能标记为 `Trusted`。
- mDNS service port 是发现元数据，不应直接当作剪贴板 TCP 端口。
- TXT/appData 目前只允许保存长度、摘要和非敏感字段；在未确认字段意义前不要按固定偏移解析身份。
- 最终设备 DID 必须来自证书认证结果，而不是来自可伪造的 mDNS 名称。

设备合并建议使用三级关联：

1. `authenticated DID`：最高可信度；
2. 云端 `CloudDevice.did`：账号域内身份；
3. mDNS service fullname、hostname、IP、appData hash：临时观察线索。

未认证前 UI 只能显示“发现候选设备”。

### 5.2 本地 Xiaomi 身份

- Passport SID：`miconnect`
- 设备类型：PC，`deviceType = 4`
- 设备私钥：P-256
- CSR subject：`CN=idm.<uid>.<did>.<deviceType>`
- 证书和私钥由 `DeviceIdentity` 管理。
- 本地 DID 必须稳定，切换账号时账号绑定身份和密钥存储必须重新隔离。

当前持久化路径：

```text
<data_dir>/xiaomi/
  linux-device-profile.json
  device-identity.json
  trusted-peers.json
  adv-keys.json
```

Unix 权限要求：

- 目录：`0700`
- 私有 JSON：`0600`
- 写入：临时文件 + 原子 rename
- 拒绝符号链接、非普通文件、账号 UID 或本地 DID 不匹配的旧文件

### 5.3 同账号握手链

#### 首次连接

```text
AccountPair4.ClientNotify
AccountPair4.ServerNotify
AccountPair4.ClientFinished
AccountPair4.ServerFinished
```

完成后：

- 获得经过本地 Lv2 证书验证的 `VerifiedXiaomiPeer`；
- 检查证书 subject 的 UID 与本地账号相同；
- 检查证书有效期、签名、公钥、DID 和 deviceType；
- 将 peer 公钥写入 `TrustedPeerStore`；
- 仅暴露最后一个 AccountPair 的 session key。

#### 已信任连接

```text
Auth4.ClientNotify
Auth4.ServerNotify
Auth4.ClientFinished
Auth4.ServerFinished
AccountPair4.ClientNotify
AccountPair4.ServerNotify
AccountPair4.ClientFinished
AccountPair4.ServerFinished
```

Auth4 只证明对方仍持有已保存公钥对应私钥；随后仍必须执行证书支持的 AccountPair4。最终连接密钥来自最后一个 AccountPair4，不使用 Auth4 临时密钥作为应用会话密钥。

#### 信任更新规则

- 只有完整 AccountPair 成功后才能新增或轮换 peer 公钥；
- mDNS、云端列表、Auth 失败输入不能写信任库；
- 同 DID 公钥变化时必须由新的完整 AccountPair 证书链证明；
- 不同 UID 的 peer 必须拒绝；
- 登出或切换账号时，不得继续加载前一账号的 peer/adv key。

### 5.4 Native PayloadManager 的已确认行为

从 `libmicontinuity.so` 的当前 native 调用链确认：

1. `SyncTask::Start` 调用 `PayloadManager::RequestSend`。
2. `PayloadUtils::BuildPayload` 构造：

```text
[payload_module: u8][SendTask.buffer_data bytes...]
```

3. `ConnectionClassic::TrySend(connectionId, task)` 调用 NetBus 的 `SendPayload`，传入：
   - 当前进程 PID；
   - logical connection ID；
   - `ByteData`；
   - `PayloadOptions`；
   - 结果回调。
4. `ConnectionClassic::OnReceivePayload` 先调用 `PayloadUtils::ParsePayload`，读取第 1 字节作为 module，然后把剩余数据交给对应 module callback。
5. `PayloadManagerImpl::IsRemoteTask` 只在 `ConnectionMediumType == 0x40000` 时返回 true。

这说明 Continuity 层并不直接把 `SyncNetworkingFrame` 写入任意 TCP socket。至少在 classic 路径中，它先交给 NetBus logical connection；NetBus 再负责底层物理连接、连接 ID、可靠性和可能的链路保护。

因此当前实现不得把 `SignalingHeader` 当作已确认的完整 NetBus TCP 会话协议。

### 5.5 AdvKey 同步帧

#### 5.5.1 protobuf 层级

```text
SyncNetworkingFrame
  field 1: command
  field 5: SyncFrame             // request
  field 6: ReplySyncFrame        // reply

SyncFrame
  field 1: sync_type
  field 3: AdvKeyFrame

ReplySyncFrame
  field 1: result
  field 2: sync_type
  field 4: AdvKeyFrame

AdvKeyFrame
  field 1: bytes adv_key
```

枚举：

```text
SyncCommand:
  0 UNKNOWN
  1 SYNC_DEVICE_INFO
  2 REPLY_SYNC_DEVICE_INFO
  3 CHANGE_NOTIFY
  4 SYNC_MESSAGE_CENTER

SyncType:
  0 UNKNOWN
  1 DEVICE_INFO
  2 ADV_KEY
```

#### 5.5.2 当前真实请求

`RefreshRemoteAdvKey` 当前调用点向 `CreateAdvKeySyncFrame` 传入空 `std::string`。因此请求中 `AdvKeyFrame` 存在，但 key 为空。

准确字节：

```text
08 01 2a 04 08 02 1a 00
```

解析：

```text
08 01       field 1 command = 1
2a 04       field 5 SyncFrame, length = 4
  08 02     SyncFrame.field 1 sync_type = ADV_KEY(2)
  1a 00     SyncFrame.field 3 AdvKeyFrame, length = 0
```

Rust API：

```rust
let request = build_adv_key_sync();
```

请求方**不会**在请求里发送自己的本地 key。

#### 5.5.3 成功回复

成功回复携带 responder 本地 32 字节 key：

```text
08 02 32 26 10 02 22 22 0a 20 <32-byte adv_key>
```

其中：

```text
08 02       command = 2
32 26       field 6 ReplySyncFrame, length = 38
  10 02     reply.sync_type = ADV_KEY(2)
  22 22     reply.field 4 AdvKeyFrame, length = 34
    0a 20   AdvKeyFrame.field 1 length = 32
```

`result = 0` 是 protobuf 默认值，因此成功字节中通常不显式出现 field 1。

#### 5.5.4 失败回复

非零结果不携带 key，例如 `result = 7`：

```text
08 02 32 04 08 07 10 02
```

#### 5.5.5 双向 key 状态

每个设备拥有自己的随机 32 字节 local key。建议每个 peer 记录两个独立状态：

```text
remote_key_known
  Linux 已收到对方 ReplySyncFrame，可解密对方广告。

local_key_sent_to_peer
  Linux 已响应对方请求并发送本地 key，对方理论上可以解密 Linux 广告。
```

工作假设（必须用真机抓包再次验证）：

- 发布广告使用发布者自己的 `local_key`；
- 接收广告按认证后的 source DID 查 `remote_key`。

即使 `remote_key_known = true`，如果对方从未请求过 Linux 的 local key，Linux 也不能假定对方可以解密 Linux 发布内容。

### 5.6 MessageCenter 广告加密

已确认 envelope：

```text
byte 0      plaintext advertisement type
bytes 1..2  2-byte IV
bytes 3..6  truncated 4-byte AES-GCM tag
bytes 7..   ciphertext
AAD         empty
key         32-byte adv_key
```

注意事项：

- byte 0 不加密；
- tag 只有 4 字节，解析仍必须严格限制长度和来源；
- IV 的递增、持久化、重启行为需通过运行时确认，不能只假设从 1 开始；
- 同一个 key 下不得复用 IV；
- 收包端应维护 replay window 或至少维护最近 IV/消息摘要；
- 只有已经映射到认证 DID 的 source 才能选择对应 remote key。

### 5.7 universalClipboard 载荷

service/topic：

```text
service = universalClipboard
topic   = topic.name:universalClipboard
```

`baseData`：

```text
baseData[0] = (sequence_id << 1) | need_advanced_channel
baseData[1..] = MIME table index, maximum 7 items
```

MIME：

| 内容 | 值 |
|---|---:|
| text | `0xEC` |
| html | `0xED` |
| bitmap | `0xEE` |
| text + html | `0xEF` |

文本规则：

- 单文本：`extendData` 直接为 UTF-8；
- 多项目文本：重复 `[index:u32 LE][length:u32 LE][data...]`；
- 多项目 direct extend 上限：2048 字节；
- text/html 超过 20480 UTF-8 字节时设置 advanced bit；
- sequence 范围：`0..126`，项目当前代码以 modulo 127 递增。

第一阶段发送策略：

```text
UTF-8 bytes <= 20480:
  使用短文本路径。

UTF-8 bytes > 20480:
  在高级通道完成前返回明确的“暂不支持长文本”错误，
  不截断，不静默降级，不发布只有元数据的无效消息。
```

---

## 6. 推荐的目标代码架构

建议把当前 `continuity` 拆成“协议 codec”“可信会话”“具体承载”“业务协调器”四层。

```text
rust/src/continuity/
  protocol/
    handshake/                 # 可暂时继续复用现有文件
    sync_frame.rs
    message_center_frame.rs    # 待新增
    universal_clipboard.rs     # 可由 message.rs 演进
    payload.rs                 # [module][body]

  trust/
    trusted_peers.rs
    adv_keys.rs

  transport/
    mod.rs
    session.rs
    netbus_classic.rs
    remote.rs
    diagnostics.rs

  runtime/
    mod.rs
    peer_registry.rs
    session_manager.rs
    adv_key_coordinator.rs
    clipboard_coordinator.rs
    state.rs
```

不要求一次性移动现有文件。可以先新增抽象并逐步迁移，避免大规模重构破坏已通过的密码学测试。

---

## 7. 传输抽象设计

### 7.1 不让业务层依赖裸 TCP

建议新增：

```rust
pub enum PayloadModule {
    Networking,
    MessageCenter,
    // 只有在 native 数值确认后才实现 TryFrom<u8>。
}

pub struct AuthenticatedTransportPeer {
    pub did: String,
    pub device_type: u32,
    pub medium: ConnectionMedium,
}

pub struct ReceivedModulePayload {
    pub module: PayloadModule,
    pub body: Vec<u8>,
}

#[async_trait::async_trait]
pub trait XiaomiTransportSession: Send {
    fn peer_hint(&self) -> Option<&str>;
    fn medium(&self) -> ConnectionMedium;

    async fn send_module_payload(
        &mut self,
        module: PayloadModule,
        body: &[u8],
    ) -> anyhow::Result<()>;

    async fn receive_module_payload(
        &mut self,
    ) -> anyhow::Result<ReceivedModulePayload>;

    async fn close(&mut self) -> anyhow::Result<()>;
}
```

关键约束：

- trait 只表达“module + body”；
- 业务层不构造 NetBus connection ID、TCP 前导、BLE 包；
- transport 在认证前不能被标记为 `AuthenticatedTransportPeer`；
- session key 如果由 NetBus 内部消费，不应泄露给 MessageCenter codec；
- 如果上层加密 envelope 最终被证实存在，再新增专用 `SessionProtector`，不能复用 `AdvertisingEncryptor`。

### 7.2 PayloadUtils 兼容封装

新增 `payload.rs`：

```rust
pub const PAYLOAD_HEADER_LEN: usize = 1;
pub const MAX_MODULE_PAYLOAD_LEN: usize = 1024 * 1024;

pub fn encode_module_payload(module: u8, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    if body.len() > MAX_MODULE_PAYLOAD_LEN {
        anyhow::bail!("Xiaomi module payload too large");
    }
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(module);
    out.extend_from_slice(body);
    Ok(out)
}

pub fn decode_module_payload(bytes: &[u8]) -> anyhow::Result<(u8, &[u8])> {
    let (&module, body) = bytes
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty Xiaomi module payload"))?;
    if body.is_empty() {
        anyhow::bail!("Xiaomi module body is empty");
    }
    Ok((module, body))
}
```

在确认 native 是否允许某些空 body 前，默认拒绝空 body。

### 7.3 当前 `channel.rs` 的处理建议

短期：

1. 给 `NetBusConnection::connect`、`send_raw_frame`、`set_encrypt_key`、`send_message` 增加明显的 `experimental`/测试用途标记；
2. C API 和 Flutter 不允许调用这些路径；
3. 不把 AccountPair session key 传入 `set_encrypt_key`；
4. 新 runtime 只接受实现 `XiaomiTransportSession` 的后端；
5. 在 transport 尚未确认时保持 `AwaitingTrustedIdentity`，不要报告 `MessageCenterReady`。

最终：

- 若 `SignalingHeader/TransHeader` 被证明属于 MessageCenter 广告或另一个层，则移动到正确模块；
- 若确实属于 NetBus 某一子层，则通过 pcap fixture 编写独立 codec，而不是让 socket 代码与 codec 混在一起。

---

## 8. NetBus Classic 剩余逆向与实现

这是当前 P0 阻塞项。

### 8.1 已确认 native 符号

| 地址 | 符号 |
|---:|---|
| `0xbddd8c` | `ConnectionClassic::RequestSend` |
| `0xbdfa64` | `ConnectionClassic::TrySend(task)` |
| `0xbdfd74` | `ConnectionClassic::TrySend(connectionId, task)` |
| `0xbdf70c` | `ConnectionClassic::OnReceivePayload` |
| `0xbdffd4` | `ConnectionClassic::FindConnectionId` |
| `0xbe0a5c` | `ConnectionClassic::StartConnect` |
| `0xbfc990` | `PayloadUtils::BuildPayload` |
| `0xbfcb40` | `PayloadUtils::ParsePayload` |
| `0xbfccb4` | `PayloadUtils::ErasePayloadHeader` |
| `0x951d24` | `netbus::ConnectionManager::SendPayload` |
| `0x96162c` | `netbus::logical::LogiConnManager::SendPayload` |
| `0x9e1da8` | `netbus::physical::PhysConnManager::SendPayload` |

### 8.2 必须恢复的连接信息

需要从 `ConnectionClassic::StartConnect`、NetBus connect 回调和真实抓包中确认：

- mDNS appData 如何映射到 NetBus peer；
- 使用的 medium 枚举值；
- 谁是 client/server；
- 物理连接地址和端口如何取得；
- logical connection 的 service/name；
- connection ID 的分配与生命周期；
- 建连请求、响应和错误码；
- 是否有 NetBus 自身认证；
- continuity 握手在 logical connection 建立前还是建立后发送；
- `PayloadOptions` 的字段含义；
- payload ACK、重试和保活；
- WLAN 与 Bluetooth 是否使用相同 module payload。

### 8.3 建议的证据采集方式

在用户本人测试设备上执行，且只记录协议元数据：

1. 对 native 函数做运行时 hook：
   - `ConnectionClassic::StartConnect`
   - `ConnectionClassic::TrySend`
   - `PayloadUtils::BuildPayload`
   - `ConnectionClassic::OnReceivePayload`
   - NetBus `SendPayload`
2. 每次 hook 只记录：
   - 函数名；
   - 时间；
   - medium；
   - connection ID；
   - payload 长度；
   - module byte；
   - protobuf command/type；
   - 敏感字节的 SHA-256，而不是正文或密钥。
3. 同步记录 pcap，关联函数时间戳和网络包。
4. 触发最小动作：
   - 打开跨设备剪贴板；
   - 手机复制短固定测试文本；
   - Linux/另一台设备复制短固定测试文本；
   - 开关 Wi-Fi；
   - 删除/恢复可信关系。
5. 从一次完整连接提取脱敏 fixture：
   - connect request/response；
   - logical channel open；
   - Auth/AccountPair module payload；
   - AdvKey request/reply；
   - clipboard publish/receive；
   - heartbeat/disconnect。

### 8.4 最小 NetBus 实现顺序

不要从完整 NetBus 开始。按以下最小切片实施：

1. **只解析**真实连接流，不发送；
2. 实现 physical connection framing；
3. 实现 logical connection open/close；
4. 实现 reliable payload send/ACK；
5. 接入 `[module][body]`；
6. 使用记录的握手 fixture 与本地 mock peer 验证；
7. 真机仅发送无副作用的连接/握手帧；
8. 认证成功后才接入 AdvKey；
9. 最后才发送剪贴板消息。

### 8.5 NetBus parser 要求

- 所有长度先验证再分配；
- 单帧默认上限建议 1 MiB，后续根据真实协议收紧；
- 连接 ID、sequence、ACK 必须检查溢出和重复；
- 解析未知 message type 时关闭当前 logical session，不把 payload 交给业务层；
- 建连超时、握手超时、空闲超时分别配置；
- 断线后销毁会话密钥和未完成握手对象；
- 不在日志中输出整个 packet hex。

---

## 9. Remote/Signaling 路径

Native 中另有远程路径：

| 地址 | 符号 |
|---:|---|
| `0xbeee48` | `ConnectionRemoteManager::SendPayload` |
| `0xbf22d4` | `ConnectionAuthRemote::SendPayload` |
| `0xbf46d0` | `ConnectionAuthRemote::SendRawData` |
| `0xbf598c` | `ConnectionAuthRemote::SendNetworkingPayload` |
| `0xbf63fc` | `ConnectionAuthRemote::SendMessageCenterPayload` |

`RemoteConnSyncFrame` 已确认包含：

```text
EncryptType:
  DEFAULT_ENCRYPT
  TICKET_ENCRYPT
  NO_ENCRYPT

SyncMessageType:
  SYNC_INFO_REQUEST_MESSAGE
  SYNC_INFO_RESPONSE_MESSAGE
  ONE_TO_MANY_MESSAGE
```

第一阶段同 LAN MVP 不应同时实现 remote 路径。建议：

- transport enum 中预留 `Remote`；
- `ConnectionMediumType == 0x40000` 时明确返回“remote transport unsupported”；
- 不把 remote protobuf 当作 classic NetBus frame；
- classic 成功后再通过同样的 fixture 方法恢复 remote encryption/ticket 逻辑。

---

## 10. 可信握手接入方案

### 10.1 每 peer 会话状态机

```text
Observed
  -> ResolvingTransport
  -> TransportConnected
  -> Handshaking
      -> AccountPairing            # first contact
      -> TrustedAuth
      -> ReAccountPairing          # after Auth
  -> Authenticated
  -> AdvKeySyncing
  -> MessageCenterReady
  -> Closing
  -> Disconnected

Any state -> Failed(reason)
```

### 10.2 Client 连接流程

```rust
async fn authenticate_client(
    transport: &mut dyn XiaomiTransportSession,
    identity: DeviceIdentity,
    trusted_store: &mut TrustedPeerStore,
    peer_hint_did: Option<&str>,
) -> anyhow::Result<VerifiedXiaomiPeer> {
    let trusted = peer_hint_did.and_then(|did| trusted_store.get(did).cloned());
    let mut handshake = SameAccountClientHandshake::new(identity, vec![], trusted)?;

    let first = handshake.start()?;
    transport
        .send_module_payload(PayloadModule::Networking, &first)
        .await?;

    while handshake.phase() != SameAccountClientPhase::Complete {
        let incoming = transport.receive_module_payload().await?;
        ensure_networking_module(&incoming)?;
        if let Some(next) = handshake.handle_server_payload(&incoming.body)? {
            transport
                .send_module_payload(PayloadModule::Networking, &next)
                .await?;
        }
    }

    let peer = handshake.peer().cloned().ok_or_else(|| anyhow::anyhow!(
        "handshake completed without verified peer"
    ))?;
    trusted_store.record_account_pair(&peer)?;
    Ok(peer)
}
```

上述只是结构示意。真正实现必须根据已确认的 module 内部 dispatcher，区分 handshake frame 与 `SyncNetworkingFrame`，不能假设所有 Networking module body 都直接是 `HandshakeFrame`。

### 10.3 Server 连接流程

- 接受 transport 后先进入未认证状态；
- 只允许握手 module/type；
- 如果能从连接上下文得到可信 DID hint，可加载对应 `TrustedPeerCredential`；
- 无可信 hint 时允许 AccountPair first contact，但证书 UID 必须与本地账号相同；
- 收到非握手 payload 立即拒绝；
- 完成后再启用 AdvKey/MessageCenter dispatcher。

### 10.4 超时建议

初始建议值，后续按真机数据调整：

| 阶段 | 超时 |
|---|---:|
| physical connect | 8 s |
| logical channel open | 8 s |
| 每个 handshake 消息 | 5 s |
| 完整 Auth + AccountPair | 20 s |
| AdvKey request/reply | 5 s |
| idle heartbeat | 30 s |
| session dead detection | 90 s |

所有超时都应可配置，测试中使用更短值。

---

## 11. AdvKeyCoordinator 设计

建议新增 `adv_key_coordinator.rs`。

### 11.1 数据结构

```rust
pub struct PeerAdvKeyState {
    pub remote_key_known: bool,
    pub local_key_sent_to_peer: bool,
    pub last_request_at_ms: Option<i64>,
    pub last_reply_at_ms: Option<i64>,
    pub last_local_key_sent_at_ms: Option<i64>,
}

pub struct AdvKeyCoordinator {
    store: AdvKeyStore,
    peers: BTreeMap<String, PeerAdvKeyState>,
}
```

时间字段不需要持久化为安全凭据，可作为运行时状态；key 本身只保存在 `AdvKeyStore`。

### 11.2 主动同步

认证完成后：

1. 构造 `build_adv_key_sync()`；
2. 包装到确认后的 Networking module；
3. 发送；
4. 等待 `ReplySyncFrame`；
5. `AdvKeyExchangeHandler::accept_reply` 严格验证 32 字节 key；
6. 调用 `record_authenticated_remote(&verified_peer, key)`；
7. 设置 `remote_key_known = true`。

不得从 mDNS DID、云端 DID 或未完成握手的连接调用 `record_authenticated_remote`。

### 11.3 响应同步

收到 AdvKey request：

1. 确认 session 已认证；
2. 确认 body 恰好匹配 8 字节 canonical request；
3. 读取 `store.local_key()`；
4. 构造 `build_adv_key_reply(0, Some(local_key))`；
5. 发送；
6. 发送成功后设置 `local_key_sent_to_peer = true`。

请求里有任何非空 key、未知字段、重复字段或非 canonical varint 时都拒绝。

### 11.4 key 轮换

本地轮换建议触发条件：

- 用户登出并重新绑定账号；
- 本地 DeviceIdentity DID 变化；
- 用户主动重置小米互联；
- 检测到 key 文件损坏并明确重新初始化；
- 后续若 native 行为证明有定期轮换，再按相同周期实现。

轮换后：

- 所有 peer 的 `local_key_sent_to_peer = false`；
- 已认证 session 上等待对方请求，或根据 native 行为发送 change notification；
- 不在未确认协议下自行广播新 key；
- 旧 key 是否保留短暂解密窗口需由真机行为决定，默认不保留。

远端 key 变化：

- 同一个认证 DID 收到新 key 时允许原子标记 `Rotated`；
- 不同 UID/DID 冲突时拒绝；
- 更新成功后清理该 peer 的广告 replay 状态。

---

## 12. MessageCenter 外层协议剩余工作

`message.rs` 已经解决 `baseData`/`extendData`，但尚缺少以下外层信息：

- MessageCenter frame 的 protobuf 字段；
- service/topic 的放置位置；
- source DID/device info；
- message ID、sequence、TTL、timestamp；
- 广告 type byte；
- 是否有压缩；
- baseData 和 extendData 是两个 bytes 字段还是经另一层对象包装；
- publish/subscribe ACK 或去重字段；
- 一对多设备广播策略；
- WLAN/BLE 广告长度分片规则。

### 12.1 下一步逆向入口

优先分析：

- `NetworkPayloadProxy::RequestNetworkSend`
- `ConnectionAuthRemote::SendMessageCenterPayload`
- `SyncNetworkingFrame` 的 `MessageCenterFrame` 分支；
- MessageCenter publisher/subscriber 的序列化函数；
- `universalClipboard` topic 注册调用点；
- advertising encrypt/decrypt 的上层 caller。

### 12.2 MessageCenter codec 建议 API

```rust
pub struct MessageCenterEnvelope {
    pub service: String,
    pub topic: String,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
    pub message_id: Option<u64>,
    pub timestamp_ms: Option<i64>,
}

pub fn encode_universal_clipboard(
    topic: &TopicMessage,
) -> anyhow::Result<MessageCenterEnvelope>;

pub fn decode_universal_clipboard(
    envelope: &MessageCenterEnvelope,
) -> anyhow::Result<TopicMessage>;
```

在字段号未确认前不要提交自定义 prost schema 到真机发送路径。可以先建立接口和 fixture 测试。

### 12.3 广告收发后端

需通过运行时和无线抓包确认当前 APK 版本具体使用：

- BLE advertising/scanning；
- Wi-Fi Aware/NAN；
- Xiaomi 自有 nearby 层；
- 通过 NetBus 转发的 message center；
- 多种 medium 并行。

Linux 后端可能涉及：

- BlueZ D-Bus；
- NetworkManager/wpa_supplicant；
- raw socket 或 libpcap 仅用于诊断；
- 无线能力检测和权限提示。

不得在证据不足时只做一个 UDP broadcast 并称为 MessageCenter。

---

## 13. ClipboardCoordinator 设计

### 13.1 本地到小米设备

```text
ClipboardMonitor detects local text
  -> normalize and validate UTF-8
  -> suppress self-written value
  -> compute content digest
  -> dedupe/debounce
  -> build TopicMessage::new_text(sequence, text)
  -> require at least one peer MessageCenterReady
  -> encode MessageCenter envelope
  -> encrypt/publish through confirmed backend
  -> record metadata-only send result
```

### 13.2 小米设备到 Linux

```text
Receive radio/transport payload
  -> identify authenticated source DID
  -> select remote adv_key
  -> verify/decrypt advertisement
  -> parse MessageCenter envelope
  -> require service/topic universalClipboard
  -> parse TopicMessage
  -> enforce MIME and size limits
  -> dedupe/replay check
  -> write Linux clipboard
  -> insert local history record
  -> suppress immediate re-publish
```

### 13.3 回环抑制

建议维护：

```rust
pub struct ClipboardFingerprint {
    pub sha256: [u8; 32],
    pub normalized_len: usize,
}

pub struct SuppressionEntry {
    pub fingerprint: ClipboardFingerprint,
    pub expires_at: Instant,
    pub source_did: Option<String>,
}
```

规则：

- 从小米设备写入 Linux clipboard 前登记 suppression；
- 本地 monitor 看到相同 fingerprint 且未过期时不发布；
- suppression 窗口初始 3 秒；
- 不把剪贴板正文保存到日志；
- 历史数据库保存正文属于用户功能，但必须沿用项目已有本地数据保护策略。

### 13.4 去重键

优先使用协议 message ID；若外层暂未确认，可暂时使用：

```text
(source_did, sequence_id, sha256(baseData || extendData))
```

缓存最近 256 条或最近 10 分钟，任一先到即清理。

### 13.5 多设备发布

- MessageCenter 如果是真广播，只发布一次；
- 如果是 per-peer encrypted payload，则对每个 peer 使用其所需的发送上下文；
- 任一 peer 未知 key 不应阻止其他 ready peer；
- UI 显示成功设备数/失败设备数，不显示敏感 DID；
- 同一正文不因多个 peer 重复写入历史。

### 13.6 冲突策略

第一阶段采用 last-arrival-wins：

- 本地和远端几乎同时复制时，以操作系统 monitor 实际到达顺序为准；
- 不实现分布式时钟合并；
- 使用 monotonic clock 做本地 suppression，不能依赖设备 wall clock 完全一致。

### 13.7 Linux 系统剪贴板后端

当前 Linux 路径是：

```text
Flutter Timer（800 ms）
  -> cs_poll_clipboard()
  -> ClipboardMonitor::poll()
  -> 每次创建 arboard::Clipboard
  -> 返回 C string
  -> Dart 侧 _lastClipboard 去重
```

该路径可以作为 UI 原型，但不能直接作为最终同步后端。当前代码必须处理以下问题：

| 当前行为 | 风险 | 目标行为 |
|---|---|---|
| `get_text()` 后调用 `trim()` | 改写用户的首尾空格和换行 | 原样保留 UTF-8 文本，不做隐式格式化 |
| 由 Flutter 定时器驱动监控 | UI 卡顿、暂停或退出后同步停止 | Rust runtime 内独立 clipboard actor |
| 写入前调用 `reset_dedup()` | 远端写入可能被下一次 poll 当成本地新复制 | 写入前登记带过期时间的 suppression |
| 使用 `DefaultHasher` | 不适合作为稳定协议/持久化摘要 | 内部统一使用 SHA-256；日志只显示短摘要 |
| 每次 poll 新建 backend | 可能阻塞，且不利于保持 X11/Wayland 后端状态 | 在专用线程持有长生命周期 backend |
| image 分支调用未完成的 PNG helper | 当前 helper 不是合法 PNG 编码器，可能写入空历史 | MVP 完全关闭图片读取/发送 |
| C string 传正文 | 内嵌 NUL 会截断，正文跨 FFI 复制且难以标注来源 | 同步事件只传数据库 `record_id`；发送 API 显式校验文本 |
| 同一个 poll 同时负责读取和写数据库 | 图片/空文本也可能先产生副作用 | monitor 只产事件，coordinator 决定是否入库 |
| 注释声称“空 label 会触发小米同步” | `arboard::set_text` 并没有该 Xiaomi label 语义 | 删除该注释；小米同步只走本项目 transport |

#### 13.7.1 运行环境约束

Linux 剪贴板不是系统级全局服务，必须运行在已登录用户的图形会话中：

- Wayland 下要求正确的 `WAYLAND_DISPLAY` 和 `XDG_RUNTIME_DIR`；
- X11 下要求正确的 `DISPLAY`，第一阶段只监控 `CLIPBOARD` selection，不监控鼠标选中的 `PRIMARY`；
- 不以 root 或 system-wide daemon 身份读取用户剪贴板；
- 若应用随桌面自动启动，应使用用户级 autostart/systemd user service，并继承图形会话环境；
- compositor/backend 暂不可用时进入 `ClipboardUnavailable`，不能导致 Xiaomi 网络 runtime 退出；
- 会话锁定、登出、显示服务器重启时应关闭旧 backend，并在环境恢复后重建。

运行时应把以下环境信息作为**非敏感诊断元数据**：

```text
session_type = wayland | x11 | unknown
clipboard_backend = arboard-wayland | arboard-x11 | unavailable
monitor_state = starting | ready | degraded | stopped
```

不要记录 selection 正文或 MIME 内容。

#### 13.7.2 目标 actor 模型

`arboard` 调用可能阻塞，也不应跨 Tokio task 随意共享。推荐建立专用 OS 线程，并通过有界 channel 与异步 runtime 通信：

```rust
pub enum ClipboardCommand {
    WriteRemoteText {
        text: String,
        source_peer: PeerHandle,
        source_message: MessageId,
        reply: tokio::sync::oneshot::Sender<anyhow::Result<ClipboardWriteReceipt>>,
    },
    Shutdown,
}

pub struct ClipboardSnapshot {
    pub text: String,
    pub sha256: [u8; 32],
    pub observed_at: std::time::Instant,
}

pub enum ClipboardActorEvent {
    LocalTextChanged(ClipboardSnapshot),
    BackendUnavailable { retryable: bool, reason_code: &'static str },
    BackendRestored,
}
```

线程职责：

1. 在线程内创建并持有 clipboard backend；
2. 轮询本地文本；
3. 处理 runtime 下发的远端写入命令；
4. 将读取/写入错误转换为稳定错误码；
5. 不连接 Xiaomi 网络、不访问 trust/adv-key store；
6. 不直接写历史数据库；
7. shutdown 时停止轮询并释放 selection/backend。

建议默认轮询参数：

```text
active interval: 400–800 ms
idle backoff:    最长 2 s
error backoff:   1 s, 2 s, 5 s, 10 s, 最大 30 s
command queue:   32
output queue:    64
```

队列满时不得无限缓存剪贴板正文。对连续本地变化只保留最新 snapshot，并增加 dropped/coalesced 计数。

#### 13.7.3 文本规范

第一阶段只处理 `text/plain`：

- 文本必须是合法 Rust `String`/UTF-8；
- 不调用 `trim()`、不统一换行、不做 Unicode normalization；
- 空字符串不发布；仅空格或仅换行的非空文本应原样保留；
- 若 C ABI 仍使用 NUL 结尾字符串，必须明确拒绝包含 `\0` 的输入；更推荐改为 `(ptr, len)` 或 JSON record ID；
- 计算 advanced threshold 时使用 UTF-8 byte length，不使用字符数；
- `<= 20480` 字节走短文本候选路径；`> 20480` 字节在 advanced channel 未实现时只保留本地历史并返回 `advanced_channel_unavailable`；
- 给 monitor 设置本地安全上限，例如 1 MiB，超过时不复制正文到事件队列，只返回 `text_too_large`；
- 不把本地换行风格改成手机风格，接收端也按 payload 原样写入。

#### 13.7.4 远端写入的原子顺序

收到手机文本后必须按以下顺序执行：

```text
validated TopicMessage
  -> compute fingerprint
  -> replay/dedupe check
  -> insert suppression(fingerprint, expiry, source peer/message)
  -> request ClipboardActor.WriteRemoteText
  -> OS write succeeds
  -> optional immediate read-back verification
  -> insert one across-device history record
  -> emit clipboard_received(record_id)
```

如果 OS 写入失败：

- 删除或缩短刚登记的 suppression；
- 不写成功历史；
- 向 peer/runtime 记录 `clipboard_write_failed`；
- 不因写入失败重新广播正文。

下一次 monitor 读到相同 fingerprint 时：

- 命中未过期 suppression：消费 suppression，不发布；
- 没命中：视为用户再次主动复制，可以发布；
- 不能仅依赖 Dart `_lastClipboard`，因为应用重建、多个 writer 和后台 runtime 都会破坏该假设。

#### 13.7.5 本地变化的发布顺序

```text
ClipboardActor.LocalTextChanged
  -> exact-content SHA-256
  -> suppression lookup
  -> local debounce/coalesce
  -> persist local history once
  -> if no ready peer: stop, keep local history
  -> if short text: publish through ClipboardCoordinator
  -> if advanced text: emit local-only/unsupported status
```

发布失败不应反复写入历史，也不应通过再次写系统剪贴板触发重试。重试项只保存短期内存元数据；如果保存正文用于手动重试，必须沿用历史数据库的本地保护策略并提供清理入口。

#### 13.7.6 图片能力必须关闭

当前 `clipboard.rs` 的 `bgra_to_png`/`write_png_chunk` 是占位实现，不构造有效 PNG。MVP 应：

- 删除或 `cfg(feature = "experimental-image")` 隔离 image poll；
- 不把 image 事件转换成空字符串记录；
- UI 明确显示“当前仅同步文本”；
- 等 Bitmap MIME、图片编码、尺寸限制和 advanced/shared channel 全部确认后再恢复。

---

## 14. 设备识别与连接状态

建议新增统一 `PeerRegistry`，不要直接把 mDNS 列表作为设备列表。

```rust
pub struct XiaomiPeerRecord {
    pub did: Option<String>,
    pub display_name: String,
    pub device_type: Option<u32>,
    pub discovery: Option<DiscoveryObservation>,
    pub cloud: Option<CloudDeviceSummary>,
    pub trust: PeerTrustState,
    pub connection: PeerConnectionState,
    pub capabilities: PeerCapabilities,
}
```

### 14.1 Trust 状态

```text
Observed
CloudKnown
AccountPairVerified
TrustedCredentialSaved
```

### 14.2 Connection 状态

```text
Offline
Discovered
Resolving
Connecting
Authenticating
AdvKeySyncing
ReadyReceiveOnly
ReadyBidirectional
Failed
```

说明：

- `ReadyReceiveOnly`：Linux 已知 remote key，但未确认对方拿到 Linux local key；
- `ReadyBidirectional`：remote key 已知，且 Linux 已成功回应过对方 key 请求；
- 如果后续协议证明发送并不要求上述双向状态，可调整，但必须由 fixture 支持。

### 14.3 设备名来源优先级

1. 认证后可信设备信息；
2. 同账号云端记录；
3. mDNS 实例名；
4. hostname；
5. 通用“小米设备”。

不要把未经认证的 mDNS 名称写入永久信任记录。

---

## 15. 云端 updateDevice/deviceInfo

当前 `bootstrap_account` 只准备本机证书身份，不拉取或缓存云端设备列表，也不调用 `updateDevice`。同账号候选通过 mDNS 广播携带的短账号哈希预过滤，最终仍以 AccountPair 认证为准。

### 15.1 为什么不能猜

`deviceInfo` 由 Xiaomi native identity/Lyra 代码生成，可能包含：

- 硬件/能力摘要；
- DID/hash；
- 证书相关字段；
- service/capability 列表；
- 版本和区域；
- 完整性校验或签名。

随意拼 JSON 可能：

- 创建无法连接的云记录；
- 污染账号设备列表；
- 造成其他设备错误选择传输能力；
- 触发服务端风控。

### 15.2 恢复方法

1. 找到 native `updateDevice` 上游的 deviceInfo builder；
2. hook builder 返回值，但对 UID/DID/token 做脱敏；
3. 对不同设备类型、能力开关和版本做差分；
4. 识别稳定字段、动态字段、签名字段；
5. 用本地 prost/serde 模型重建；
6. 先对离线 fixture 做 byte-for-byte 测试；
7. 只在测试账号/本人账号上提交一次；
8. 拉取记录确认服务端回显；
9. 实现 delete/rollback。

### 15.3 决策门

先验证：没有 `updateDevice` 时，小米手机是否会因为 mDNS + 同账号证书握手而接受 Linux。

- 如果接受：MVP 延后 updateDevice；
- 如果手机只连接云端已登记 DID：updateDevice 升级为 P0；
- 不允许通过复制其他 PC 的 opaque `deviceInfo` 绕过实现。

---

## 16. Flutter 与 C API 剩余接口

当前 Flutter 通过轮询获得发现列表和状态。真实会话接入后建议保留简单 C ABI，但增加事件队列。

### 16.1 建议新增 C API

```c
int32_t cs_xiaomi_start(void);
void cs_xiaomi_stop(void);
char* cs_xiaomi_state_json(void);
char* cs_xiaomi_peers_json(void);
char* cs_xiaomi_next_event_json(void);
int32_t cs_xiaomi_send_text(const char* utf8);
int32_t cs_xiaomi_reset_trust(const char* did_or_peer_handle);
int32_t cs_xiaomi_rotate_adv_key(void);
```

`did` 不宜直接暴露在普通 UI；可以给 Flutter 返回短期 `peer_handle`，诊断页面再显示脱敏 DID。

### 16.2 事件格式

```json
{
  "type": "peer_state_changed",
  "peer_handle": "peer-1",
  "state": "adv_key_syncing",
  "at_ms": 0
}
```

```json
{
  "type": "clipboard_received",
  "peer_handle": "peer-1",
  "mime": "text/plain",
  "record_id": 123,
  "at_ms": 0
}
```

事件中不要携带剪贴板正文；Flutter 可通过历史记录 ID 读取本地数据库内容。

### 16.3 UI 状态文案

| Runtime 状态 | 推荐文案 |
|---|---|
| discovery_only | 仅发现设备，尚未建立可信通道 |
| identity_bootstrapping | 正在准备 Linux 小米设备身份 |
| transport_connecting | 正在连接小米设备 |
| authenticating | 正在验证同账号设备 |
| adv_key_syncing | 可信连接已建立，正在同步剪贴板密钥 |
| receive_ready | 可以接收该设备的剪贴板 |
| bidirectional_ready | 双向剪贴板已就绪 |
| failed | 显示脱敏、可操作的失败原因 |

不能因为 mDNS `sync_capable` 候选字段就设置 `_xiaomiTransportReady = true`。

---

## 17. Runtime 生命周期与并发模型

建议使用一个 Tokio runtime 管理所有 Xiaomi 任务：

```text
XiaomiRuntime
  |- DiscoveryTask
  |- AccountBootstrapTask
  |- PeerResolverTask
  |- SessionManager
      |- PeerSessionTask A
      |- PeerSessionTask B
  |- MessageCenterReceiver
  |- ClipboardCoordinator
  |- EventQueue
```

### 17.1 SessionManager

职责：

- 为每个 peer 保证最多一个 active session；
- 指数退避重连；
- 网络地址变化时取消旧连接；
- 信任失败不无限重试；
- 登出时取消所有任务并清理内存密钥；
- 对 transport receive loop 做 backpressure。

建议退避：

```text
1s, 2s, 4s, 8s, 15s, 30s, max 60s
```

认证失败、账号不匹配、证书无效属于硬失败，应等待用户操作或新的发现事件，不做高速重试。

### 17.2 锁和密钥内存

- 不跨 `.await` 持有 `std::sync::MutexGuard`；
- store 更新可用短期 mutex；
- session task 持有自己的临时 handshake 对象；
- key buffer 避免 Clone；
- 可后续引入 `zeroize` 清理 session key、raw ECDH secret；
- event 中只传 peer handle 和状态。

### 17.3 关闭顺序

```text
stop clipboard publisher
stop accepting new peer sessions
cancel discovery
close active sessions
zeroize session state
flush non-secret runtime metadata
release radio/backend resources
```

---

## 18. 文件级实施清单

### 18.1 现有文件修改

#### `rust/src/clipboard.rs`

- `poll()` 不再 `trim()`，原样保留文本；
- monitor 只产生事件，不直接决定历史记录或网络发送；
- 使用专用线程/actor 持有 backend，避免在 Flutter UI timer 中做阻塞访问；
- 以 SHA-256 和 suppression cache 取代 `reset_dedup()` + `DefaultHasher`；
- 写入 API 接受来源 peer/message 元数据，确保远端写入不会回发；
- 完全隔离未完成的 image/PNG 路径；
- 增加 backend unavailable/recovered 状态和退避；
- 保证只处理 X11 `CLIPBOARD`，不误同步 `PRIMARY` selection。

#### `rust/src/continuity/channel.rs`

- 禁止把 AccountPair key 交给 `AdvertisingEncryptor`；
- 将裸 TCP 实验代码与生产 transport 分离；
- 删除“真实协议实现”等过度确定的注释；
- 只保留经 fixture 验证的 codec；
- handshake runner 改为依赖 `XiaomiTransportSession`。

#### `rust/src/continuity/wire.rs`

- 将 MessageCenter advertising codec 与 NetBus framing 分开；
- 标记或移除旧 `MessageData` 重复模型；
- 不再构造未证实的 `[base_len][base][extend]`；
- 增加 IV replay/overflow 策略；
- 为 decrypt 增加 source/context 参数，而不是全局单 key。

#### `rust/src/continuity/message.rs`

- 保持 `baseData`/`extendData` 独立；
- 增加更严格的总长度上限；
- 增加 sequence 去重辅助类型；
- 第一阶段明确拒绝 advanced text 发送。

#### `rust/src/continuity/mod.rs`

- `ContinuityService` 替换为真正 runtime facade；
- `publish_clipboard` 通过 coordinator 发送；
- `handle_received_clipboard` 只接受认证 source context；
- 事件 receiver 不应以 `_event_rx` 永久闲置。

#### `rust/src/milink_client.rs`

- 扩展状态到 transport/auth/adv-key/readiness；
- 只有至少一个 peer ready 时才允许 `send_clipboard`；
- 不再只验证 TopicMessage 后立即返回“传输未认证”。

#### `rust/src/c_api.rs`

- 启停完整 runtime，而不仅是 mDNS；
- 增加 peers/events API；
- C 字符串和 JSON 错误统一；
- 登出时关闭 session 并清除账号内存状态。

#### `lib/providers/app_state.dart`

- 从 peers/runtime state 计算 UI；
- 不依据 discovery 中的 `sync_capable` 推断真实 ready；
- 处理 receive-only 与 bidirectional-ready；
- 展示可恢复错误。

### 18.2 建议新增文件

```text
rust/src/continuity/transport/mod.rs
rust/src/continuity/transport/payload.rs
rust/src/continuity/transport/netbus_classic.rs
rust/src/continuity/transport/remote.rs
rust/src/continuity/message_center.rs
rust/src/continuity/peer_registry.rs
rust/src/continuity/session_manager.rs
rust/src/continuity/adv_key_coordinator.rs
rust/src/continuity/clipboard_coordinator.rs
rust/src/continuity/runtime.rs
```

---

## 19. 测试策略

### 19.1 单元测试

必须保留/新增：

#### AdvKey canonical bytes

```rust
assert_eq!(
    hex::encode(build_adv_key_sync()),
    "08012a0408021a00"
);
```

成功回复：

```text
08023226100222220a20 + 32-byte key
```

失败回复：

```text
0802320408071002
```

拒绝：

- 请求携带非空 key；
- 成功回复 key 长度不是 32；
- 非零结果仍携带 key；
- unknown field；
- duplicate field；
- overlong varint；
- 超过最大帧长度。

#### Payload module

- 空输入；
- 只有 module、无 body；
- 未知 module；
- 超大 body；
- encode/decode roundtrip。

#### Clipboard protocol

- UTF-8 边界；
- 20480 字节边界；
- sequence 0/126；
- 7 项上限；
- MIME 非法值；
- 多项目长度截断；
- 重复 index；
- invalid UTF-8；
- 回环 suppression。

#### Linux clipboard adapter

用 `FakeSystemClipboard` 测试，不依赖真实桌面 session：

- 首尾空格、Tab 和结尾换行原样保留；
- 空字符串忽略，但仅空格文本不被误判为空；
- 远端写入先登记 suppression，下一次 read 不发布；
- suppression 消费后用户再次复制相同文本可以发布；
- OS write 失败不写成功历史，并允许恢复；
- backend unavailable 后按退避恢复；
- 连续快速变更只发布/coalesce 为预期数量；
- 大于 20480 字节不走短通道；
- 大于本地硬上限不进入正文事件队列；
- image 事件在 MVP 中被忽略且不产生空记录；
- shutdown 后不再发事件；
- command/event channel 满时不死锁、不无限增长。

在有显示服务器的 CI 或人工环境增加 adapter smoke test：

- X11/Xvfb：只操作 `CLIPBOARD`，不读取 `PRIMARY`；
- Wayland：至少在一个真实 compositor/session 下验证 read/write；
- 写入后立即读取、应用失焦、锁屏/解锁后恢复；
- 中英文、emoji、组合字符、CRLF、尾随换行；
- Flutter 前后台切换不影响 Rust monitor 生命周期。

#### Trust/store

- UID/DID 隔离；
- key rotation 原子性；
- 写入失败时内存不切换；
- 文件权限；
- symlink 拒绝；
- 重复 DID；
- 账号切换。

### 19.2 Fixture 测试

每个从真机采集的帧保存为脱敏 fixture：

```text
rust/tests/fixtures/xiaomi/
  netbus_connect_request.bin
  netbus_connect_response.bin
  logical_channel_open.bin
  account_pair_first_contact/
  auth_then_account_pair/
  adv_key_request.bin
  adv_key_reply_redacted.bin
  clipboard_text_short.bin
  heartbeat.bin
  disconnect.bin
```

key 相关 fixture 使用测试 key 替换后重新计算合法密文，或者只保存结构已脱敏的 protobuf；不要提交真实 key、DID、clipboard。

每个 codec 必须做到：

- parse fixture；
- re-encode 与 canonical fixture 完全一致；
- 1-bit 修改导致认证/校验失败；
- 截断每个字节位置均不 panic。

### 19.3 Fuzz/属性测试

优先目标：

- protobuf strict parser；
- NetBus length parser；
- MessageCenter envelope parser；
- advertising decrypt；
- universalClipboard multi-item parser。

属性：

- 任意输入不 panic；
- 任意声明长度不导致超过限制的分配；
- decrypt 失败不产生部分 plaintext；
- parse 后 canonical encode 稳定。

### 19.4 集成测试

建立本地 mock transport：

```rust
struct MemoryTransportPair { ... }
```

覆盖：

1. 首次 AccountPair；
2. peer 保存；
3. 第二次 Auth + AccountPair；
4. 双向 AdvKey 请求/回复；
5. 短文本发送/接收；
6. 断线重连；
7. key rotation；
8. 不同 UID 拒绝；
9. 恶意 unknown module；
10. 消息重放。

### 19.5 真机测试矩阵

| 场景 | 预期 |
|---|---|
| 手机与 Linux 同 Wi-Fi、同账号 | 发现并尝试连接 |
| 首次连接 | AccountPair 成功，写 trusted peer |
| 第二次连接 | Auth4 后 AccountPair4 |
| 手机复制短文本 | Linux 剪贴板更新一次 |
| Linux 复制短文本 | 手机剪贴板更新一次 |
| 相同文本重复复制 | 按 native 语义处理，不形成死循环 |
| 手机切换 Wi-Fi | session 关闭并重连 |
| Linux 重启 | 身份、trust、adv key 稳定 |
| 手机重置互联 | 旧 Auth 失败，允许新 AccountPair 恢复 |
| 两台手机 | 分别维护 peer/key 状态 |
| 文本 >20 KiB | MVP 明确拒绝，不截断 |
| 登出账号 | 所有会话关闭，旧账号密钥不再加载 |

---

## 20. 诊断与日志规范

### 20.1 允许记录

- 协议阶段；
- medium；
- 帧类型；
- payload 长度；
- 错误码；
- 重试次数；
- 脱敏 peer handle；
- key 更新类型：Inserted/Rotated/Unchanged；
- clipboard 字节长度和 MIME，不含正文。

### 20.2 禁止记录

- serviceToken、ssecurity、cookie；
- CSR 私钥、DeviceIdentity 私钥；
- raw ECDH secret、session key；
- local/remote adv key；
- 完整证书 DER/PEM；
- 完整 UID/DID；
- MessageCenter 密文的完整 hex；
- 剪贴板正文、HTML、文件名。

### 20.3 推荐脱敏

```text
peer_handle = first_8_hex(SHA256(account_uid || did || local_install_salt))
```

只用于本机诊断，不向云端发送。

---

## 21. 安全检查清单

- [ ] 发现设备不等于可信设备。
- [ ] 证书 UID 必须与本地登录账号一致。
- [ ] 证书有效期和链签名已验证。
- [ ] Auth peer key 来自本地 trusted store。
- [ ] AccountPair 完成后才更新 trusted store。
- [ ] AdvKey 只从认证 session 导入。
- [ ] AccountPair session key 未作为 adv key。
- [ ] 广告 IV 不复用。
- [ ] 广告有 replay 防护。
- [ ] 所有 parser 有最大长度。
- [ ] 未知字段/枚举失败关闭。
- [ ] 长文本未实现时明确拒绝。
- [ ] 登出会关闭 session 并清理内存 key。
- [ ] Flutter 不把 discovery-only 显示为“同步可用”。
- [ ] 日志无密钥、token、正文。

---

## 22. 分阶段实施里程碑

### M0：文档与边界整理

完成条件：

- 本文档进入仓库；
- `channel.rs` 的实验性质被明确；
- AdvKey 空请求 fixture 固定；
- `clipboard.rs` 不再修改文本内容；
- 未完成的图片/PNG 路径从 MVP 生产调用中关闭；
- Flutter 不再承担最终 clipboard monitor 的生命周期。

### M1：真实 transport fixture

完成条件：

- 获得一次完整 classic 连接的脱敏调用轨迹和 pcap；
- 确定 PayloadModule 数值；
- 确定 physical/logical connection framing；
- 确定 continuity handshake 在 NetBus 中的位置。

### M2：NetBus 最小连接

完成条件：

- Linux 可以与 mock/native oracle 建立 logical connection；
- 可双向传输 `[module][body]`；
- 有 ACK、超时、断线测试；
- 尚不发送 clipboard。

### M3：真机可信握手

完成条件：

- 首次 AccountPair 成功；
- 第二次 Auth4 -> AccountPair4 成功；
- trusted peer 持久化；
- 错误账号/证书被拒绝。

### M4：AdvKey 双向同步

完成条件：

- Linux 主动发送 8 字节空请求；
- 保存 phone remote key；
- Linux 能响应 phone 请求并发送 local key；
- key 不进入日志；
- 重连后行为稳定。

### M5：接收手机短文本

完成条件：

- 识别广告 source；
- 用 remote key 解密；
- 解析 MessageCenter 外层；
- 解析 `universalClipboard`；
- 写入 Linux 剪贴板；
- 无回环。

### M6：Linux 发布短文本

完成条件：

- Linux 发布使用确认后的 local key 和广播格式；
- 手机可以收到；
- 多 peer 情况稳定；
- 失败有明确诊断。

### M7：云注册和高级通道

完成条件：

- 仅在确有必要时实现 `updateDevice`；
- 长文本 `shared_channel` 完成；
- 文件/图片按独立里程碑实现。

### M8：Flutter 产品化

完成条件：

- 状态准确；
- 可查看 peer；
- 可重置 trust/adv key；
- 断线和错误可恢复；
- 发布 Linux build。

---

## 23. 当前最优执行顺序

建议后续编码严格按以下顺序：

1. 将 `channel.rs` 的裸 TCP 发送路径从生产调用中隔离；
2. 整改 `clipboard.rs`：保持原文、关闭伪 PNG、建立可测试的 actor/suppression 接口；
3. 新增 `transport/payload.rs`，固定 1 字节 module header；
4. 继续反汇编 `ConnectionClassic::StartConnect`、`FindConnectionId`、`OnReceivePayload`；
5. runtime hook `BuildPayload`/`ParsePayload`，确认 module 数值；
6. pcap 对齐 NetBus `SendPayload` 调用和 wire 数据；
7. 编写 NetBus fixture parser；
8. 实现 `XiaomiTransportSession` classic 后端；
9. 把现有 `SameAccountClientHandshake`/server handler 接入 transport；
10. 新增 `AdvKeyCoordinator`；
11. 恢复 MessageCenter 外层 protobuf；
12. 实现只接收短文本；
13. 实现 Linux 发布短文本；
14. 接入 FFI/Flutter；
15. 最后处理 `updateDevice`、remote、advanced channel。

这样可以最大程度避免在错误传输假设上继续堆积业务代码。

---

## 24. 已知未知项与决策门

| 未知项 | 当前风险 | 解锁条件 |
|---|---|---|
| NetBus 物理连接前导 | 最高 | pcap + StartConnect/receive hook |
| logical connection open 格式 | 最高 | NetBus fixture |
| PayloadModule 数值 | 高 | BuildPayload/ParsePayload runtime 值 |
| 握手 module 内部 dispatcher | 高 | DispatchNetworking/handshake 调用轨迹 |
| MessageCenter 外层 protobuf | 高 | serializer + fixture |
| advertisement type byte | 高 | encrypt caller + 无线抓包 |
| Linux 所需广播介质 | 高 | MessageCenter runtime medium |
| IV 生命周期 | 高 | 多次 publish、重启差分 |
| 发送使用 local key 的方向 | 中高 | 双向 key exchange + 广告解密验证 |
| updateDevice 是否为连接前提 | 中高 | 未注册 Linux 真机试验 |
| `deviceInfo` 精确格式 | 中 | builder hook/差分 |
| advanced `shared_channel` | 中 | 长文本触发轨迹 |
| remote ticket encryption | 低于 MVP | remote fixture |

在每个“解锁条件”满足前，相应模块只能做接口和离线测试，不能标记为完成。

---

## 25. Definition of Done

项目只有在以下条件全部满足后，才能宣称“Linux 已走小米通道完成设备识别连接和剪贴板同步”：

1. Linux 使用自己的小米账号设备身份和证书；
2. 手机在未安装本项目 Android relay 的情况下直接与 Linux 交互；
3. 连接使用真实 Xiaomi NetBus/MessageCenter 路径，不是项目自有 UDP/TCP 协议；
4. 首次和已信任两种握手均通过；
5. 手机 DID 来自认证证书；
6. AdvKey request/reply 与 native fixture 一致；
7. 手机 -> Linux 文本可用；
8. Linux -> 手机文本可用；
9. 重启、重连、两台设备、key 轮换无回环或串号；
10. 未支持的长文本明确失败；
11. 日志和仓库 fixture 不含用户凭据、key、DID、clipboard；
12. Rust 单测、fixture、集成测试和 Flutter Linux build 全部通过；
13. UI 不会把“发现”误报为“已连接/可同步”。

---

## 26. 附录 A：相关 native 入口

当前分析对象：

- `com.milink.service`：`设备互联_17.2.4.1.2606161948.apk`
- `小米互联通信服务_5.1.251.10.apk`
- `剪贴板与常用语_4.7.3.apk`
- native：`libmicontinuity.so`，ARM64

重点符号：

```text
FrameCreator::CreateAdvKeySyncFrame                0xcaf6f8
FrameCreator::CreateReplyAdvKeySyncFrame           0xcaf820
FrameCreator::PickAdvKey                           0xcb00f0
RefreshRemoteAdvKey                                0xb94500
PayloadUtils::BuildPayload                         0xbfc990
PayloadUtils::ParsePayload                         0xbfcb40
ConnectionClassic::RequestSend                     0xbddd8c
ConnectionClassic::TrySend(task)                   0xbdfa64
ConnectionClassic::TrySend(connectionId, task)     0xbdfd74
ConnectionClassic::OnReceivePayload                0xbdf70c
ConnectionClassic::StartConnect                    0xbe0a5c
ConnectionRemoteManager::SendPayload               0xbeee48
ConnectionAuthRemote::SendRawData                  0xbf46d0
ConnectionAuthRemote::SendNetworkingPayload        0xbf598c
ConnectionAuthRemote::SendMessageCenterPayload     0xbf63fc
```

这些地址只对应当前分析的 `.so` 版本，升级 APK 后必须重新定位符号，不能硬编码到产品逻辑。

---

## 27. 附录 B：静态分析命令模板

```bash
NDK=/home/demo/Android/Sdk/ndk/27.0.12077973/toolchains/llvm/prebuilt/linux-x86_64/bin
LIB=/tmp/libmicontinuity.so

"$NDK/llvm-nm" -D -S -C "$LIB" \
  | rg 'ConnectionClassic|PayloadUtils|AdvKey|MessageCenter|RemoteConnSyncFrame'

"$NDK/llvm-objdump" -d -C --no-show-raw-insn \
  --start-address=0xbfc990 \
  --stop-address=0xbfcb40 \
  "$LIB"
```

输出文件中如包含运行时地址、设备标识或 clipboard，不应提交仓库。

---

## 28. 附录 C：最小成功数据流

### 手机发送到 Linux

```text
Phone copies "hello"
  -> Xiaomi universalClipboard serializer
  -> MessageCenter envelope
  -> encrypt with phone local adv_key
  -> Xiaomi advertisement/transport
  -> Linux receives source-associated payload
  -> lookup phone DID remote key
  -> decrypt and authenticate
  -> parse service/topic
  -> parse baseData = [sequence/header, 0xEC]
  -> parse extendData = UTF-8 "hello"
  -> dedupe
  -> set Linux clipboard
  -> add history
  -> suppression prevents republish
```

### Linux 发送到手机

```text
Linux clipboard monitor sees "hello"
  -> suppression miss
  -> TopicMessage::new_text(sequence, "hello")
  -> MessageCenter envelope
  -> encrypt/publish using confirmed Linux local-key direction
  -> phone already obtained Linux local adv_key through authenticated reply
  -> phone decrypts
  -> Xiaomi universalClipboard receives text
```

### 认证与 key 准备

```text
mDNS observation
  -> resolve real NetBus connection
  -> AccountPair4 OR Auth4 -> AccountPair4
  -> VerifiedXiaomiPeer(DID, UID, deviceType, public key)
  -> persist trust
  -> Linux sends empty AdvKey request
  <- phone replies with phone local key
  -> persist remote key under authenticated DID
  <- phone sends empty AdvKey request
  -> Linux replies with Linux local key
  -> bidirectional ready
```

---

## 29. 附录 D：构建、测试与运行验收命令

以下命令是目标验收流程。某些检查在遗留实验代码清理前可能失败，不能因此删除检查项。

### 29.1 Rust 快速验证

```bash
cd rust
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo build --release
```

协议改动时至少单独运行：

```bash
cd rust
cargo test sync_frame -- --nocapture
cargo test account_pair -- --nocapture
cargo test auth_handshake -- --nocapture
cargo test handshake_chain -- --nocapture
cargo test message -- --nocapture
```

新增 fixture 后应提供稳定的 test filter，例如：

```bash
cargo test netbus_fixture -- --nocapture
cargo test message_center_fixture -- --nocapture
cargo test clipboard_coordinator -- --nocapture
```

### 29.2 Flutter/Linux 构建验证

```bash
flutter pub get
flutter analyze
flutter test
flutter build linux --release
```

Linux CMake 已将 Rust release library 作为 `rust_lib` target 构建，并把 `libclipboard_sync_native.so` 安装进 bundle。构建后检查：

```bash
find build/linux -name 'libclipboard_sync_native.so' -o -name 'clipboard_sync'
ldd build/linux/*/release/bundle/clipboard_sync
```

运行路径随 Flutter 版本和架构变化，典型命令为：

```bash
./build/linux/x64/release/bundle/clipboard_sync
```

如果动态库不在 bundle 中，不能通过长期设置全局 `LD_LIBRARY_PATH` 掩盖打包错误。

### 29.3 图形会话与剪贴板诊断

```bash
printf 'XDG_SESSION_TYPE=%s\n' "${XDG_SESSION_TYPE:-}"
printf 'WAYLAND_DISPLAY=%s\n' "${WAYLAND_DISPLAY:-}"
printf 'DISPLAY=%s\n' "${DISPLAY:-}"
printf 'XDG_RUNTIME_DIR=%s\n' "${XDG_RUNTIME_DIR:-}"
```

人工测试用例：

1. 复制包含首尾空格和尾随换行的文本；
2. 复制中文、emoji、组合字符；
3. 在 1 秒内连续复制 10 个不同文本；
4. 从手机写入后确认 Linux 只记录一次且不回发；
5. 关闭/重启 Flutter 窗口，确认 runtime 的预期生命周期；
6. 锁屏和解锁后确认 backend 可以恢复；
7. Wayland 与 X11 分别验证；
8. 确认 X11 `PRIMARY` selection 不触发同步。

### 29.4 mDNS 与网络诊断

若系统安装 Avahi 工具，可只读观察 Lyra 服务：

```bash
avahi-browse --resolve --terminate _lyra-mdns._udp
```

查看本机接口和组播能力：

```bash
ip -brief address
ip route
```

抓包只用于本人设备和本人网络上的互操作调试。示例过滤器需在确认端口/介质后再收窄：

```bash
sudo tcpdump -i any -s 0 -w /tmp/xiaomi-local-only.pcap \
  'udp port 5353 or host <OWN_PHONE_IP>'
```

pcap 可能包含设备标识、握手和剪贴板密文，处理要求：

- 原始文件只保存在本机临时目录；
- 不提交仓库；
- 生成 fixture 前替换 DID、key 和 payload，并重新计算校验/密文；
- 完成分析后安全删除原始文件；
- 日志中只记录 packet length、方向、时间差和短摘要。

### 29.5 真机验收记录模板

每次成功链路应保存一份不含秘密的 Markdown 记录：

```text
APK/service version:
Phone model / HyperOS version:
Linux distro / kernel:
Session type: Wayland or X11
Network medium:

Discovery:
  first observation latency:
  service/TXT schema hash:

Transport:
  classic/remote:
  connection setup latency:
  payload module values:

Authentication:
  first contact result:
  trusted reconnect result:
  peer DID short hash:

AdvKey:
  Linux request canonical bytes verified: yes/no
  remote key stored: yes/no
  phone requested Linux key: yes/no

Clipboard RX:
  ASCII / Chinese / emoji / whitespace:
  duplicate count:
  loop count:

Clipboard TX:
  ASCII / Chinese / emoji / whitespace:
  peers succeeded/failed:

Reconnect / restart / logout:
  result:

Secrets checked absent from logs and fixtures: yes/no
```

只有该记录中的 discovery、transport、authentication、AdvKey、RX 和 TX 全部通过，UI 才能显示 `bidirectional_ready`。

---

## 30. 结论

当前项目已经具备较完整的身份、证书、同账号密码学握手、可信 peer 存储、AdvKey protobuf 和 universalClipboard 内容编码。剩余工作的核心不是继续补密码学，而是**准确恢复并实现 Xiaomi NetBus/MessageCenter 的承载层**。

后续所有实现应围绕三条主线展开：

1. 通过 native 调用轨迹和 pcap 固定真实 transport fixture；
2. 把现有握手与 AdvKey codec 接入一个严格的 `XiaomiTransportSession`；
3. 在 source DID、remote/local AdvKey 方向和 MessageCenter 外层全部确认后，再启用双向剪贴板。

在此之前，项目应继续保持”发现可用、账号身份可用、可信传输未就绪”的真实状态，避免向用户误报已经走通小米通道。

---

## 31. M0 完成记录

**完成日期**：2026-07-27

### 完成的变更

| 文件 | 变更 |
|---|---|
| `rust/src/clipboard.rs` | 移除 `trim()`（保留原始空白字符）；文本与图片去重状态分离为独立字段；`DefaultHasher` 替换为 SHA-256（跨重启稳定）；图片路径放入 `experimental-image` feature gate（默认关闭）；删除 `set_text()` 误导性 milink 注释；新增 `suppress_content()` 和 `write_and_suppress()`（定时抑制替代 `reset_dedup()`）；持有长期 `arboard::Clipboard` 后端；新增 4 个单元测试 |
| `rust/Cargo.toml` | 新增 `[features]` 段，声明 `experimental-image` feature（默认关闭） |
| `rust/src/continuity/channel.rs` | 模块文档从”真实协议实现”改为”实验性传输原型”；`set_encrypt_key`/`send_message`/`receive_message` 增加 WARNING/EXPERIMENTAL 文档注释；`data_type` 常量标注为未确认假设；`send_raw_frame`/`receive_raw_frame` 标注为已确认握手路径 |
| `rust/src/continuity/wire.rs` | `MessageData` 标注 EXPERIMENTAL 并建议使用 `message::TopicMessage`；`build_send_frames()` 标注 EXPERIMENTAL；`ReceivePipeline` 标注 EXPERIMENTAL 耦合问题；`AdvertisingEncryptor` 限定为 MessageCenter 广告用途；`SignalingHeader`/`TransHeader` 标注实验性质 |
| `rust/src/continuity/transport/mod.rs` | **新文件** — transport 模块声明 |
| `rust/src/continuity/transport/payload.rs` | **新文件** — 已确认 `[module: u8][body]` 编解码（不含 `PayloadModule` 枚举），6 个单元测试 |
| `rust/src/continuity/mod.rs` | 注册 `pub mod transport`；`handle_received_clipboard` 增加反馈抑制注释 |
| `rust/src/c_api.rs` | `cs_write_clipboard` 改用 `write_and_suppress()` 替代 `reset_dedup()` + `set_text()`（消除竞态）；`cs_poll_clipboard` 空文本跳过 DB 写入 |
| `lib/providers/app_state.dart` | 移除 `_lastClipboard` Dart 侧去重；`_xiaomiTransportReady` 固定为 false 并添加注释（须等握手链实现）；新增 `awaiting_trusted_identity` 状态文案；Timer 标注为临时方案 |
| `docs/xiaomi_linux_remaining_implementation.md` | 新增本 M0 完成记录 |

### 偏离计划

无。实施严格按计划执行。

### 测试结果

```
Rust unit tests:     104 passed, 0 failed
Integration tests:    4 passed, 0 failed (lan_sync + netbus_e2e)
Payload tests:        6 passed, 0 failed (新增)
Clipboard tests:      4 passed, 0 failed (新增)
dart analyze:        28 pre-existing warnings, 0 new issues
cargo build --release: OK
```

### 延迟到 M1+ 的已知项目

- `PayloadModule` 枚举（等 native runtime hook 确认数值）
- `XiaomiTransportSession` trait（需真实 transport fixture）
- `ClipboardCoordinator` actor（需要 session 管理）
- Rust 侧剪贴板 actor 线程（当前仍是 Flutter Timer 轮询）
- `AdvertisingEncryptor` 与 AccountPair key 的解耦
- `channel.rs` 中 `send_message`/`receive_message` 的 NetBus 确认

---

## 32. 身份引导与设备识别闭环记录（2026-07-27）

本节记录 M0 之后完成的一次真实 Linux 运行闭环。这里的“闭环”仅指账号凭据、设备证书、云端设备列表与被动 mDNS 识别；不表示可信传输或剪贴板收发已经完成。

### 32.1 真实故障与根因

初始运行表现为：

```text
Xiaomi identity bootstrap failed:
enrol Xiaomi device certificate:
Xiaomi IDM HTTP status 401 (API code 11)
```

反编译 APK 中的错误码表将 `11` 对应为签名无效。对本项目请求算法、Cookie 名称、AES-GCM 封套和签名输入逐项比对后，底层 IDM 算法与 APK 一致。真正问题位于 Flutter 两步验证后的账号流程：

1. 验证码成功后的 `location` 请求可能先在 Cookie jar 中写入一个 `serviceToken`；
2. 随后的 `serviceLoginAuth2` 又返回一组新的 `nonce + ssecurity + location`；
3. 旧代码看到 jar 中已有 `serviceToken`，便直接把旧 token 与新的 `ssecurity` 一起保存；
4. IDM 使用 `ssecurity` 派生会话密钥并校验请求签名，因此混合凭据稳定触发 401/code 11。

安全诊断仅比较字段存在性、长度和 API 数字错误码，没有输出 token、账号 ID、请求体、响应体、证书或私钥。使用同一个本地 `passToken` 获取一组同轮次凭据后，`lv2Cert` 实测返回 HTTP 200、业务 code 0，确认根因不是 IDM 加密实现，而是凭据配对错误。

### 32.2 Flutter 登录修复

文件：`lib/screens/login_screen.dart`

当前两步验证后流程为：

1. 完成 `identity/auth/verifyPhone` 或 `verifyEmail`；
2. 跟随验证响应的受限 Xiaomi HTTPS location，保留验证会话 Cookie；
3. 明确删除 jar 中可能属于上一轮交换的 `serviceToken`；
4. 重新调用 `serviceLoginAuth2`；
5. 如果该响应缺少 `location`，只允许再调用一次 `serviceLogin` 获取完整交换；
6. 必须同时得到非空 `nonce`、`ssecurity`、`location`、`userId`、`cUserId`；
7. 使用 `Uri.replace(queryParameters: ...)` 安全追加 `clientSign` 与 `_userIdNeedEncrypt=true`；
8. 再次删除旧 `serviceToken`，通过手动重定向客户端兑换本轮 location；
9. 只读取这次兑换写入 jar 的 `serviceToken`；
10. 将它与本轮 `ssecurity` 一起交给 native 层持久化。

已删除两个不安全的快捷分支：

- “jar 中已有 `serviceToken` 就直接保存”；
- `serviceLogin` 未返回完整交换时，拿任意 jar token 与 fallback `ssecurity` 拼接。

账号/STS 跳转继续使用精确 allowlist：

```text
https://account.xiaomi.com
https://sts-idm.api.io.mi.com
```

不接受 HTTP、后缀匹配或形如 `sts-idm.api.io.mi.com.evil.example` 的主机。

### 32.3 Rust 自动刷新实现

#### `rust/src/continuity/xiaomi_http.rs`

新增内部类型化 HTTP 错误，仅保留：

```rust
status: u16
api_code: Option<i64>
```

响应 body、message、Cookie、表单和请求头均不进入错误链。以下错误被分类为可刷新认证错误：

| HTTP | API code | 处理 |
|---:|---:|---|
| 401 | 2 | token 无效，允许一次刷新 |
| 401 | 3 | token 过期，允许一次刷新 |
| 401 | 11 | 签名无效/凭据不配对，允许一次刷新 |
| 其他 | 任意 | 不自动刷新，原错误返回 |

#### `rust/src/xiaomi_account.rs`

`refresh_token()` 使用现有账号的 `passToken + userId` 请求：

```text
GET https://account.xiaomi.com/pass/serviceLogin
sid=miconnect&_json=true&_locale=zh_CN
```

然后：

- 解析 Xiaomi `&&&START&&&` 前缀；
- 同时接受数字或字符串形式的 `nonce`/`userId`；
- 从同一响应读取 `ssecurity` 与 `location`；
- 使用编码后的 `clientSign` 兑换新 `serviceToken`；
- 手动处理最多五次受限 HTTPS 重定向；
- 正确保留 Base64 Cookie 末尾的 `=`；
- 拒绝空字段和账号 `userId` 变化；
- 不在任何日志或 FFI 返回值中暴露凭据。

#### `rust/src/continuity/bootstrap.rs`

身份 bootstrap 现在支持一个有界恢复过程：

```text
load/create profile
  -> load/create P-256 identity
  -> enrol lv2 + lv3
       -> 若 401/code 2|3|11：refresh credential -> retry once
  -> pullDeviceInfo
       -> 若之前未刷新且出现 401/code 2|3|11：refresh -> retry once
  -> persist cloud cache
  -> return optional refreshed credential
```

刷新不会循环；重试仍失败时直接失败关闭。证书只有在 lv2 与 lv3 都成功后才作为完整链落盘。

#### `rust/src/c_api.rs`

bootstrap 成功返回新凭据时：

1. 验证其 `sid` 和全部必需字段；
2. 序列化并覆盖 SQLite `kv_store.xiaomi_credential`；
3. 更新进程内 credential；
4. 最后才把 native 状态标记为 identity ready。

`credential_update: Mutex<()>` 串行化交互式登录安装与后台 bootstrap 完成，防止较旧的后台刷新覆盖较新的用户登录。bootstrap generation 继续淘汰陈旧 worker 的状态回写。

#### `lib/providers/app_state.dart`

新增可见阶段：

```text
refreshing_credential -> 小米登录凭据已失效，正在安全刷新
```

### 32.4 真实运行验收结果

在 2026-07-27 的 Linux 图形会话中完成以下验证：

| 验收项 | 结果 |
|---|---|
| 旧混合凭据复现 401/code 11 | 通过 |
| `passToken` 自动刷新 | 通过 |
| lv2 证书申请 | 通过 |
| lv3/设备叶子证书申请 | 通过 |
| identity 文件权限 | `0600` |
| profile 文件权限 | `0600` |
| cloud cache 文件权限 | `0600` |
| 新凭据写回 SQLite | 通过 |
| 冷启动复用新凭据 | 通过 |
| 冷启动重新拉取云端设备 | 通过 |
| 本次云端缓存记录数 | 6（环境瞬时值） |
| 本次局域网 Lyra 发现数 | 2（环境瞬时值） |
| Flutter runtime errors | 0 |
| Rust 全量单元测试 | 109 passed |
| Flutter tests | passed |

持久化 identity 的结构检查为：P-256 私钥 32 字节（hex 长度 64）、未压缩公钥 65 字节（hex 长度 130），并同时存在非空 level-2 与 level-3 PEM。文档不记录 PEM、私钥、UID、DID、IP、设备名或剪贴板内容。

### 32.5 当前能力边界（必须如实显示）

| 能力 | 当前状态 |
|---|---|
| 小米账号登录/两步验证 | 已实现并修复凭据配对 |
| 过期/错配凭据自动恢复 | 已实现，一次有界刷新 |
| Linux 稳定设备 profile | 已实现 |
| P-256 CSR、lv2/lv3 证书 | 已实现并真机/真账号验证 |
| 同账号云端设备列表 | 已实现，只读缓存 |
| `_lyra-mdns._udp.local.` 被动发现 | 已实现并发现真实设备 |
| 发现设备的可信身份 | **未建立**；当前仍为 `unknown` |
| 与设备的连接状态 | **未连接**；当前仍为 `not_connected` |
| AccountPair/Auth codec | 已有单元测试实现，尚未接入真实 transport session |
| Linux 云端 `updateDevice` | 未启用，缺少可靠 native `deviceInfo` 生成证据 |
| NetBus/MessageCenter 承载 | 未实现，是当前 P0 阻塞项 |
| 手机 -> Linux 剪贴板 | 未实现 |
| Linux -> 手机剪贴板 | 未实现 |

因此当前 UI 的正确语义是：

```text
设备证书已就绪，等待小米设备受信连接
```

不能显示“通道已连接”或“可同步剪贴板”。`_xiaomiTransportReady` 继续固定为 false 是正确的失败关闭行为。

### 32.6 后续最短实现路径

1. **固定真实承载 fixture**：从当前 APK/native 版本采集 NetBus classic/remote 的连接建立、service ID、logical channel 和 payload module 实际字节。
2. **实现 `XiaomiTransportSession`**：将连接生命周期、分片、超时、收发队列与密码学状态隔离，不让 UI 或 clipboard 层直接操作 socket。
3. **接入首次 AccountPair**：用本地 lv2/lv3 链验证手机证书，并将认证后的 peer DID/公钥原子写入 `trusted-peers.json`。
4. **接入可信 Auth 重连**：已有 peer 必须先通过 Auth，再运行 AccountPair4 更新会话状态；任何账号、证书或 transcript 不匹配都关闭连接。
5. **完成 AdvKey 双向同步**：只接受认证 session 提供的 remote key，绝不能从 mDNS TXT 或云端未认证记录导入。
6. **恢复 MessageCenter 外层**：确认广告加密使用的 key 方向、source DID、topic/module 与 ACK 行为。
7. **实现 `ClipboardCoordinator`**：Rust actor 统一处理本地监听、远端写入、去重、回环抑制、超时与多 peer 发布。
8. **最后启用 UI ready**：只有 transport + authentication + AdvKey + MessageCenter + 实际收发全部通过，才允许 `_xiaomiTransportReady = true`。

### 32.7 故障排查速查

| 现象 | 优先检查 |
|---|---|
| `HTTP 401 (API code 11)` | `serviceToken` 与 `ssecurity` 是否来自同一 serviceLogin 交换 |
| `Xiaomi response is missing nonce` | 解析器是否同时接受 JSON number/string |
| `Xiaomi passToken is unavailable` | 旧登录记录是否保存 passToken；需要重新登录 |
| `response did not set serviceToken` | STS location、clientSign 编码、精确 redirect allowlist、Set-Cookie 聚合 |
| 证书 ready 但没有发现设备 | 同一局域网、mDNS 组播、VPN/TUN、手机互联广播状态 |
| 已发现但 `unknown/not_connected` | 这是 transport/可信握手未实现，不是证书失败 |
| 点击发送提示未就绪 | 预期失败关闭；不能绕过身份和会话状态直接发包 |

安全检查命令只能输出存在性、权限、数量和长度，禁止直接 `cat` identity、SQLite credential 或 cloud `deviceInfo`。
