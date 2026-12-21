# 小米连续性 / Mi Connect 互操作笔记

> 线路不变量与反回归规范：[`xiaomi_continuity_wire_invariants.md`](xiaomi_continuity_wire_invariants.md)

本文记录本仓库在 Linux 实现过程中反推得到的协议事实。文档刻意不包含小米账号
令牌、设备 ID、广播密钥、剪贴板内容以及其他运行时机密。

## 适用范围与安全边界

本实现让账号所有人把自己的 Linux 机器作为一台小米连续性 PC 加入网络。它不会从
Android 系统镜像中导入凭据、不会绕过小米账号所有权、也不会接受未认证的对端。
未知扩展与未验证身份一律按失败关闭处理。

## 已验证的组成

### 设备发现

- 小米设备通过 mDNS/UDP 广播 `_lyra-mdns._udp.local.`。
- 发现只是观测信号。已发现的对端在证书握手成功之前一律不可信。
- `AppData` 中的短账号哈希只用于在展示或发起连接之前丢弃其他账号的局域网广播；
  它不是认证凭据。
- 短剪贴板消息以 MessageCenter 广播记录的形式走静态 `topic_id = 2`
  （`UNIVERSAL_CLIPBOARD_TOPIC_ID`）。长剪贴板与文件负载通过 Universal Clipboard
  Channel API 拉取（我们这侧是 `pcmanager:universalClipboard`，Android 侧是
  `com.milink.service:universalClipboard`），而不是走独立的 NetBus `shared_channel`
  业务。

### 账号与设备身份

- Passport service ID：`miconnect`。
- Linux 以小米通用 PC 身份注册：`deviceType = 4`。
- 证书密钥为 P-256（`prime256v1`）。
- 叶子 CSR 主题：`CN=lyra.<pairwiseUid>.<didB64>.<deviceType>[.<ability>]`，
  其中 `pairwiseUid = Base64UrlNoPad(SHA256(cloudDid || rawAccountUid))`、
  `didB64 = Base64UrlNoPad(SHA256(DeviceId))`。
- CSR 签名：ECDSA + SHA-256。
- `didHash` 是小米的硬件身份哈希，不是云端 DID。
- 身份密钥材料以私有文件权限持久化。运行时不保留云端设备索引。

#### Passport 凭据配对与刷新

`serviceToken` 与 `ssecurity` 构成一对密码学凭据，**必须**来自同一次
`serviceLogin`/STS 交换。特别是：二次验证重定向可能先把一个 `serviceToken` cookie
写进 cookie jar，而之后某次 `serviceLoginAuth2` 响应才给出新的 `ssecurity`。把这两个
值配对使用会使 IDM 签名失效，服务端返回 HTTP 401 与 API code `11`。

因此已实现的登录/刷新规则是：

1. 保留完成二次验证所需的账号会话 cookie；
2. 在兑换新返回的 `location` 之前，丢弃任何已存在的 `serviceToken`；
3. 计算 `clientSign = Base64(SHA1("nonce=<nonce>&<ssecurity>"))`；
4. 只跟随 host 恰好是 `account.xiaomi.com` 或 `sts-idm.api.io.mi.com` 的 HTTPS 重定向；
5. 只接受在跟随该已签名 location 过程中设置的 `serviceToken`；
6. 把该 token 与同一响应中的 `ssecurity` 一起持久化。

小米账号 JSON 的标量类型并不稳定：`nonce`、有时还有 `userId`，既可能是 JSON 字符串
也可能是 JSON 整数。解析器必须同时支持两种形态，且不得把布尔或复合值做隐式转换。

当加密 IDM 请求返回 HTTP 401 且 API code 为 `2`、`3` 或 `11` 时，Linux bootstrap 可以
使用保存的 `passToken` 与 `userId` 做**一次**有界刷新，把失败操作重试一次，并且只有在
bootstrap 成功之后才持久化替换后的凭据。刷新后的响应如果 `userId` 与已安装账号不一致，
必须拒绝。

### 加密的小米 HTTP 传输

- API 源站：`https://idm.api.io.mi.com`。
- 请求 nonce 为 12 字节：8 字节随机数 + 以分钟为单位的 epoch 时间（大端 32 位整数），
  然后 Base64 编码。
- 会话密钥为 `SHA256(base64decode(ssecurity) || nonceRaw)`。
- JSON 请求数据使用 AES-256-GCM 与随机 12 字节 nonce，编码为
  `Base64(nonce || ciphertext || 16-byte tag)`。
- 表单字段：`_nonce`、`signature`、`rc4_hash__`、`data`。
- Cookie 字段：`cUserId`、`serviceToken`。
- 证书相关路由使用 SHA-1 请求签名；设备管理相关路由使用 SHA-256 请求签名。

证书路由：

- `/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert`
- `/app/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert`

设备管理路由：

- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/updateDevice`
- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/pullDeviceInfo`
- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/deleteDevice`

### Linux 运行时验证（2026-07-27）

当前构建使用账号所有人本机已有的登录状态验证，全程未打印或导出任何凭据、证书、密钥、
设备 ID、IP 地址或剪贴板内容：

- 先前混合配对的凭据复现了 HTTP 401 / API code `11`；
- 原生 bootstrap 识别该错误，通过 `passToken` 刷新了 `miconnect` 凭据并重试证书注册；
- 小米二级与三级证书均已注册并持久化；
- 冷启动成功复用了持久化的替换凭据，且没有拉取或保存云端设备列表；
- 被动发现丢弃了短账号哈希与已注册账号不匹配的广播；
- 本轮测试中被动 `_lyra-mdns._udp.local.` 发现观测到两台本地设备；
- 原生客户端未报告运行时异常。

这验证了账号身份、证书注册、凭据持久化与被动设备识别。它**尚不**验证可信
AccountPair/Auth 会话、NetBus/MessageCenter 传输或实际剪贴板投递。

### 分帧

信令头为 16 字节：

- magic：`ff 00 ff 10`
- packet ID：大端 u32
- counter：大端 u32
- payload length：大端 u16
- fragment index：u8
- fragment count：u8

传输头为 4 字节：

- byte 0：`0x01 | ((type & 0x1f) << 3)`
- byte 1：`0x04`
- bytes 2..3：总长度，大端 u16

### 基础密钥协商

外层 `HandshakeFrame` 字段：

- field 1：握手实现类型
- field 2：握手消息族
- field 8：KeyAgree 负载

KeyAgree 的实现类型为 `5`、族为 `6`、cipher 为 `2`、基础协议为 `0x20`，公钥为 65 字节
未压缩 P-256 点。

流程：

1. ClientNotify
2. ServerNotify
3. ClientFinished
4. ServerFinished

原始共享密钥是 P-256 ECDH。会话密钥是对原始密钥做 HKDF-SHA256，context 为
`clientRandom || serverRandom`，salt 为：

```
5ed5a3f836f6b54f7b1efad02714d5177b8a1f0f19e369cc0be8d98ba6297317
```

ServerFinished 用 AES-256-GCM 认证精确标记 `key agree handshake finished`。

### 同账号 AccountPair

同账号配对参数：

- 外层实现类型：`2`
- 外层族：`4`（`ACCOUNT_PAIR`）
- AccountPair protobuf 负载：外层 field `6`
- cipher：`8`
- protocol：`0x10`
- 基础认证类型：同账号（`4`）

流程为 ClientNotify、ServerNotify、ClientFinished、ServerFinished。

双方都使用临时 P-256 ECDH。`AccountCredMessage` 有五个字节字段：

1. 叶子证书 DER
2. ECDSA/SHA-256 DER 签名
3. 可选扩展凭据
4. 可选扩展凭据
5. 可选 IoT 证书

Linux 基线路径拒绝非空的第 3-5 字段。签名原文固定为
`senderEphemeralPublic || receiverEphemeralPublic`。凭据序列化后，直接用原始 ECDH
密钥按小米标准 AES-GCM 封套 `nonce || ciphertext || tag` 加密。

最终会话密钥与 D2D 会话密钥使用 HKDF-SHA256，salt 为
`329bfc53393655d75ab08398ca9191effaa337f2e0beb573b1f9a3d015576480`，context 为
`clientRandom || serverRandom`。

ClientFinished：

- field 1：加密后的客户端 AccountCredMessage
- field 2：可选的私有握手数据，用最终会话密钥加密

ServerFinished：

- field 1：AES-GCM(final key, `rawECDH || serverEphemeralPublic`)
- field 2：可选的私有握手数据，用最终会话密钥加密

对端叶子证书只有在下列条件全部成立时才被接受：其 ECDSA 签名可用本地已注册的小米二级
证书验证、有效期当前有效、公钥与证书凭据签名一致、且主体是期望的
`lyra.<pairwiseUid>.<didB64>.<deviceType>[.<ability>]` 形态且 pairwise UID 相同；
`idm.` 主体一律拒绝（并在注册迁移阶段重签）。

### MessageCenter 广播加密

广播加密封套：

- byte 0：明文广播类型
- bytes 1..2：2 字节 IV
- bytes 3..6：4 字节截断 AES-GCM tag
- bytes 7..：密文
- AAD 为空

32 字节 `adv_key` 随机生成，并通过可信的 SyncFrame / ReplySyncFrame 消息分发。它不由
UID 派生。

### Universal Clipboard 负载

- service：`universalClipboard`
- topic：静态 `topic_id = 2`（`UNIVERSAL_CLIPBOARD_TOPIC_ID`）；帧内不携带
  `topic.name`。动态 topic 使用 `topic_id = 0xFE` 并在 `baseData` 中带名称
  （`notifi_trans` 就是这样寻址的）。
- base byte 0：`(sequence << 1) | advanced`
- MIME 值：文本 `0xec`、HTML `0xed`、位图 `0xee`、文本+HTML `0xef`
- 最大条目数：7（`MAX_BASE_ITEMS`）
- 单条文本直接作为 UTF-8 扩展数据
- 多条目使用重复的小端 `(index:u32, length:u32, data)`
- 多条目扩展上限：2048 字节（`MAX_MULTI_EXTEND_BYTES`）
- 内联文本上限：16000 字节（`INLINE_TEXT_LIMIT_BYTES`）——超过后发布方会置高级通道位
  并留空 `extendData`
- 单条直接文本发布上限：20480 字节（`ADVANCED_TEXT_THRESHOLD_BYTES`）
- 序列号范围：编码器 `0..=127`（`MAX_SEQUENCE_ID = 127`）

> **实现差异（已知）**：读取侧在 `services::clipboard::history` 中把请求的序列号
> clamp 到 `0..=126`，因此请求序列 `127` 会被按 `126` 提供。编码器与读取侧在区间顶端
> 不一致；改动任何一侧之前先用真机抓包确认。

已核验的 MIME 表（索引对照 `com.milink.service` 17.2.4.1 的 `MimeUtils.mMimeMap`，
核验日期 2026-08-12；字节值等于该 MIME 字符串在其 `LinkedHashMap` 中的插入序，
对应 `getMimeCodeFromString` / `getMimeStringFromCode`）：

| Index | MIME | | Index | MIME |
|------:|---|------:|----|
| `0x00` | `application/octet-stream` | `0x9A` | `image/ief` |
| `0x0B` | `application/pdf` | `0x9B` | `image/jpeg` |
| `0x12` | `application/zip` | `0x9C` | `image/pcx` |
| `0x13` | `application/vnd.android.package-archive` | `0x9D` | `image/png` |
| `0x97` | `image/bmp` | `0x9E` | `image/svg+xml` |
| `0x98` | `image/gif` | `0x9F` | `image/tiff` |
| `0x99` | `image/ico` | `0xD8` | `video/3gpp` |
| `0xD9` | `video/dl` | `0xE3` | `video/x-ms-asf` |
| `0xDA` | `video/dv` | `0xE4` | `video/x-ms-wm` |
| `0xDB` | `video/fli` | `0xE5` | `video/x-ms-wmv` |
| `0xDC` | `video/m4v` | `0xE6` | `video/x-ms-wmx` |
| `0xDD` | `video/mpeg` | `0xE7` | `video/x-ms-wvx` |
| `0xDE` | `video/mp4` | `0xE8` | `video/x-msvideo` |
| `0xDF` | `video/quicktime` | `0xE9` | `video/x-sgi-movie` |
| `0xE0` | `video/vnd.mpegurl` | `0xEC` | `text/universal` |
| `0xE1` | `video/x-la-asf` | `0xED` | `text/universal-html` |
| `0xE2` | `video/x-mng` | `0xEE` | `image/universal-bmp` |
| `0xEF` | `text/universal-both-text-html` | `0xF1` | `image/heic` |
| `0xF0` | `image/*` | `0xF2` | `image/heif` |

该表没有 `video/webm` 与 `video/x-matroska` 条目；这两种类型在手机上同样回退为
`application/octet-stream`。

高级 protobuf 封套字段：

1. messageType
2. requestTextContent
3. requestFileInfo
4. responseTextContent
5. responseFileInfo
6. requestFileContent
7. responseFileContent
8. requestThumbnailInfo
9. responseThumbnailInfo

### `ChannelUserInfo.system_data` —— 抓包与实现对照

`channel_rpc::client` 发送的这段 `system_data` 共 29 字节：

```
0..=1   0x01, 0x00              header version (u16 BE = 1)
2..=3   0xFF, 0xFF              magic / mask (u16 BE = 0xFFFF)
4..=7   0x00, 0x00, 0x00, 0x15  TLV body length (u32 BE = 21)
8..=9   0x00, 0x03              TLV tag 0x0003 (device type)
10..=13 0x00, 0x00, 0x00, 0x00  TLV length
14..=15 0x00, 0x04              value: device_type = 4 (PC)
16..=17 0x00, 0x00              flags / padding
18      0xFF                    capability mask
19..=20 0x00, 0x00              reserved
21..=22 0x06, 0x00              TLV tag (channel feature)
23..=26 0x01, 0x00, 0x00, 0x00  length
27..=28 0x01, 0x01              value
```

> **实现与抓包差异（字节 13）**：旧抓包在偏移 `10..=13` 记录的是
> `0x00 0x00 0x00 0x02`（TLV 长度 = 2），而当前代码发送
> `0x00 0x00 0x00 0x00`（长度 = 0）。其余字节全部一致，且真机已接受当前码流，
> 说明这个 tag 的长度字段在手机侧显然未被校验。没有新的真机抓包前，不要「修正」
> 任何一侧；先把结果记录在此。

## 仍待确认 / 待演进边界

> 注：早期列在此处的 NetBus 物理/逻辑连接前导、`AuthType4 → AccountPairType4` 握手链、`AdvKey` 交换以及 MessageCenter 端到端剪贴板同步均已完成逆向验证并落地生产（详见 [`docs/modules/01_clipboard_sync.md`](modules/01_clipboard_sync.md) 与 [`docs/modules/04_discovery_and_auth.md`](modules/04_discovery_and_auth.md)）。当前仅剩以下边界待进一步扩展：

- 安全调用云端 `updateDevice` 所需的完整 `deviceInfo` 负载生成规则：当前客户端只拉取并缓存云端下发的不透明记录，不自行拼装上传。
- 纯 BLE GATT 剪贴板长文本拉取在更多 HyperOS 机型与 Linux BlueZ 后端上的实机覆盖验证。
- Windows `wlanapi` 作为 Legacy STA 加入手机 Wi-Fi Direct Group Owner（GO）的端到端跨网互传实机验证。
- `miHandoff`（应用接续）、`synergy`（键鼠共享）、`cameraPreviewService`（跨端相机）、`relayPhoneCall`（通话流转）与 `networkRelay`（网络协同）的完整业务层协议闭环。

## 手机发起的连接流程（2026-07-31 在真机 HyperOS 上验证）

来自 Xiaomi 13 与 Xiaomi 17（HyperOS）的实机抓包 + 手机 logcat 证据：

### 物理层
- 手机会缓存我们广播的 `wifi_lan1` 链路地址，并在我们监听器重启后**持续重试**陈旧的
  端口（`physical conn timeout` 16006）。要获得可靠入站会话，必须使用**固定**监听端口
  + 每会话 socket 的 SO_REUSEADDR（响应必须从广播的那个端口发出，手机丢弃来自其他源
  端口的响应）。
- 手机在其约 30 秒的发现周期里重新合并我们的 mDNS 广播，并且只有当 TrustedDeviceInfo
  的 state version 变化时才会排队一个新的设备信息同步任务
  （`PushSyncTaskInner "remove old task and retry new"`）。每约 30 秒用新的 state version
  重新注册广播，既能刷新手机缓存，也能重置它的重试退避（`retry_delay` 指数增长，
  多次失败后可达 656100 ms）。

### 手机发起的 DeviceAuth（首次接触 / 可信 Auth）
1. 手机通过 KCP 连接，并把它的 Auth-4 首包嵌在物理 sync-info 里
   （`LogiConnSyncInfoFrame`：trust_level=16、device_key=0、service_name="00150323"、
   field8 = 明文 `AuthHandshake`，携带手机的 D2D key index）。
2. 服务端应答：对等的明文 SyncInfo（trust_level **必须**是 16，而不是 40——共享账号取值
   会被拒绝）+ Auth ServerNotify。
3. 手机的客户端 Auth 完成（`ClientAuthHandler::OnDeviceAuthFinished success`），随后手机
   打开一条**新的**逻辑连接（全新 logi_conn_id、相同的本地/远端网络 id），并以
   `AuthHandshake` 帧发送 AccountPair 续接，携带它后续 D2D 快速连接要复用的 key index。
   服务端必须采用新的连接 id 并更新其记录的 peer key index。
4. 如果服务端不响应 AccountPair 续接，手机会以 `15033` = "logical conn remote confirm
   timeout" 中止。
5. 整条链完成后，手机在已采用的连接上发送 channel Request；服务端回 Response；手机 ack
   （ResponseAck），逻辑通道即连接建立。

### 手机发起的快速连接
- 手机发送 `LogiConnSyncInfoFrame`，其中 `device_key` = 它为我们保存的 D2D key index，
  `encrypted_cred`（用该密钥封装的设备凭据）与 `field8`（加密的 channel Request）。
  服务端必须用匹配的已存密钥解密。
- 手机在**客户端侧** Auth 一完成就立即持久化其 D2D 密钥（即使服务端的 AccountPair 阶段
  失败），并在后续快速连接中复用该密钥。因此服务端除了最终 AccountPair 密钥之外，
  还要记录 Auth 阶段的会话密钥（连同 AccountPair 续接给出的 peer key index）。
- 对于我们没有对应密钥的快速请求，应以明文 DeviceAuth 式的对等 SyncInfo 应答，让手机的
  客户端回到全新 DeviceAuth，而不是超时。

### universalClipboard 的接收侧门禁（为什么发送可能被静默丢弃）
`UniversalClipDataReceiver.processMessageData(deviceId, messageData)` 在
`NetworkingManager.getTrustedDeviceInfo(deviceId)` 为空（或不同 region）时会直接丢弃
该次发布。只有当手机自己在已认证通道上的设备信息同步合并了我们的
`TrustedDeviceInfoFrame` 之后，它才会创建那条完整记录（含 adv_key、build_region、
device_type）。仅靠 mDNS 发现只能得到不完整记录。因此在手机接受 Linux 发起的通道上
发出的剪贴板发布之前，Linux 必须至少完成一次由手机发起的已认证会话。

### 错误码
- 16006："physical conn timeout" —— 广播端口陈旧，或响应来自不同源端口。
- 15033："logical conn remote confirm timeout" —— 服务端未响应 channel/AccountPair 确认。
- 15035 系列：P2P/热点冲突（channel confirm 错误码）。

### TrustedDeviceInfo 中的业务服务（2026-08-01 验证）

手机的设备信息记录携带 `business_services`（TrustedDeviceInfoFrame 第 14 字段），
在一台 HyperOS 手机上共 42 条。条目结构（由真实交换恢复）：

```
BusinessServiceInfoFrame {
  1: service_name   (string)
  2: package_name   (string)
  3: service_data   (bytes, e.g. [0x01] for universalClipboard)
  4: flag           (optional varint)
}
```

只有当已合并记录在「对端类型对应包名」下包含 `universalClipboard` 时，手机的
UniversalClipboardService 才会把对端视为剪贴板目标：Android 设备用
`com.milink.service`，PC 用 `pcmanager`。因此 Linux PC 必须在它发送的**每一个**
TrustedDeviceInfoFrame 中（双向都算）至少包含：

```
{ service_name: "universalClipboard", package_name: "pcmanager",
  service_data: [1] }
```

这样手机的过滤器判定（`pcmanager:universalClipboard`）才会命中，其
UniversalClipboardService 才会向 PC 开通道（观测到
`LogiConnClient::RequestConnection ... service_name=pcmanager:universalClipboard`）。

手机的业务服务记录还带 `sync_cloud` 与 `trusted_types` 字段；服务映射本身来自设备信息
合并（仅靠 AppData 0x26 TLV 对 PC 不会填充该映射）。

### 监听器持久化要求

失败之后，手机 SyncManager 的重试间隔会增长到约 11 分钟（`retry_delay=656100`），
并在反复失败后耗尽同步任务（"no need retry"）。一个短命 KCP 监听器若在退避期间广播
消失，就再也见不到这台手机。入站监听器必须长期在线，并每约 30 秒用新的 state version
重新注册 Lyra 广播，使手机的合并与同步任务重新激活。

### 设备信息合并的接受条件（2026-08-01 验证）

在下列条件**全部**满足之后，手机合并了我们的 TrustedDeviceInfoInner（观测到
`PrintServicesInfo`，其中 `key=pcmanager:universalClipboard, app_name='pcmanager',
service_data='01'`），其 UniversalClipboardService 也报告我们在线
（`onServiceOnline:BusinessServiceInfo{universalClipboard, pcmanager, [1]}`）：

1. TrustedDeviceInfoFrame 中的 `business_services` 已填充（至少
   `{universalClipboard, pcmanager, [1]}`）。
2. 入站服务在通道连接后主动推送自己的设备信息 REQUEST（`send_initial_networking`），
   完成双向交换（手机的 SyncManager 才会合并我们的记录）。
3. TrustedDeviceInfoFrame 的 `kcp_port` 与 `ip` 字段已填充：手机通道层据此解析对端地址；
   空值会让它的通道请求以 15011（"logical conn no device link addr"）失败。
4. 对等 SyncInfo 回显的是对端 REQUEST 的服务名（不是 sync-info 的），且请求校验同时
   接受 `00150323` 与 `pcmanager:universalClipboard`。

### 通道层地址解析（已解决）

手机的 `UniversalClipboardService`（`Client.java` / `ClientChannelManager.java`）用
`trustedDeviceInfo.getDeviceId()` 开通道，而 NetBus 用 8 位大写十六进制的发现设备 ID
（`device_id_short_hex`）解析该值。`TrustedDeviceInfoFrame.device_id`（tag 3）与
`PhysConn` 的 `DeviceInfo.device_id` 都必须携带这个 8 位大写十六进制 ID
（`profile.device_id_short_hex()`）且 `device_type = 4`（`PC`）。早期在
`TrustedDeviceInfoFrame` 里发送 36 字符 UUID，导致手机
`LogiConnClient::RequestConnection` 查不到 mDNS 的 `wifi_lan1` 链路地址
（`15011 "logical conn no device link addr"`）。

### Auth 与 AccountPair 阶段的 D2D 密钥持久化（已解决）

在手机发起的 `DeviceAuth`（`Auth4 -> AccountPair4`）过程中，手机的
`ClientAuthHandler::OnDeviceAuthFinished` 在 `Auth` 完成时立即持久化 Auth 阶段会话密钥。
入站服务在 `handle_client_payload` 走完 `WaitAuthClientFinished` 后立刻记录该 Auth 阶段
会话密钥（把 Auth 阶段的 `peer_key_index` 与随后 `AccountPair` 的 `peer_key_index`
分开保存），并在快速连接解密时对该对端所有已存 `D2dKeyRecord` 做回退尝试。

## Linux 侧已建模的业务服务（2026-10）

下列业务服务从 `com.milink.service` 与 `com.miui.mishare.connectivity` 恢复，并在
`src/services` 下建模。剪贴板、MiShare、`notifi_trans`、`ringfind`、`deviceprofile`、
`shared_channel`、messenger、handoff、KV sync、AI actions 以及投屏/镜像信令都已接入
运行时；后面章节会标注少数仅作参考笔记的表面。

### 旧版 PC MiShare HTTP API（`file_transfer::pc_http`）

从 `com.miui.mishare.connectivity.pc.send.b` / `g` 与 `p079n1.a` 恢复：

| 请求 | 方法 | 必需参数 | 应答 |
| --- | --- | --- | --- |
| `/api/1.0/fileinfo` | GET | `user`、`task` | `{status:0,version:"1",data:[{name,size,id,md5,type}]}` |
| `/api/1.0/file` | GET | `user`、`task`、`id` | 文件字节，带 `content-disposition: attachment;filename=…` |
| `/api/1.0/report` | POST | `user`、`task` | `{status:0,data:{action:0,…}}`；请求体 `{code,id,cur,total,…}` |
| `/api/1.0/taskcomplete` | POST | `user`、`task` | `{status:0,data:{action,nexttaskid,nexttaskfilecnt}}` |
| `/api/1.0/fileverify` | POST | `user`、`task` | `{status:0}` 或 `status:9`（md5 不匹配） |

状态码（`p079n1.a`）：0 成功、1 HTTP 方法错误、2 缺少必要信息、3 user 或 task 错误
（HTTP 404）、4 权限拒绝、5 文件已打开、6 文件不存在（404）、7 文件操作失败、
8 用户取消（404）、9 md5 校验失败（HTTP 200）。第二个并发任务会被以 `127` 拒绝，
与 `b.java` 一致。POST 体是 `model.e<T>` 封套 `{status, data:{…}}`（report 的
`data.code` = 2/3/4/5/8，verify 为 `data:{id,md5}`，complete 使用封套的 `status`）。
`fileinfo` 是扁平结构：`{status, version, data:[…]}`。

Netty 推送端点（`D1/l.java`）：`/download?taskId=…`（文件字节）、
`/thumbnail?taskId=…`（`application/octet-stream`）。`/websocket` 是 RFC 6455，
使用 **action/ack 文本帧**而非 JSON：发送侧发
`action:<seq>:<name>?<json>`（`versionNegotiation`、`sendRequest`、`status`），
PC 发 `ack:<seq>:<name>?<json>`。客户端 `status.type`：1 = 已完成、2 = 错误、
3 = 已取消；服务端对每个客户端 action 都回 ACK。

拉取方向遵循 `pc.receive.e`：fileinfo → file → report → fileverify → taskcomplete。

### MiShare 控制帧策略

`FileSendRequest`（tag 1）、`PreCheck`（9）、`SendVerify`（11）、
`CancelResponse.session_count`（4）与 `BackgroundWait`（15）都会查询进程级
`TransferPolicy`，因此宿主可以回「忙」（`127`）、超时（`5`）或拒绝，而不是无脑接受。

### `notifi_trans`（通知流转）

具名 MessageCenter topic（`0xFE` 动态记录，名称在 `baseData` 中）。负载是 Gson 序列化的
`MessageEntity{className, methodName, data}`；方法有
`sub`/`un_sub`/`query`/`exc_key`/`ack_key`/`handle`/`trans`。
`app_list` 条目是 `SubscriptionAppInfo{packageName, firstInstallTime}` 对象。
`sub_callback`/`un_sub_callback`/`query_callback` 使用 `methodName="result"` 并携带
`data={code, result:[…]}`（query 结果条目为 `{packageName}`）。`key_callback` 成功时
`methodName="success"`，数据为 `data={result:{encryptionKey, encryptionNumber}}`；
失败时 `methodName="error"`，数据为 `{code, error}`。`ack_key`、`handle`、`trans` 是
fire-and-forget，且 `handle`/`trans` 携带 `NotificationMessage`
（category/content/title/packageName/deviceName/senderDeviceId/targetDeviceId/
notificationId/notificationKey/verifyCode/timestamp…）。支持 BLE 的对端会发送空的
`baseData` 与 `msgDataType=1`（SUPPORT_LINK），由分片重组器处理。

接收侧的原生握手是 `exc_key → key_callback(success) → ack_key → sub → sub_callback
→ query`。ACK 与订阅发布使用不同的 topic 序列号。当 HyperOS 正在弹通知授权对话框时，
可能收到 code `-2` 的 `key_callback(error)`；需保留有界重试窗口，使用户授权后握手能继续。
code `-1` 表示功能开关关闭。订阅是否生效必须**逐应用**判断：未安装的包可能返回 `-20001`，
而同一响应中已安装的应用仍以 code `1` 成功。

通知字段可能混用明文元数据与 Base64 AES-256-GCM 封套；承载它的 D2D 会话已独立认证。
密钥按已认证设备 ID（而非显示名）索引，并在该对端最后一条路由关闭时丢弃。常规诊断
绝不打印密钥或通知正文。2026-11-03 在一台 HyperOS 4 的 K90 Pro Max 上验证：手机授权、
订阅以及 Linux 侧接收 QQ 通知均成功。这不代表支持所有应用或所有手机构建。

### `shared_channel` 各类业务

`shared_channel`（`ServerChannelOptions(48)`) 把负载分发给已注册的业务。在线上
（`SharedChannelImpl.java`）中，`resolvePacket` 会在 `Packet.fromBytes(data)` 之前
前置 1 字节 caller ID（`1` = `headset`、`2` = `deviceprofile`、`3` = `ringfind`、
`4` = `headsetResponse`、`5` = `deviceprofileResponse`、`6` = `ringfindResponse`、
`7` = `open_note`、`8` = `open_camera_sharing`），而 `buildIntent` 会剥掉 `data[0]`
再填充 `EXTRA_SHARE_CHANNEL_DATA`。已确认的业务负载（caller ID 之后）：

* **deviceprofile**（ServiceType 128）：请求 `[0x00, serviceType]`，
  响应 `[0x01, serviceType, battery, chargingState, 0, 0, 0, 0, 0, 0]`
  （Android 在 `serviceType & 0x80` 置位时为 10 字节；4 字节与 10 字节两种形态都被接受）。
  `InitialSync` 会带超时门禁调用方。
* **ringfind**：start/stop/getStatus 命令字节加状态码（100 响铃中/已开始、
  101 空闲/已停止、300 失败、301 焦点丢失、302 超时、303 中断、304 停止服务；
  `STOP_SERVICE` 静默停止，不回响应包）。

### 通道资源锁与虚拟粘贴

`ResourceLockManager` 复刻 `RequireChannelLockTask`（5 秒超时、每设备
`universalClipboard` 资源、撤销通知）。`VirtualPasteEvent` 在既有 channel RPC 上拉取
远端历史条目，超时 20 秒，带 start/progress/finish 回调。
`ThumbnailSyncController` 串行化远端缩略图列表同步（每设备同时一个、队列容量 256、
WLAN/P2P 内联、BLE 走后台）。

### Messenger、handoff、KV sync、AI actions

* `CrossDeviceMessenger`（`miMessenger`）：`Packet{protoVersion, fromDevice,
  timestamp, category, seqId, type, responseCode, content}`，带分类路由。
* `miHandoff`：`MessagePacket{path, message_data}`，承载 start-task、start-cast、
  cast-result、link-info、transfer-result 与 state-data 负载。
* `DistDatabaseService`：分布式 KV `Packet`/`SyncData`，带 last-write-wins 墓碑与
  每设备 watermark。
* `aiAction`：aiot-spec-v3 URN（`start/stop-mirror-cast`、
  `start-scan-mirror-device`、`start/stop-audio-cast`、`start-scan-audio-device`），
  JSON 结果为 `{status,msg[,devices]}`。
* MIUI+ 能力项 `pc=mpa`（音频到 PC）只在接入音频接收端时才宣告。手机侧 MiPlay 音频传输
  （`MiPlayAudioService` 中的 `CMD_TYPE_*`/`DATATYPE_*`）是另一套协议；本地接收端是宿主
  PCM sink，action 报告真实绑定结果而不是猜测成功的返回值。
* 投屏（`MiPlay` / `Lyra`）：手机侧 `com.milink.service` 通过 NetBus URN `"00070727"`（TLV
  tag `0x27`）发现 22 字节位打包 `LyraAdvCommand`（`cmd=15`、`deviceType=3`）与 `wlanMac`
  扩展 JSON，再建立 `com.milink.service:miplayService` 通道交换双层 JSON 信令（`type=1`
  设备信息、`type=4` 验证确认、`type=2` 请求显示、`type=3` 手机上报 RTSP 端口 `7236`、
  `type=5` 绑定完成确认、`type=6` 旋转比例通知）。媒体面由桌面端 `MiPlayCastSink` 作为
  WFD RTSP 1.0 客户端连接手机 `WifiDisplaySource` 完成 M1–M7 握手，通过
  `RTP/AVP/TCP;interleaved=0-1`（或 UDP）接收 RTP 包并经 `MpegTsDemuxer` 解复用
  188 字节 MPEG-2 TS（PAT/PMT/PES）提取 H.264/HEVC Annex-B 视频帧与 ADTS AAC/PCM 音频帧。
* 跨屏输入（`SynergyController`/`MiuiSynergySdk`）是 Android Binder 服务，反编译 APK 中
  没有局域网线格式。Linux 侧的输入注入 API（uinput）仅属宿主侧，未注册为互联服务。
* Lyra 团队升级会话会把 `/session.json` 持久化，记录 dispatcher 与 handler 角色
  （`session://mi.com/team_upgrade`）。

### IDM RPC 通道（**本仓库未实现**）

`AppRpcChannel` 的 TCP（1）与 CoAP（3）**在此未实现**：没有 `continuity::idm` 模块、
没有 CoAP 栈、也没有 RMI 解码器。下面的说明是留给未来实现的参考资料——`AppRpcChannel`
会承载带 `Uri-Path`/`Content-Format` 选项的 RFC 7252 confirmable 请求，而
`RMIBasicDataType` 层会解码 Boolean/Double/Float/Integer/Long/String 包装并按 method id
分发。MPP（2）是小米私有协议，没有公开的帧格式。

本地网卡分类（`transport::local_medium`）把 Linux 网卡名映射为 `MediumType` 位
（WLAN/ETHERNET/USB/P2P/CELLULAR/REMOTE），使广播的介质掩码反映宿主实际能力，
而不是假设一定有 Wi-Fi。

### 硬件受限或超出范围的表面

* AirDrop（`sharop/awdl`）：需要 `xos0` AWDL 接口、channel 149 与 Apple 的 TLS/plist
  端点。Linux 没有 AWDL；若要等价能力只能另做 AFP/AirDrop 桥接。
* NFC 一碰传（`UnionT3T`/`UnionT4T` HCE）：需要支持主机卡模拟的 NFC 控制器。
* UWB / BLE 通道探测测距：需要 UWB 硬件；相关常量与 `Endpoint` 字段只建模、从不填充。
* DFS 数据通道（**未实现**）：本仓库没有 `services::dfs` 模块，因此 `SambaUserInfo`
  协商、`smb://` 共享模型与 `NoDataChannel` 列表结果都只是参考笔记。访问远端文件还额外
  需要一套面向手机 Samba 共享的 SMB2 栈。
* ANCS 通知源与小米云中继分别需要可穿戴配对 / 云端会话。
* Android AppFunction 端点（`MiLink*AppFunctions`）是没有线协议的 Binder 服务；
  Linux 侧改为通过 JSON 服务 API 暴露相同操作。
