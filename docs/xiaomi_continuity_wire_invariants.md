# 小米连续性 / HyperOS 线路不变量与反回归规范

> **目的**：权威的协议与字节级不变量规范，来源于 `decompiled/com.xiaomi.mi_connect_service`（`libmicontinuity.so`）、`decompiled/com.milink.service` 与 `decompiled/com.miui.mishare.connectivity`，并在 HyperOS 2（Xiaomi 13）与 HyperOS 3（Xiaomi 17）真机上验证。
>
> **规则**：下文每个字段、常量与序列规则都由手机侧原生 C++（`libmicontinuity.so`）或 Java/Kotlin（`com.milink.service`）强制执行。**改动任何取值前必须**先核验本规范列出的全部调用方。

---

## 1. 设备身份与 `device_type` 不变量

### 1.1 小米电脑身份固定为 `4`（`PC`），不能改成 `21`（`OTHER_PC`）

可选的[局域网接收端](modules/02_mishare_file_transfer.md#小米电脑双身份局域网接收)用独立设备 ID 和类型 21 的证书单独建链，只声明互传发现服务。禁止复用类型 4 的设备标识、认证库或已有会话。启用副身份不改变主身份的下列字段。

选择[其他电脑主身份](modules/15_other_pc_identity.md)时，先停止副实例，再由主实例使用同一账号的类型 21 档案。此时证书、mDNS、物理握手和可信信息均使用 21，介质限定为 WLAN，可信同步的 `medium_types` 仍为 0。剪贴板和远程文件的真机兼容性需独立验证。

[自定义身份组合](modules/16_identity_routing.md)按各自的证书类型生成物理帧与可信信息。副身份只在 WLAN 上独立认证，不能继承主身份的蓝牙地址、直连能力或通道租约。收件身份负责互传发现声明，出站请求使用发件身份的线路与认证会话。

下表限定电脑兼容路径。平板兼容将 BLE 编码和可信声明改为 2，mDNS 和物理帧沿用证书类型 4。独立 MacBook 的证书、物理帧、可信声明及通道设备类型均为 14，可信信息 `os_type=5`。只有互传使用对应平台 5。MacBook 的静态参考、离线回环和待验项目见[模块 13](modules/13_macbook_identity.md)，不沿用下表的电脑真机结论。

| 字段 / 位置 | 必须取值 | 手机侧强制者 | 使用 `21`（`0x15`）的后果 |
|---|---|---|---|
| `X.509` 叶子 CSR 主题（`interconnect-core/src/identity/cert_enrol.rs`） | `CN=lyra.<uidHash>.<did>.4` | `IConnectionAuth::CheckDeviceCred`（`libmicontinuity.so`） | 证书链主体/类型不匹配 |
| `PhysConnSyncDeviceInfoRequestFrame.device_info.device_type` | `4` | `PhysConnServerHandler::OnPhysConnConnected` | 手机把物理链路对端记为 `OTHER_PC`（`21`） |
| `TrustedDeviceInfoFrame.device_type`（`sync/mod.rs`、`inbound/identity.rs`、`outbound/helpers.rs`） | `4` | `FilterHelper.java:56-64` 与 `SharedChannelImpl.java:990` | `SharedChannelImpl` 按 `device_type in (1, 2, 4, 16777280)` 过滤 `onServiceOnline`；`21` 被静默丢弃，导致 `activeSharedServices.get(deviceId) == null`，`shared_channel`（响铃查找）永久挂起 |
| `ChannelUserInfo.system_data` 的字节 `[14..=15]`（`channel_rpc/client.rs`） | `0x00, 0x04` | `ChannelServerHandler::HandleServerConnect` | `ConfirmInfoV2` 中平台/设备类型不匹配 |
| BLE `0x038F` 广播 Tag 5 与当前 `0xFCC0` 固定头格式（`ble_proto/advertisement.rs`） | `4`（`0x038F` 为 `0x45`；`0xFCC0` 为 `bytes[2]`） | `XiaomiBleAdvertisement` 解析器 | 手机忽略 PC 广播 |

### 1.2 `device_id` 与 `device_id_short` 格式（8 位大写十六进制）

| 字段 | 格式 | 示例 | 原因 |
|---|---|---|---|
| `DeviceInfo.device_id`（位于 `PhysConnSyncDeviceInfoRequestFrame`） | 8 位大写十六进制（4 字节） | `"442F39E7"` | 手机 `NetBus` 用这个 8 位十六进制 ID 索引物理连接 |
| `TrustedDeviceInfoFrame.device_id`（tag 3） | 8 位大写十六进制（4 字节） | `"442F39E7"` | 必须与 `DeviceInfo.device_id` 一致，`SharedChannelImpl.activeSharedServices`（`NetworkingManager.getDeviceId()`）与 `NetBus`（`createChannel`）才能解析到同一个键；不一致会导致错误 `15011`（`logical conn no device link addr`） |
| `TrustedDeviceInfoFrame.device_id_short`（tag 4） | 8 位大写十六进制 = `SHA256(device_id)` 的前 4 字节（`profile.device_id_short_hex()`） | `"442F39E7"` | 供 `DeviceUtils::ToShortDid`（`libmicontinuity.so`）做短 ID 索引；它**不是** 6 字符前缀 |

> **关键（`libmicontinuity.so` 中 `DevRepo` 的缓存行为）**：
> 原生 `DeviceUtils::Merge` 会就地更新 `device_name`、`state_version`、`business_services`、`ip`、`ssid` 与 `kcp_port`，但**不会**就地覆盖已有 `DevRepo` 条目上的 `device_type`。
> - 如果手机曾缓存了错误的 `device_type`（例如 `21`），只有先发 `build_device_offline_notify`（`SyncCommand::ChangeNotify = 3, change_type = 7`）、再发 `build_device_info_sync`（`SyncCommand::SyncDeviceInfo = 1, sync_type = 1`）才能驱逐并重建该 `DevRepo` 条目。
> - **绝不**在常规周期轮询中、在 `DeviceInfoExchange::Request` 处理器内、或在 `send_ringfind_command_inner` / `send_mishare_file_inner` 里发送 `build_device_offline_notify`，因为它会在手机上触发异步 `onServiceOffline`（`SharedChannelImpl.activeSharedServices.remove(deviceId)`），与通道确认过程竞争。
> - 例外：仅允许在本地引擎优雅停止/登出/身份切换的 teardown 阶段（`stop.is_stopped()`）且会话曾同步过设备信息时，向即将关闭的 WLAN `MessageCenter` 根线路发送一次 `build_device_offline_notify`，帮助丢弃 mDNS 组播的网络环境立即下线并清理旧缓存。

### 1.3 `TrustedDeviceInfoFrame.medium_types` 必须恒为 `0`，mDNS TXT `MediumType` 必须为单枚举

| 字段 / 位置 | 必须取值 | 对端原生强制者（`libmicontinuity.so` / `micontinuity_sdk`） | 违反后果 |
|---|---|---|---|
| `TrustedDeviceInfoFrame.medium_types`（tag 21，`SyncDeviceInfo` / `ReplySyncDeviceInfo`） | `0` | `FromPb` 直接 OR 进 `TrustedDeviceInfoInner.medium_types_`，随后 `DeviceInfoProcessor::GetDeviceInfo` 按真实传输连接追加实际介质（WLAN `128` / BLE `2`）；离线时 `RepoImpl::RemoveOfflineDevice` 仅在 `medium_types_ == 0` 时移除设备 | 填入 `2`（BLE）或 `32`（P2P）等未建链介质后，WLAN 断开仅清除 `128`，残留幽灵介质使 `IsEmpty` 为假，设备永久滞留为 `online: true, connectionType: "non_wlan"` |
| `TrustedDeviceInfoFrame.online_codes`（tag 17） | 子介质键集合 `[2, 256, 8192, 16384]`（对齐 `OfflineAssistantManager::Startup`） | `OfflineAssistantManager` 按子介质索引在线码 | 混入 `32`（`WIFI_P2P`）或 `128`（组位）与原生表不一致 |
| `_lyra-mdns._udp.local.` TXT `MediumType` | 单个接口枚举 `"256"`（`wifi_lan1`） | `DiscoveryPlatformMdns::OnDeviceFound` / `OnDeviceLost` 用精确枚举表校验 `atoi("MediumType=")` | 传入位掩码（如 `258` / `290`）校验失败并被清零为未知介质 `0`，破坏发现/下线与 `OfflineAssistant` 子介质匹配 |

- Wi-Fi Direct（P2P）能力声明位于物理层 `PhysConnSyncDeviceInfoRequestFrame`（`PhysicalDeviceInfo.wifi_capabilities` 与 `network_infos` 中的 medium `32`）以及逻辑层 `LogiConnRequestFrame(request_conn_type = 32)` + `ServerQuery`，**绝不**写入 `TrustedDeviceInfoFrame.medium_types` 或 mDNS `MediumType`。
- `build_device_info_sync` 与 `build_device_info_reply` 编码出口强制拒绝任何非零 `medium_types`；`build_device_offline_notify`（`change_type = 7`）单独在内层 `dev.medium_types` 上写入 `256 | 128 | 32 | 2` 全量驱逐掩码。

---

## 2. `ChannelUserInfo.system_data` 字节布局（`channel_rpc/client.rs`）

**绝不**把字节 `[7]`（`0x15` = 21 字节负载长度）与 `device_type`（`21`）混淆！

```text
Offset  Hex Bytes                 Meaning
------  ------------------------  ---------------------------------------------------------------
0..=1   0x01, 0x00                SystemData header version (u16 BE = 1)
2..=3   0xFF, 0xFF                SystemData magic / mask (u16 BE = 0xFFFF)
4..=7   0x00, 0x00, 0x00, 0x15    Total TLV body length in bytes (u32 BE = 0x15 = 21 bytes!)
                                  *** DO NOT CHANGE 0x15 TO 0x04! ***
8..=9   0x00, 0x03                TLV Tag 0x0003 (DeviceType)
10..=13 0x00, 0x00, 0x00, 0x02    TLV Length (u32 BE = 2 bytes)   <-- 见下方差异说明
14..=15 0x00, 0x04                TLV Value: device_type = 4 (PC)  <-- 这里才是 device_type = 4!
16..=17 0x00, 0x00                Flags / padding
18      0xFF                      Capability mask
19..=20 0x00, 0x00                Reserved
21..=22 0x06, 0x00                TLV Tag (Channel feature)
23..=26 0x01, 0x00, 0x00, 0x00    Length
27..=28 0x01, 0x01                Value
```

- 总切片长度 = `8`（头）+ `21`（`0x15` 主体）= `29` 字节。上表是电脑样本。MacBook 仅将偏移 14、15 的设备类型写为大端 `00 0E`，保留长度与其他字段。
- 把字节 `[7]` 从 `0x15` 改成任何其他值都会破坏 `ChannelServerHandler::HandleServerConnect`（`libmicontinuity.so`）里的 `SystemData` 解析，导致 `Xiaomi 17` 静默丢弃该代理通道上后续所有 `EXTERNAL_DATA` 包。

> **实现差异 / 抓包与代码不一致（字节 13）**
>
> 上表是**抓包参考**：偏移 `10..=13` 读到的是 `0x00 0x00 0x00 0x02`（TLV 长度 2）。当前代码
> （`channel_rpc::client::connection_private_data_with_proxy_type`）在这些偏移发送的是
> `0x00 0x00 0x00 0x00`——字节 `13` 是 `0x00` 而不是 `0x02`。其余字节全部一致，且真机接受了
> 当前码流，说明 tag `0x0003` 的长度字段在手机侧并未校验。
>
> 不要单方面改写这条不变量：先在目标 HyperOS 构建上从真实会话抓取该码流，再同时更新表格与代码。

---

## 3. `LogiConnSyncInfoFrame.encrypted_cred` 封套不变量

### 3.1 必须是 `TrustedGroupInfoFrame`，绝不能是裸 `CredentialFeatureFrame`

在 `libmicontinuity.so` 中：
- `LogiStateResponseIdle::HandleReceiveConnectData`（`0x5a9bb0`）用 D2D 会话密钥解密 `LogiConnSyncInfoFrame.encrypted_cred`（tag 6），并把明文交给 `IConnectionAuth::CheckDeviceCred`（`0x748cf4`）。
- `IConnectionAuth::CheckDeviceCred` 按 **`MiConnectProto.TrustedGroupInfoFrame`** 解析该明文：

```protobuf
message TrustedGroupInfoFrame {
  uint32 trusted_types = 1;            // Bitmask: 1 = SAME_ACCOUNT, 2 = TRUST_GROUP, 8 = SHARED_ACCOUNT
  bytes  p2p_group_credential = 2;
  bytes  same_account_credential = 3;  // Serialized CredentialFeatureFrame (tag 1 = 3, tag 4 = CertificateCredentialFrame)
  bytes  reserved_credential = 4;
  bytes  shared_account_credential = 5;
}
```

### 3.2 直接传裸 `CredentialFeatureFrame` 会怎样
`build_same_account_certificate_credential(id)` 返回的是内层 **`CredentialFeatureFrame`**（`tag 1 = 3`、`tag 4 = CertificateCredentialFrame`）：
- 若把该内层 `CredentialFeatureFrame` 直接加密进 `LogiConnSyncInfoFrame.encrypted_cred` 而不套 `TrustedGroupInfoFrame`：
  - Protobuf 会把 `CredentialFeatureFrame.credential_type`（`tag 1 = 3`）解析成 `TrustedGroupInfoFrame.trusted_types = 3`，
  - 把 `CredentialFeatureFrame.certificate`（`tag 4`）解析成 `TrustedGroupInfoFrame.reserved_credential`（`tag 4`），
  - **`TrustedGroupInfoFrame.same_account_credential`（`tag 3`）为空（`""`）！**
- `IConnectionAuth::CheckDeviceCred` 失败（`auth reuse failed: cred check failed`），导致：
  1. `local_id = 1` 上的快速连接 D2D 密钥复用失败，退回缓慢的四步 `SameAccount DeviceAuth` 握手；
  2. 次级逻辑路由（`local_id = 2`，`com.milink.service:shared_channel`）在 `ChannelServer::HandleConfirmRequired`（`0x65432c`）处失败，返回 **`LogiConnResponse.status = 52019`（`"channel mismatch trust_level"`）**。

### 3.3 强制构造方式
所有构造 `local_cred` 与 `local_device_info` 的调用方（`src/runtime/sync/{ble_inbound/, mishare.rs, ringfind.rs}`）必须遵循：
1. `raw_cred = build_same_account_certificate_credential(id)`（内层 `CredentialFeatureFrame`）。
2. `local_cred`（用于 `LogiConnSyncInfoFrame.encrypted_cred`）= `TrustedGroupInfoFrame { trusted_types: SAME_ACCOUNT_TRUSTED_TYPE (1), same_account_credential: raw_cred.clone(), ..Default::default() }.encode_to_vec()`。
3. `local_device_info`（用于 `TrustedDeviceInfoFrame`）= `build_local_trusted_device_info(id, raw_cred)`（它把 `raw_cred` 包进 `TrustedDeviceInfoFrame.trusted_group`）。

---

## 4. NetBus 物理与逻辑通道状态机不变量

### 4.1 `PhysConn` 的 `InitialConnectedState` 重入（`libmicontinuity.so` `0x5dc04c`）
- BLE GATT 连接首次建立时，手机的 `PhysConnServerHandler` 处于 `InitialResponseSyncDeviceInfoState`，接受 `PhysConnFrameType::SyncDeviceInfoRequest`（`frame_type = 1`），回复 `SyncDeviceInfoResponse`（`frame_type = 2`），随后转入 **`InitialConnectedState`**。
- 只要 BLE 链路保持连接，`PhysConnServerHandler` 就停留在 `InitialConnectedState`。
- 在 `InitialConnectedState::OnReceiveData`（`0x5dc04c..0x5dc058`）中：
  ```armasm
  ldr w2, [x27, #20]   ; w2 = PhysConnFrame.frame_type
  sub w8, w2, #3       ; only frame_type 3..10 handled
  cmp w8, #7
  b.hi 0x5dc238        ; frame_type == 1 (SyncDeviceInfoRequest) is IGNORED!
  ```
- **不变量**：通过 BLE GATT 发出 `PhysConnSyncDeviceInfoRequestFrame` 后，如果 `SyncDeviceInfoResponse`（`frame_type = 2`）在 `450ms` 内没有到达（因为 BLE 链路活跃时 `PhysConn` 已处于 `InitialConnectedState`），客户端**必须**立即改为发送逻辑 `LogiConnSyncInfoFrame`（`TRANS_DATA_TYPE_LOGICAL_PROTOCOL = 2`）。

### 4.2 逻辑通道 ID（`logi_conn_id`）必须每次会话全新
- **绝不**为 `logi_conn_id_mc` 或 `logi_conn_id` 使用硬编码常量（如 `200`/`201` 或 `210`/`211`）。
- 每个 GATT 会话都必须生成全新的随机 `u32`（`OsRng.next_u32() & 0x7FFF_FFFF`，`> 100`），见 `src/services/{clipboard,file_transfer,ringfind}/ble_gatt.rs` 与公共 `continuity/netbus/routes.rs`。复用硬编码的 `logi_conn_id` 会与手机 `LogiConnManager` 中的历史会话冲突。

### 4.3 多路由 `LogiConnFrame` 分发（`local_id` 与 `remote_id`）
在 `MiConnectProto.LogiConnFrame` 中：
- `local_id`（tag 1）是**发送方**的逻辑通道 ID。
- `remote_id`（tag 2）是**接收方**的逻辑通道 ID（对端初始 `LogiConnSyncInfoFrame` 在还不知道我们 `local_id` 时为 `0`；在 `LogiConnResponse` 上等于我们的 `local_id`）。
- `logi_conn_id`（tag 3）是 32 位连接 ID。
- 在一条 BLE GATT 连接上打开两条逻辑路由时（`local_id = 1` 用于 `com.xiaomi.continuity.messagecenter`，`local_id = 2` 用于 `com.milink.service:shared_channel` 或 `com.miui.mishare.connectivity:miShareBasic`）：
  - 判定入站帧属于 `MessageCenter` 的条件是 `open_mc_first && (logi.remote_id == 1 || logi.logi_conn_id == logi_conn_id_mc || (logi.remote_id == 0 && !second_route_requested))`。
  - **绝不**丢弃 `logi.remote_id == 0` 的帧（手机发来的 `LogiConnSyncInfoFrame` 经常是 `remote_id == 0`！）。
  - 只有在 `logi.local_id != 0 && logi.remote_id != 0` 时才更新 `mc_peer_logical_id = logi.local_id as u8` / `peer_logical_id = logi.local_id as u8`。
  - 业务路由收到 `status == 0` 的 `LogiConnResponse` 后，立即置 `sc_confirmed = true`，避免尾随的 `LogiConnSyncInfoFrame` 重新激活重试计时器。

---

## 5. `com.milink.service:shared_channel` 与响铃查找不变量

### 5.1 手机侧 `SharedChannelImpl.confirmChannel` 的前置条件
在 `decompiled/com.milink.service/sources/com/miui/circulate/channel/SharedChannelImpl.java` 中：
1. 当 `mi_connect_service` 收到针对 `"shared_channel"` 的连接请求时（`shared_channel_service_list.xml` 中 `notifyConnect="true"`），`SharedChannelReceiver` 按需启动 `SharedChannelService`（`SharedChannelImpl`）。
2. `SharedChannelImpl.onChannelConfirm` 会检查：
   - `checkSKUwithLocal(deviceId)`：比对 `PropBuildRegion`（`build_region: "cn"`）。`TrustedDeviceInfoFrame.build_region` 必须是 `"cn"`。
   - `f0 f0Var = this.activeSharedServices.get(targetDeviceId)`：当 `TrustedDeviceInfoFrame` 通过 `com.xiaomi.continuity.messagecenter` 同步过来且满足以下条件时由 `onServiceOnline` 填充：
     - `device_type = 4`（`PC`），
     - `business_services` 含 `com.milink.service:shared_channel`（`serviceData = "[1]"`），
     - `trusted_group` 含 `SAME_ACCOUNT_TRUSTED_TYPE`（`1`）。
   - 因此，在 BLE GATT 上（尚无 KCP 会话时），`send_ringfind_command_inner` **必须**先打开 `com.xiaomi.continuity.messagecenter`（`local_id = 1`）并交换 `TrustedDeviceInfoFrame`（`build_device_info_sync` + `build_device_info_reply`），**然后**才打开 `com.milink.service:shared_channel`（`local_id = 2`）。

### 5.2 响铃查找线格式（`CALLER_RINGFIND = 3`，`CALLER_RINGFIND_RESPONSE = 6`）

`shared_channel` 载荷以一个 1 字节 caller ID 开头，由
`shared_channel::protocol::wrap_caller_payload` 添加；其后全部是
`services::ringfind::packet` 中的响铃查找业务帧：

- 字节 `0`：方向 —— `0x00` 请求，`0x01` 响应 / 通知
- 字节 `1`：方法 —— `0x01` `StartRing`、`0x02` `StopRing`、`0x03` `GetStatus`、
  `0x04` `StopService`
- 载荷：
  - 请求：UTF-8 `"user_name/device_name/timestamp"`（`StartRing`）、
    `"timestamp"`（`StopRing`）、空（`GetStatus`）
  - 响应：大端最小长度状态整数（`100` 响铃中/已开始、`101` 空闲/已停止、
    `300` 失败、`301` 音频焦点丢失、`302` 超时、`303` 中断、`304` 停止服务哨兵）

`shared_channel` 上的完整出站帧：`[0x03][0x00][method]["user/device/ts"]`。

**KCP 进程内命令路径**：走 WLAN KCP 时，桌面端向进程内 `XiaomiServiceCommandBus` 投递强类型枚举
`XiaomiServiceCommand::RingFind { target_device_id, start }`，由活跃的 KCP 会话线程消费后，才编码为上文的响铃查找业务帧。

**抓包参考（观测到的入站帧，caller `6`）：**

- `[0x06, 0x01, 0x01, 0x00]` / `[0x06, 0x01, 0x01, 0x64]`：`StartRing` 响应
  （`0` = 已接受，`100` = 响铃中）
- `[0x06, 0x01, 0x04, 0x64]`：通知状态 `100`（`RINGING`）
- `[0x06, 0x01, 0x04, 0x65]` 或 `[0x06, 0x01, 0x04, 0x01, 0x2f]`：通知状态
  `101`（`STOPPED`）或 `303`（`0x012f` = 用户关闭弹窗 / 手机解锁亮屏）
- `[0x06, 0x01, 0x02, 0x00]`：`StopRing` 响应

抓到的通知帧把 `0x04` 放在编解码器期望「方法字节」的位置，因此在新抓包把两者对齐之前，
请把它们当作抓包参考而不是规范布局。

---

## 6. BLE RPA 地址解析与并发不变量

1. **保留已连接的 RPA（`ble_inbound.rs`）**：
   - 小米手机会同时广播 `0xFCC0` 与 `0xFDAA`，并周期性轮换 BLE 可解析私有地址（RPA）。
   - 当收到 `adv.address` 与 `ble_device_addresses[device_id]` 不同的 `0xFCC0` 广播时，先检查现有地址在 BlueZ 中是否处于连接态（`adapter.device(prev).is_connected()`）。绝不能用未连接的地址覆盖正活跃连接的 RPA。
2. **同族 RPA 兜底（`gatt_client/mod.rs`）**：
   - Linux 后端按广播短 ID 关联兄弟地址；若目标提供账号哈希、设备类型，候选也必须一致。名称或系统 `Connected` 状态不能证明设备身份，也不能证明 public 地址当前使用 LE。
   - 随机地址可走 `Device1.Connect()`；public 地址须有小米 BLE 服务数据证据，并通过显式 LE 地址类型的 `Adapter1.ConnectDevice` 建链。该 API 不可用或返回 `AlreadyExists` 时安全失败，允许同设备随机地址兜底，禁止降级到通用 `Device1.Connect()`。参见 [BlueZ Device API](https://bluez.readthedocs.io/en/latest/device-api/) 与 [Adapter API](https://bluez.readthedocs.io/en/latest/adapter-api/)。
3. **互斥与优先级守卫（`GATT_SESSION_MUTEX` 与 `HighPriorityGattGuard`）**：
   - 交互式 BLE GATT 操作（`send_ringfind_command`、`send_mishare_file`）必须先取得 `HighPriorityGattGuard`，再等待 `GATT_SESSION_MUTEX`，使后台剪贴板拉取立即让路。
4. **不要重复下发 WLAN + BLE 响铃（`sync/ringfind.rs`）**：
   - 若 `target_device_id` 在 `connected_xiaomi_devices` 中（存在活跃且已认证的 WLAN KCP 会话），且响铃命令已写入进程内服务命令总线，则**不要**再 spawn 一个重复的 BLE GATT 响铃任务。
5. **BLE 剪贴板长文本拉取必须带广告条目上下文并节流（`sync/ble_inbound.rs`）**：
   - 广播触发的 `RequiresGattPull` 携带 `sequence_id`、`item_id` 与 MIME；代理通道建立后直接发送 `RequestTextContent`。Windows + K60 Pro 实测手机响应 `status=0` 并返回 20,812 字节；不得再断言手机对 BLE 长文本请求一律回 `status=1`。
   - `ResponseOfCreateProxyChannel` 的字段 4 为 `1` 时，真机仍可正常返回正文；不能按 `ResponseOfPeerPort` 的状态码规则拒绝该代理响应。
   - 不带广告条目上下文的 thumbnail 兜底查询可能返回空正文；同一序列两次仍无正文时计入 `ble_long_text_refusals`，这只是拉取结果，不是平台能力失败或对端全面拒绝。
   - 同一设备的广播拉取须限流；空响应或传输失败不得永久封禁可回绕的序列号。
   - WLAN 已送达一个条目不能证明随后收到的 BLE 公告是同一条目，不得仅凭 WLAN 连接或近期投递时间屏蔽 BLE。
   - Windows 扫描同一广播同时包含 `0x038F` 厂商数据和 `0xFCC0` 服务数据时，优先解析后者的剪贴板载荷。
6. **后台自动建链准入（BLE / WLAN）**：
   - 仅原生设备类型 `1`（手机）或 `2`（平板）具备自动建链资格；设备类型缺失或其他值不影响发现及显式业务操作，但不能自动建链。
   - BLE 的短 ID、类型及账号哈希从当前地址的发现记录获取；当前登录账号的已认证广播密钥记录或两字节账号哈希严格匹配仅用于候选筛选，仍须执行应用层认证。拒绝本机、未知地址及过期端点证据（有效期 600 秒；同设备认证信息交换可续期）。周期轮询、广播拉取、重试和强制刷新共用准入。
   - 对端主动终止物理会话（尚未完成正文接收的 `PhysConn DisconnectRequest`）不作为链路闪断立即重试，同设备的后台拉取冷却 120 秒。新广告、RPA 轮换或强制刷新不能绕过冷却。
   - WLAN 缓存端点须属于当前账号并保留认证设备信息中的原生设备类型；缺失类型的旧缓存不再假定为手机，应等待新发现或设备信息交换。以上规则有代码级回归测试，平台连接与配对行为仍待真机验证。
   - BLE 候选地址表仅由已准入发现写入，失效即清理；读取者仍复核账号代次与端点有效性，候选不等于认证路由。现有已认证连接的地址不得因未经认证的新广告被替换。
   - 设备发现、缓存合并、元数据更新以设备 ID 为键。名称仅用于展示或无歧义的显式目标查询。MiShare 默认目标及远程文件自动连接与 WLAN 使用同一设备类型白名单，不能凭缓存或 `default` 构造目标。
   - 所有 GATT 客户端共用主动断开错误类型；不把 `PhysConn DisconnectRequest` 当传输错误重连。Linux RSSI / Connected 兜底属性轮询对所有设备使用 10 秒间隔，每次查询都更新时间戳，ServiceData / ManufacturerData 更新仍即时处理。
7. **GATT 入站认证与类型不变量**：
   - `gatt_auth.rs` 只为当前账号已认证的对端建立逻辑路由绑定。业务正文必须通过 D2D 消息认证或当前账号可信广告密钥校验；只有绑定路由的 Networking 控制帧允许原生明文形式。剪贴板静态主题的来源取自认证的设备身份，不允许裸正文回退。
   - 原生设备类型映射集中在 `continuity/device_type.rs`：`2` 是平板，`3` 是电视；发现标签、业务来源标签和自动建链能力从同一映射派生。

---

## 7. 原生 `libmicontinuity.so` 错误码参考（`52001..52025`）

> **来源：原生外部库。** 下表帮助解读手机日志及 `LogiConnResponse.status`。
> 本仓库仅在已认证的 MiShare 同网回退策略中主动使用 `52020`，适用条件见第 11 节。

| 错误码 | 十六进制 | `libmicontinuity.so` 官方字符串 | 根本原因 |
|---:|---|---|---|
| `52001` | `0xCB21` | `"channel invalid data"` | 通道帧中的 protobuf 格式错误 |
| `52005` | `0xCB25` | `"channel server conflict"` | 服务端重复注册 |
| `52007` | `0xCB27` | `"channel not connected"` | 发送负载前通道已关闭 |
| `52011` | `0xCB2B` | `"tunnel session error"` | TCP/KCP socket 隧道被对端关闭 |
| `52014` | `0xCB2E` | `"channel destroy manually"` | 对端调用了 `destroyChannel` |
| `52015` | `0xCB2F` | `"channel not init"` | `ChannelManager` 未初始化 |
| `52016` | `0xCB30` | `"channel remove server"` | 服务端注销了监听器 |
| `52017` | `0xCB31` | `"channel invalid service"` | 服务名不在 `proxy_server_map` 或 `server_map` 中 |
| `52018` | `0xCB32` | `"channel invalid key"` | 密钥派生 / 安全密钥不匹配 |
| `52019` | `0xCB33` | `"channel mismatch trust_level"` | `LogiConnSyncInfoFrame.encrypted_cred` 未通过 `CheckDeviceCred`（例如没有包进 `TrustedGroupInfoFrame`），或 `server_record.trust_level < info.trust_level` |
| `52020` | `0xCB34` | `"channel not support"` | 不支持的通道类型 |
| `52021` | `0xCB35` | `"channel msg too big"` | 负载超过通道上限 |
| `52022` | `0xCB36` | `"channel not support remote connection"` | 不支持远程连接标志 |
| `52023` | `0xCB37` | `"channel not support wifi aware connection"` | SDK 不支持 Wi-Fi Aware |
| `52024` | `0xCB38` | `"channel not support tcp tunnel"` | SDK 不支持 TCP 隧道 |
| `52025` | `0xCB39` | `"channel not support udp tunnel"` | SDK 不支持 UDP 隧道 |

## 8. MiShare 入站 P2P 角色与 WLAN 配置

已核对 `com.xiaomi.mi_connect_service` 6.0.456.10 的 arm64 `libmicontinuity.so`：
`ConnMediumsProtocol::ConvertToPb` 位于 `0x5d2da8`，
`P2pRolePairInfo::ToString` 位于 `0x5f4a80`，对应 protobuf 序列化器位于 `0x61ab00`。

`LogiConnP2pRolePairInfo` 的字段 5–8 是网卡类型和链路模式：

| Tag | 原生字段名 | 单网卡 GC:GO 配置 |
|---|---|---|
| 5 | `c_network_card_type` | 0 |
| 6 | `c_link_trans_mode` | 1 |
| 7 | `s_network_card_type` | 0 |
| 8 | `s_link_trans_mode` | 1 |

频率应写入 `ConnectMediumClientConfig.frequency`。角色类型 1 表示 `gc:go`，
应答只声明后端支持的客户端角色，沿用对端优先级；旧查询没有角色组合列表时不能凭空添加，
也不能把其 `role_select_type=0` 改为 1。

`ConnectMediumClientConfig` 的字段 5 是不透明配置 `wlan_info`。
原生序列化器 `0x61a6d4` 引用字段名 `0x1507ad`，
`ConvertFromPb`（`0x5d4b2c`）将其复制到上限 4096 字节的缓冲区。
当前没有可提供的原生厂商 WLAN 配置，应保留空字符串；客户端 IP 仅写入
`LogiConnClientIntroductionFrame.ip_addr`。

2026-11-09，REDMI K90 Pro Max / HyperOS 4，互传组件 5.4.4_20261023_1950：
手机系统分享仍可能在同一局域网请求 `miLyraShareTransfer` 的 medium 32。
修正以上字段后，电脑同时连接网线、Wi-Fi 并开启蓝牙时，已实测弹出确认并完成图片接收，
传输后恢复原 Wi-Fi。此结果不代表无 Wi-Fi 场景也已验证。

## 9. 入站 UDP 回复保留被联系的 IP 与端口

手机固定通告中的 KCP 端点。Linux 通配监听器若另建通配套接字再 `connect(peer)`，
内核会按路由选取源地址；双网卡同网时可能与通告地址不同，导致手机丢弃回复。

IPv4 通配监听器应通过 `IP_PKTINFO` 取得报文联系的本机地址，
每个已接受会话绑定该地址及原监听端口后再连接对端，不修改系统路由。
回归测试以 `127.0.0.2`、`127.0.0.3` 为目标，模拟回复默认选择 `127.0.0.1` 的情况，
覆盖一次性接收和多个并存会话；这些测试需要允许本地 UDP 的环境。

## 10. 持久化端点不能覆盖实时 mDNS

`ble-wlan-endpoints.json` 在手机服务重启后可能仍保留已关闭的 KCP 端口。
出站管理器可将其作为回退候选，不能写回 `ContinuityDiscovery` 冒充实时观测，
也不能依据空缓存或跨网段缓存删除实时端点。

对大小写无关的同一设备 ID，可用的实时 mDNS IPv4 KCP 端点优先于 BLE 缓存。
没有可用实时端点时仍保留缓存；一个设备的实时记录不能屏蔽其他设备的缓存。
手机通告端口变化应立即生效，无需清除账号凭据或等待缓存过期。

## 11. 已认证的系统分享优先使用现有局域网

本节的同网试探仅适用于兼容配置。MacBook 互传直接请求 WLAN 128，不依赖 `52020` 或 Express 回退。任何身份显式禁止互传切网时，宿主策略优先于 `MISHARE_P2P=always`，包括物理根请求、子路由、BLE 和实际驱动入组。

HyperOS 4 互传组件的 `J1.q$a$a.onChannelCreateFailed` 支持在 P2P 失败后重试 WLAN。
默认仅对完整服务名 `com.miui.mishare.connectivity:miLyraShareTransfer` 的 medium 32 请求，
当已认证控制连接的本机地址、通告 KCP 地址均属于物理 LAN 接口，
且各接口的实际子网掩码均覆盖手机地址时，可回复 `52020`（`channel not support`），
让手机立即建立 medium 128 路由。`MISHARE_P2P=always` 强制升级时不执行此策略。

拒绝仅针对 P2P 子路由，保留父级 MessageCenter 会话和现有的文件接收界面及确认策略；
接口未知、覆盖网络、通告端点不可用、跨子网或其他服务均不适用。
其中 `pcmanager:miLyraShareTransfer` 在自动模式下默认使用电脑模式的 `26009` 同网试探。
后台可通过 `MISHARE_PCMANAGER_LAN_PROBE=15035` 或 `26013` 切换实验码，显式设置 `26009` 保持默认行为；
设置为 `0`、空值或未知值时关闭试探。试探仅拒绝该次升级，须发送带指定状态码的加密 `LogiConnResponse`，保留父会话。不能以断开父会话、清除 P2P 能力位或发送 `ServerQuery` 代替。

小米互传 5.5.1 在电脑模式先请求 `P2P_ONLY`。2026-12-28 [同网收件实测](modules/02_mishare_file_transfer.md#小米电脑身份的同网接收实测)中，`26009`、`15035`、`26013` 分别原样到达手机失败回调，触发同一业务重新申请 WLAN 128 并成功接收。旧开关值 `1` 仍对应 `52020`，不属于该版本 `pcmanager` 的三个回退码。其他版本是否重试须独立验证。

这里的常量含义必须保持分开：`connectMediumType=2` 是 BLE，`32` 是 Wi-Fi Direct，`128` 是现有 WLAN；`P2P_ONLY` 是只申请 P2P，`P2P_PREFER` 才是允许通用资源裁决回到 WLAN 的策略。类型 4（小米电脑）使用 `pcmanager` 和 `P2P_ONLY`，类型 21（其他电脑）静态路径首次选择 WLAN，类型 14（MacBook）使用独立的 `com.xiaomi.hyperConnect` 线路。类型 21 的完整互联兼容性仍待真机验证。

2026-12-28 的成功应答对照实验在类型 4 上直接返回 `LogiConnResponse.status=0`，并省略全部 P2P 升级帧。手机仍进入 `kMediumUpgradeAsClient`，约 15 秒后报 `15006 timeout`，没有调用 `wlanConnect()`、没有出现 `mediumType=128`，文件没有落盘。两次有效分享结果一致，原 WLAN 连接在 782 次采样中没有变化。因此，类型 4 不能通过“接受 32 但继续复用 WLAN”实现收件。

2026-11-09，REDMI K90 Pro Max / HyperOS 4 同网实测：原先约 15 秒后回落 WLAN；
启用此策略后下一条 WLAN 请求间隔 23 ms，308 ms 后请求启动接收确认进程。
用户观察到约 3 秒显示弹窗，并确认图片传输完成。进程启动时间不等同于桌面显示时间。
