# 模块 02：小米互传与隔空投送 (`MiShare`)

> 文档状态：已跑通验证（生产可用）
> 核心协议服务：`com.xiaomi.mirror:CrossFileShare` / `miShareBasic` GATT
> 涉及关键源码：
> - `src/services/file_transfer/protocol.rs`：`MiShareFileSendProtocol` 信封、`MiShareFileSendRequest`、Express TLV 帧编解码与 SHA-256 校验
> - `src/services/file_transfer/engine/`：双向传输引擎（`mod.rs` 状态与分块、`inbound_tcp.rs` 入站监听、`outbound_express.rs` Express 通道、`outbound_kcp.rs` Continuity KCP 通道）
> - `src/runtime/sync/mishare.rs`：路由调度器（KCP → Express TCP → BLE GATT；P2P KCP 为 GATT 内升级）
> - `src/bluetooth/gatt_client/mishare_gatt.rs`：BLE GATT 流式分块传输与 ATT WriteRequest 硬件确认流控
> - `src/platform/wifi_p2p.rs`：NetworkManager 瞬态 Wi-Fi P2P Group Owner 热点握手与连接守卫，以及「局域网优先」的升级策略判定
> - `src/gpui_app/views/mishare.rs`：主工作台设备卡片、拖拽投送与历史列表视图
> - `src/gpui_app/views/mishare_window/`：入站接收确认窗 (`confirm_window.rs`)，支持进程内直接弹出与独立子进程回退

---

## 1. 业务全景与路由拓扑

小米互传（MiShare / 隔空投送）支持电脑（Linux / Windows）与小米手机/平板之间的大文件互投。路由是**顺序尝试**，不是三路并发竞速：

```mermaid
graph TD
    Start[用户发起文件投送] --> KCP[一级: 局域网 KCP<br/>com.miui.mishare.connectivity:miShareBasic]
    KCP -->|成功| Done[continuity_kcp]
    KCP -->|失败| Express{已知对端 IP?}
    Express -->|是| TCP[二级: ExpressChannel TCP<br/>TlvExpressFrame 握手 + Streamlet]
    TCP -->|成功| Done2[express_channel]
    TCP -->|失败| BLE
    Express -->|否| BLE[三级: BLE GATT 代理通道]
    BLE -->|channel_desc = Wi-Fi 直连| P2P[GATT 内升级为 P2P KCP]
    P2P --> Done3[continuity_p2p_kcp]
    BLE -->|普通 GATT 流| Done4[continuity_ble_gatt]
```

### 通道定义与端口

1. **Wi-Fi KCP（一级通道）**：
   - 入站监听广播端口固定为 UDP **52117**（`discovery::mdns::FIXED_INBOUND_KCP_PORT`），手机缓存该端口并会持续重试；
   - 会话级 KCP 监听器按 `52118..=52160` 依次尝试并回绕（`channel_rpc::server`）；
   - 出站时遍历对端 mDNS 广播的 `kcp_socket_addresses()`。
2. **ExpressChannel TCP（二级通道）**：
   - 默认端口 `14930`（`file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT`）；
   - 入站 Express 监听器使用 `14931..=14960` 并在末尾回绕（`channel_rpc::mishare_inbound`）；
   - `14929` 是剪贴板兼容 TCP 端口（`host::config::sync_port`），**不是** ExpressChannel。
3. **BLE GATT（三级通道）**：
   - 通过 BlueZ/WinRT 写入手机 `miShareBasic` GATT 服务，采用 ATT `WriteOp::Request` 逐包确认，收发进度 1:1 对齐；
   - 当 GATT 流解析出 `channel_desc == "Wi-Fi 直连"` 时，表示已在其内部升级为 Wi-Fi P2P KCP，最终标签记为 `continuity_p2p_kcp`；否则记为 `continuity_ble_gatt`。
   - Wi-Fi P2P 由 `platform::wifi_p2p` 建组：Linux 使用 NetworkManager (`nmcli`)，Windows 使用 WLAN API profile + `WlanConnect`。Windows 后端已实现，但手机 GO 入组成功路径尚未实测，见 [Windows 实施方案](../windows_wifi_direct_implementation_plan.md)。

实际写入传输记录的标签：`continuity_kcp`、`express_channel`、`continuity_p2p_kcp`、`continuity_ble_gatt`。

### 按服务区分的 P2P 升级与局域网策略

逆向 `com.miui.mishare.connectivity`（`p114u1/X.java`、`J1/q.java`、`J1/M.java`）与 `libmicontinuity.so`（`ServerClientSelectorP2P`）确认：手机侧对不同逻辑服务和不同对端 `device_type` 的通道升级策略存在本质差异：

1. **电脑模式互传（`device_type = 4`，`pcmanager:miLyraShareTransfer`）强制要求 P2P 能力**：
   - 手机侧 `p114u1/X.java` 在 `device_type == 4` 时设置 `KEY_IS_PC = true`，`J1/q.java` 将目标包名设为 `"pcmanager"`，并无条件调用 `L(dVar)`（`p2pConnect()`，即显式指定 `connectMediumType = 32`）。
   - 在 `J1/q.java` 的 `onChannelCreateFailed` 回调中，回退 `M(dVar)`（`wlanConnect()`，`connectMediumType = 128`）的条件是目标包名 `f1354b.equals("com.miui.mishare.connectivity")`。对于 `"pcmanager"`（电脑模式），`J1/q.java` **不存在 WLAN 回退分支**（`J1/M.java` 表项亦标注 `"miLyraShareTransfer": "wlan（仅苹果） p2p"`）；应按收到的完整服务名区分，不能仅因接收端是电脑就套用同一种策略。
   - 若桌面端在物理 KCP 握手阶段因对端处于同一局域网而剥离 `PhysicalDeviceInfo.wifi_capabilities` 中的 P2P 能力位（`0x0060_0C00`），手机侧 `libmicontinuity.so` 的 `ServerClientSelectorP2P::ExecuteByLocal` 会在发送 `Request` 前直接以 **`status = 36018`（`p2p nego wifi capability not supported`）** 终止逻辑通道，连续重试 9 次后由 `M1/a.java` 与 `p021d2/H.java` 映射为 `-3001` 并弹出 **「PC正忙」**（`R.string.error_self_busy`）。
2. **剪贴板同步（`com.milink.service:universalClipboard`）支持同网保持 WLAN**：
   - 剪贴板大文件/图片通道在同处局域网时无需切换网卡；当 `is_mishare == false` 且对端已在局域网内时，不响应 P2P 升级并复用 WLAN 路由开放剪贴板服务端（`poll_failed_p2p_upgrades`）。
3. **原生互传服务（`com.miui.mishare.connectivity:miLyraShareTransfer`）允许快速回退 WLAN**：
   - 已认证请求的控制连接地址和通告 KCP 地址均由物理 LAN 网卡及实际掩码证明同网，且未设置 `MISHARE_P2P=always` 时，`session/lan_preference.rs` 对 medium 32 子路由回复 `Response.status=52020`，手机随即重试 medium 128。未知端点、覆盖网络和其他服务不适用。
   - 此策略不会拒绝 `pcmanager:miLyraShareTransfer`，也不会修改设备级 P2P 能力。只结束被拒绝的子路由，保留父会话和现有的文件接收界面及确认策略。

```mermaid
graph TD
    Req[手机 SyncInfo / Request<br/>request_conn_type=32 或 server_query] --> LAN{原生互传服务且已认证<br/>物理网卡证明同网且未强制 P2P?}
    LAN -->|是| Reject[Response.status=52020<br/>手机立即重试 WLAN]
    LAN -->|否| Q{平台能加入 P2P 组?}
    Q -->|否| Silent[不发任何 upgrade 帧<br/>直接按 WLAN 接受，phase=Connected]
    Q -->|是| Q2{是否互传服务<br/>MiShare / CrossFileShare?}
    Q2 -->|是| Accept[回 can_be_client=true<br/>手机建组并升级 P2P]
    Q2 -->|否| Q3{已在本机局域网?}
    Q3 -->|是| Silent
    Q3 -->|否| Accept
    Silent --> WLAN[剪贴板等服务走 WLAN]
```

- **设备级能力宣告（`p2p_advertise_medium` / `wifi_capabilities`）**：只要平台 P2P 后端可用（`p2p_supported()`）且 `MISHARE_P2P != never`，物理同步帧始终宣告完整能力值 `0x0078_BCEF`（`WIFI_CAPABILITIES_BASE | WIFI_CAPABILITIES_P2P_BITS`）与 medium `32`，确保手机在电脑模式下发起互传时通过 `36018` 校验。
- **路由级升级判定（`p2p_upgrade_allowed_for_service(is_mishare, peer_on_lan)`）**：除上述原生互传服务的严格同网回退条件外，互传路由（`MiShare` / `CrossFileShare`）在 `Auto` 与 `Always` 下均允许升级；非互传路由（如剪贴板）在 `Auto` 下仅当 `!peer_on_lan` 时升级。
- **P2P 升级会话内的 `ChannelProtocol` 协商与退出恢复**：手机在 `pcmanager:miLyraShareTransfer` 的 `LogiConnRequestFrame.private_data` 中仅携带 `NfcShareClientInfo` JSON，待 P2P KCP 链路完成 `ClientIntroduction -> ClientIntroductionAck` 后才通过 `TRANS_DATA_TYPE_LOGICAL_PAYLOAD` / `V2` 发送 `ChannelProtocol`（`RequestOfPeerPort` 或 `RequestOfCreateProxyChannel`）。`spawn_p2p_client_upgrade_worker` 解析该请求并回发 `ResponseOfPeerPort` 启动数据端口；待收到手机 `Disconnect` 帧后立即跳出外层 `'keep_alive` 循环，通过 `JoinGuard` 恢复原局域网 Wi-Fi。
- **Linux 临时连接生命周期**：`platform/wifi_p2p/linux.rs` 为每次协商使用独立 profile，直接对已知 SSID 定向探测，并在配置提供有效单播 BSSID 和 2.4/5 GHz 频道时限定目标与频段。一次配置只激活一次，`nmcli` 等待 18 秒，子进程另有 20 秒上限，给首次扫描和随后认证保留余量。失败时主动停止该 profile 的激活并删除它，再恢复原连接；如果 NetworkManager 已自动恢复则不重复切网。网卡独占令牌在清理结束后释放，不修改原 Wi-Fi profile 或 Windows 后端。

2026-11-10，REDMI K90 Pro Max / HyperOS 4 的 Linux 现场诊断：电脑模式已完成认证并收到 `ServerAvailable`，多次关联被手机以 `ASSOC-REJECT status_code=1` 拒绝；旧流程在同一 SSID 上连续重试，使后续请求遭遇会话占用。首轮修复试用中首次激活在刚结束扫描时被 8 秒上限中断，第二次约 8.6 秒成功入组并完整接收图片。

同日，在 Ubuntu 24.04 / NetworkManager 1.46 环境验证最终版本：退出并重新运行客户端，通过手机系统分享连续发送 3 次图片，每次等待传输和 Wi-Fi 恢复后再开始下一次，用户确认全部成功，包括第一次。日志分别确认完整接收和恢复原 Wi-Fi，入组耗时约 8.5–8.7 秒。最终版本按手机下发频道限定频段，单次等待放宽到 18 秒，未再出现首轮测试中的过早取消；该结果仅覆盖上述环境和步骤。

NetworkManager 选项语义参考 [1.46.2 nmcli 手册](https://www.networkmanager.dev/docs/api/1.46.2/nmcli.html)及[连接属性手册](https://www.networkmanager.dev/docs/api/1.46.2/nm-settings-nmcli.html)：`--wait` 限制客户端等待，定向探测使用 `wifi.hidden`，`wifi.bssid` 限定接入点。

2026-11-09，REDMI K90 Pro Max / HyperOS 4（互传组件 5.4.4_20261023_1950），电脑网线、Wi-Fi、蓝牙同时开启：手机通过系统分享图片，原生互传服务快速回退后，确认弹窗约 3 秒出现，接受后传输完成；诊断中下一条 WLAN 请求间隔 23 ms，接收确认进程启动请求耗时 308 ms。以上为合并前版本的实测；当前远程版本已调整同账号接收界面，合并后的界面表现和 Windows P2P 入组仍需真机验证。协议字段和回退约束见[线路不变量第 8–11 节](../xiaomi_continuity_wire_invariants.md#8-mishare-入站-p2p-角色与-wlan-配置)。

#### 能力位常量定义

| 常量 | 取值 | 含义 |
|---|---|---|
| `WIFI_CAPABILITIES_BASE` | `0x0018_B0EF` | 原生抓包值 `0x0078_BCEF` 去掉 P2P 四位后的基数 |
| `WIFI_CAPABILITIES_P2P_BITS` | `0x0060_0C00` | `bit10` / `bit11` 使能门 + `bit21` / `bit22` 能力标志 |
---

## 2. 手机互传协议规范

手机端（`com.miui.mishare.connectivity`）使用两层协议：一个统一的 Protobuf 信封 + 按 `tag` 区分业务消息；Express 通道再套一层 TLV 帧。

### 2.1 统一信封 `MiShareFileSendProtocol`

```protobuf
message MiShareFileSendProtocol {
    int32 tag = 1;      // MISHARE_TAG_*
    bytes body = 2;     // 对应 tag 的具体消息
    int32 version = 3;
}
```

`tag` 常量（`protocol.rs`）：

| tag | 常量 | 用途 |
| ---: | --- | --- |
| 1 | `MISHARE_TAG_FILE_SEND_REQUEST` | 发送请求（文件/文本/动作） |
| 2 | `MISHARE_TAG_FILE_SEND_RESPONSE` | 接收方应答（`reject_reason = 0` 表示接受） |
| 3 | `MISHARE_TAG_FILE_SEND_CANCEL` | 取消请求 |
| 4 | `MISHARE_TAG_FILE_SEND_CANCEL_RESPONSE` | 取消应答 |
| 5 / 6 | `..._ERROR` / `..._ERROR_RESPONSE` | 错误与错误应答 |
| 7 / 8 | `..._COMPLETE` / `..._COMPLETE_RESPONSE` | 完成与完成确认 |
| 9 / 10 | `..._PRE_CHECK_REQUEST` / `..._RESPONSE` | 预检查（空间、策略） |
| 11 / 12 | `..._SEND_VERIFY_REQUEST` / `..._RESPONSE` | 发送校验 |
| 13 / 14 | `..._BASIC_CHANNEL_REQUEST` / `..._RESPONSE` | 基础通道协商 |
| 15 | `..._BACKGROUND_WAIT_REQUEST` | 后台等待 |

### 2.2 `MiShareFileSendRequest`

```protobuf
message MiShareFileSendRequest {
    int32  request_id = 1;
    string device_name = 2;
    string job_id = 3;
    bytes  thumbnail = 4;
    repeated MiShareFileInfo file_info = 5;
    string action = 6;
    string android_action = 7;
    string extend_param = 8;
    string text = 9;
    string pkg_name = 10;
    string title = 11;
    string sub_title = 12;
    string param = 13;
    int32  version = 14;
    string action_v2 = 15;
}

message MiShareFileInfo {
    string name = 1;
    int64  size = 2;
    string id = 3;
    string hash = 4;
    string mime_type = 5;
    int64  create_time = 6;
    int64  modify_time = 7;
    bytes  thumb = 8;
    bool   is_support = 9;
    repeated MiShareThumbInfo thumb_info = 10;
}
```

应答消息 `MiShareFileSendRequestResponse {request_id, task_id, reject_reason}`，`reject_reason = 0` 表示接受。

### 2.3 ExpressChannel TLV 帧

Express 通道（`libmiexpress-jni.so` / `ExpressChannelImpl`）的 TCP 流帧：

- socket 魔数 `EXPRESS_SOCKET_MAGIC = 0x7663`（`"cv"`）；
- TLV 头：`[type: u16 BE][tag: i16 BE][len: u32 BE]`，类型含 `INT8`/`INT32`/`INT64`/`STRING`/`NODES`/`ONEOF_NODES`；
- 帧标签：`1` Handshake、`2` Bytes、`3` StreamSnd、`4` StreamRcvBegin、`5` StreamRcvEnd、`0x0100` Streamlet；
- 每个 Streamlet 载荷大小 `EXPRESS_STREAMLET_CHUNK_SIZE = 128 KiB`。

### 2.4 本仓库内部的 TCP 测试管道（非手机协议）

`FileTransferMetaRequest` / `FileTransferMetaResponse` / `FileChunkPacket` / `FileChunkAck` 配
`start_tcp_listener` 只服务本机与测试用的 TCP 管道，**不是**与手机通信的线协议。
`FileTransferEngine::send_file_to_peer` 目前没有任何调用点（保留的本地推送路径）。

### 2.5 分块与流式传输参数

- **Continuity KCP 文件流（`Packet::FromFile`）**：严格保留 `miShareBasic` 物理/逻辑握手与 `Packet::FromFile` 线协议不变（业务层分块 `CHANNEL_FILE_DATA_CHUNK_LEN = 64_592` 字节 = 48 个 KCP PUSH 分段，加密分片明文上限 `CHANNEL_FRAGMENT_PLAINTEXT_LEN = 65_244` 字节）；待对端返回流接受帧后在发送侧本地启用 `enable_bulk_stream_mode()` + `wait_for_bulk_send_slot()`：初始水位固定为 `XIAOMI_KCP_STREAM_HIGH_WATERMARK = 24` 段并由 `send_budget` 令牌桶限制最高 2x ACK-clocking 注入节拍（空闲时重置为单块 48 段，防止背靠背微突发冲爆 Android 默认 `rmem_default = 212_992` B 的约 85 包接收上限），同时按实测最小 RTT 与双桶滑动窗口交付速率（BDP）动态扩窗至最高 `640` 段并在重传或显著排队时延膨胀时按 AIMD 收敛，底层 UDP 套接字配置 4 MiB 收发缓冲并通过 `poll`（Unix）/ `WSAPoll`（Windows）按可读事件驱动唤醒；
- **ExpressChannel / `ExpressDataSocket` TCP 流**：Streamlet 载荷 `EXPRESS_STREAMLET_CHUNK_SIZE = 128 KiB`，监听套接字在 `bind()`/`listen()` 前即预设 4 MiB `SO_RCVBUF` 以确保 `SYN-ACK` 协商充足的 RFC 7323 窗口缩放因子（`WSOPT`），连接建立后启用 `TCP_NODELAY`，接收线程复用会话级 `Aes256Gcm` 在环形游标缓冲内原地解密（`decrypt_express_data_payload_in_place`）；
- **流式磁盘 I/O 与同盘原子落盘**：出站（KCP / Express / BLE GATT）统一通过 `BufReader` + `read_full_chunk` 顺序流式读取，不将整份文件读入内存（流式互传上限 `MAX_MISHARE_STREAM_FILE_LEN = 64 GiB`）；入站（`ExpressDataSocket` 与 KCP `Packet::FromFile`）通过 1 MiB `BufWriter` 直接写入下载目录同盘 `.mishare_inbound_*.part`，刷盘关闭句柄后优先同目录 `rename` 提交（跨挂载点自动回退 `copy`）；
- **内部测试管道参数**：`DEFAULT_CHUNK_SIZE = 512 KiB`，元数据校验上限 `chunk_size ≤ 4 MiB`（`FileTransferMetaRequest::validate`）。

---

## 3. 传输时序与进度语义

```mermaid
sequenceDiagram
    autonumber
    participant Sender as PC 发送端 (GPUI 工作台)
    participant Receiver as 小米手机 (HyperOS)
    participant UI as 手机系统弹窗

    Sender->>Receiver: MiShareFileSendProtocol{tag=1, MiShareFileSendRequest}
    Receiver->>UI: 弹出「是否接收来自 PC 的文件」卡片
    alt 用户同意接收
        UI-->>Receiver: 点击「接收」
        Receiver-->>Sender: tag=2 MiShareFileSendRequestResponse{reject_reason=0, task_id}
        loop 分块传输
            Sender->>Receiver: Streamlet / 分块数据
            Sender->>Sender: 更新 transferred_bytes 与进度
        end
        Sender->>Receiver: tag=7 MiShareFileSendComplete
        Receiver-->>Sender: tag=8 MiShareFileSendCompleteResponse
        Sender->>Sender: 弹出「文件发送成功」系统通知
    else 用户拒绝接收
        UI-->>Receiver: 点击「拒绝」
        Receiver-->>Sender: tag=2 {reject_reason != 0}
        Sender->>Sender: 记录失败并提示对方已拒绝
    end
```

- 进度通过 `mishare.transfers` 的 `TransferProgress` 暴露（`total_bytes`/`transferred_bytes`/
  `total_chunks`/`received_chunks`/`is_complete`/`transport_channel`）。
- 桌面通知只覆盖**开始**（`mishare_sending`）与**结束**（`mishare_sent`）两个时刻；没有逐百分比、
  逐速率的通知推送。
- 取消进行中/等待中的传输：行内 ✕ 调 `mishare.cancel_transfer`，id 写进
  `file_transfer::protocol` 的**进程级**取消集合（`request_mishare_cancel`），记录立刻从列表移除。
  `file_transfer::engine` 与 `continuity::channel_rpc::server` 两条入站实现都在分块/读取边界检查
  同一集合，取消后立即停止落盘并关闭数据连接。
- 取消后的迟到上报会被 `report_mishare_progress` / `report_external_progress` 丢弃——否则一次
  `is_complete=true` 会把刚移除的记录重新插回列表、显示成「传输完成」（曾经的真实 bug）。
- 删除已完成/失败的记录走 `mishare.remove_transfer`（行尾 🗑），同时清掉取消标记，避免同一 id
  复用时被误判为已取消。
- `MISHARE_TAG_FILE_SEND_CANCEL`（`mishare.cancel`）是**协议级**的取消通知，与本地取消按钮是两回事。
- **对端取消也要留痕**：手机取消发送时通常只是关掉数据连接，`TCP EOF` 与「正常收完」无法区分，
  因此以字节数为准（`inbound_stream_complete`）——未达到 `FileSendRequest`/`STREAM_SND` 声明的长度时：
  删除半截文件、**不**复制进下载目录，并落一条失败记录（`mishare.report_failed` → 「对方取消发送，传输未完成」）。
- 通道会话以 `MishareInboundFinalizer` 兜底：任何提前退出（含一个字节都没收到的取消）都会补上终态，
  不会留下永远「进行中」的记录。
- **本机取消要通知手机**：只关数据连接时手机界面会一直停在「传输中」直到自己的超时。因此
  PC 取消入站传输时会通过通道补发 `FileSendCancel`（tag=3，`encode_mishare_cancel_frame`，按对端是否
  TLV 包装决定外套）并带一条 `STREAM_RCV_END(status=-1)`；PC 取消出站传输（含等待手机确认阶段）
  时同样发 `FileSendCancel`，让手机立刻收掉弹窗/进度。

### 3.1 入站写入与断点语义

- 入站传输在内存中维护 `received_mask: Vec<bool>`（按 `total_chunks` 分配），乱序到达的分块按
  `chunk_index` 直接写入目标文件的对应偏移，已收到的序号不重复计数。
- 没有跨会话续传：进程重启后不保留任何 `received_mask`、临时文件映射或 `job_id` 状态，
  中断的传输必须从头重发。文档里不要再描述「断点续传状态机」。

---

## 4. 桌面集成

### 4.1 投送入口

- 「小米互传」视图的设备卡片：拖放文件即可发送；点击卡片可选择文件（Linux / Windows 相同）。
- Linux 安装包不注册文件管理器右键菜单，也不安装 Nautilus 脚本；安装脚本会主动删除历史版本遗留的
  `com.xiaomi.interconnect.mishare.desktop` 与 `~/.local/share/nautilus/scripts/发送到小米设备 (MiShare)`。

### 4.2 入站确认与通知

- **入站弹窗策略 (`MiShareConfirmWindow`)**：
  - **同账号认证通道**（`Continuity Channel`：KCP / Wi-Fi P2P / BLE GATT）：协议层免确认自动接收（`reject_reason = 0`），同时向 GPUI 主循环投递进程内接收浮窗（`show_mishare_inbound_receiving_window`），直接展示实时接收进度与完成后的「打开文件夹 / 打开文件 / 完成」操作；
  - **非同账号 / 未认证局域网通道**（`inbound_tcp.rs`）：弹出 25 秒倒计时的「拒绝 / 接受」确认窗（`prompt_mishare_inbound_confirmation`），仅在用户点击「接受」后开始接收；
  - 设置 `CLIPBOARD_SYNC_MISHARE_AUTO_ACCEPT` 或 Linux 无 `DISPLAY`/`WAYLAND_DISPLAY` 时自动接受。
- **可交互桌面通知 (`host/notify.rs`)**：`mishare_sending` / `mishare_sent` /
  `mishare_receiving` / `mishare_received` 四个自由函数；点击完成通知会打开文件所在目录
  （Linux `xdg-open` / Windows Explorer）。

---

## 5. 调试与验证方法

当前仓库只有一个 bin target，没有 `tests/` 与 `[lib]`，不存在可运行的 `cargo test --test ...` 目标。

### 图形界面投送测试

1. 启动客户端并在「小米互传」视图选中已发现的手机。
2. 从文件管理器把文件拖到设备卡片（或点击卡片选择文件）。
3. 观察传输记录的 `transport_channel` 与最终标签；传输完成后记录转为 `is_complete = true`。
4. 手机向电脑发送文件：同账号设备免确认自动接收并弹出进度/完成窗口；非同账号设备先弹出「拒绝 / 接受」确认窗口。

### 观察传输日志

```bash
RUST_LOG=info,xiaomi_interconnect::services::file_transfer=debug,xiaomi_interconnect::runtime::sync::mishare=debug \
  ./target/release/xiaomi_interconnect
```

- KCP 成功：`MiShare background transfer completed` 且 `transport=continuity_kcp`。
- KCP 失败后回退：`MiShare Continuity KCP transfer attempt failed` → `express_channel` 或
  `continuity_ble_gatt` / `continuity_p2p_kcp`。
- 全部失败：`MiShare background transfer failed`，同时 `last_error` 记录「隔空互传发送失败」。
