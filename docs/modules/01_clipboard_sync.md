# 模块 01：跨端剪贴板同步 (`universalClipboard`)

## MacBook 的服务声明与验证

MacBook 只声明小写 `com.milink.service:universalClipboard`，流转或剪贴板开关关闭时撤销业务准入。兼容别名共用同一处理器，运行代次更换后旧拉取请求不能访问新历史。入站流与出站流使用独立租约，完成回调执行前先释放本次出站租约，支持连续复制与反向拉取。

2026-12-24 在 macOS 本机使用测试身份 1 和 14，经过同账号认证、双向拉取、两端重启及连接发起方互换，普通文本、长文本、HTML 字符串和 PNG 字节比对通过。该组回环使用内存历史。

2026-12-25（东八区），macOS 与同账号 Xiaomi 17（Android 17）使用 MacBook 身份在同一 WLAN 上测试。Mac 系统剪贴板复制包含中文的短文本，在手机文件管理器的本地搜索框粘贴，逐字匹配。手机系统复制另一个数字样本，Mac 系统剪贴板收到完整原文，WLAN 投递计数增加一次。未提交搜索。通过仅本机可访问的测试页验证了 17,302 字节长文本从 Mac 粘贴到手机，页面事件收到完整原文。手机文件管理器输入框的长文本回读只显示前 5,000 个字符，不能单凭这个输入框判定手机界面的长度上限。HTML、图片格式保留和投屏并用仍需按[模块 13](13_macbook_identity.md)进行真机核对。

## 手机设备状态与 BLE 剪贴板

剪贴板拉取不发送整机下线通知。引擎正常停止、登出或更换身份时，已同步过设备信息的 WLAN 根会话仍可发送下线通知。手机端排查时，按本机当前身份的发现标识关联事件，分开统计投屏服务下线、在线介质变化和普通发现更新。

2026-12-25（东八区），macOS 27.3、小米电脑身份、HyperOS 4、妙享 18.06.01。同账号、同一 WLAN 下保持剪贴板同步开启，观察手机的设备记录和妙享回调。

- 原有 BLE 拉取在更新设备信息前还会发送 `ChangeNotify(type=7)`。实测手机在 6–18 毫秒后移除 WLAN 记录，妙享收到 `onServiceOffline`，通常在 0.6–2.7 秒内重新上线。移除该通知后，仍要检查短连接是否改变手机记录的在线介质。
- 只移除下线通知后，从本机投屏服务上线起观察 180 秒。两次 BLE 主动同步设备信息使在线介质从 WLAN（128）变为 WLAN 与 BLE（130），短连接结束后又回到 128。妙享收到四次 `onDeviceChanged`，没有投屏服务下线。同期每约 5 秒的发现更新未单独触发这些回调。
- 只在拉取开始时检查 WLAN 的中间版本，启动后仍出现一次 128 → 130 → 128。其后约两分钟内有 BLE 短连接，未再看到这组回调。随后手机系统记录 Wi-Fi 被关闭，约 244 毫秒后 WLAN 下线，约 31 秒后通过 BLE 上线。该段不计入稳定同网观察。最后增加发送前复查，自动化测试覆盖等待 GATT 时 WLAN 就绪、手动刷新与无 WLAN 时的重试。
- 增加发送前复查后，启动初期仍观察到一次 128 → 130 → 128，期间没有投屏服务下线。手机再次由系统 Shell 关闭 Wi-Fi 后约 259 毫秒，WLAN 下线。两次关网均未见本机发送 `ChangeNotify(type=7)`。恢复同网后，从本机 WLAN 投屏服务重新上线起连续观察 180 秒，记录到 4 次 BLE 剪贴板连接和 36 次局域网发现更新，未见 BLE 主动同步设备信息、`onDeviceChanged` 或 `onServiceOffline`。此处统计手机日志，未逐帧检查设备中心界面。

## 既有平台记录

> 文档状态：已跑通验证（WLAN 长文本可用；纯 BLE 支持广播内联短文本及按广告元数据 GATT 拉取长文本，Windows + K60 Pro 已验证）
> 核心协议服务：`com.milink.service:universalClipboard` / MessageCenter 静态 `topic_id = 2`（`UNIVERSAL_CLIPBOARD_TOPIC_ID`）
> 涉及关键源码：
> - `interconnect-sdk/crates/interconnect-core/src/message_center/`：MessageCenter 通用静态/动态 Topic 记录编解码和认证后路由
> - `src/services/clipboard/topic_payload.rs`：BaseData / ExtendData 编解码与 243 项 MIME 字典映射
> - `src/services/clipboard/topic_handler.rs`：已注册静态 Topic 2 的业务解析和内联/反向拉取分类
> - `src/services/clipboard/history.rs`：出站历史缓存、发布文件封装与按需粘贴提供器
> - `src/services/clipboard/thumbnail_sync.rs`：远端剪贴板缩略图同步控制器
> - `src/services/clipboard/paste_event.rs`：按需粘贴（Virtual Paste）异步拉取状态机
> - `src/continuity/channel_rpc/`：大文本、图片、文件高级数据代理通道
> - `src/services/clipboard/ble_gatt.rs`：BLE GATT 离线剪贴板分片接收与推送
> - `src/host/local_clipboard.rs`：系统剪贴板轮询（arboard）、注入与防回环
> - `src/runtime/clipboard_store.rs`：历史入库、去重与清理生命周期

---

## 1. 业务全景与数据流架构

跨端剪贴板支持文本、富文本 HTML、图片及大文件的双向端到端实时流转，具备两级自适应传输能力：

1. **短文本通道（MessageCenter 广播）**：单条文本 ≤ 16000 字节（`INLINE_TEXT_LIMIT_BYTES`）时，直接走 MessageCenter 广播帧内联同步，毫秒级送达。
2. **高级数据通道（按需拉取）**：文本超过 16000 字节、图片、文件或多格式复合数据时，通过 MessageCenter 宣告元数据与缩略图，接收端聚焦粘贴时再通过已建立的 Channel RPC 高速传输正文，节省网络开销。
3. **脱机低功耗蓝牙通道（BLE GATT）**：手机 Wi-Fi 关闭时仍会通过 BLE `0xFCC0` 广播唤醒桌面端；短文本可由加密 A2 字段内联送达。广播标记需拉取的长文本时，桌面端使用广播中的 `sequence_id`、`item_id` 和 MIME 直接请求 GATT `RequestTextContent`。Windows + K60 Pro 已通过 GATT 收到 20,812 字节，并在手机 Wi-Fi 关闭时验证 161 字节；其他机型尚待验证，详见 §1.1。

### GATT 服务端入站认证边界

- 蓝牙链路连接及分片重组不代表信任。SDK 的 `ble_proto/ingress.rs` 以平台连接标识隔离分片，`session/ble_auth` 以物理连接、当前账号代次及逻辑路由绑定已认证的设备身份和 D2D 密钥。应用 `gatt_auth.rs` 仅适配当前账号及本地存储。
- 只有已认证逻辑路由上的 D2D 加密 MessageCenter 正文，或通过当前账号可信证书关联广播密钥认证校验的完整广告格式密文，才可投递剪贴板。正文来源由认证记录中的设备 ID 决定，不由报文展示名称确定。
- 2026-12-06 原生 SDK 装配迁移后，扫描、广播和外设均由同一个 Engine 运行代次所有；应用通过有界原始观察订阅和 A2 业务更新句柄保留广告拉取，不再启用旧平行扫描/GATT 服务。
  纯 BLE 的认证入站长文本 Topic 可提交已有的专用 GATT 业务调度器，须有近期可准入物理地址；没有可用 WLAN 时，原生出站中心会话独占同一设备连接，尚不支持其上的独立长文本数据通道和纯 BLE 文件反向拉取。
  已认证 Networking 交换的 AdvKey 绑定本次可信证书后落盘；未认证兼容解包结果中的密钥不直接加入可信广播缓存。此次迁移尚未完成真机复验。
- 原生 Networking 控制帧可在已认证且绑定对端的路由上使用协议规定的明文形式，不能将这一例外用于剪贴板业务正文。未绑定、失效或其他账号的逻辑路由均不得投递。
- `PhysConn DisconnectRequest`、逻辑断开及超时清理会撤销对应认证路由；MiShare 尚未实现的独立 P2P 写入不进入剪贴板队列。静态剪贴板主题在认证后的消息分发中处理，长文本仍沿已有广告触发的高级拉取通道处理。
- 当前实现含确定性回归测试，覆盖正常加密消息、对端和账号代次隔离、分片隔离以及控制帧策略；实际 Linux/Windows 手机入站握手与剪贴板同步兼容性仍待真机回归。

```mermaid
sequenceDiagram
    autonumber
    participant App as 手机/PC 应用
    participant Local as 本机剪贴板 (arboard 轮询)
    participant Engine as 剪贴板中枢 (clipboard_store)
    participant MC as MessageCenter 通道 (KCP/TCP)
    participant BLE as BLE GATT (0xFCC0)
    participant Remote as 远端设备 (HyperOS)

    alt 局域网在线场景 (文本 <= 16000 字节)
        App->>Local: 复制内容 (Ctrl+C)
        Local->>Engine: 轮询检测到变化 (SHA-256 去重与防回环)
        Engine->>MC: 构造 BaseData (MIME) + ExtendData (正文)
        MC->>Remote: 发送 topic_id = 2 广播
        Remote->>Remote: 解码并注入手机系统剪贴板
    else 高级通道场景 (图片/文件/大文本)
        App->>Local: 复制大图或文件
        Local->>Engine: 注册 PublishedFile，生成缩略图
        Engine->>MC: 发送宣告 (need_advanced_channel = 1)
        Remote->>Engine: 触发 VirtualPasteEvent (发起 Channel RPC 请求)
        Engine-->>Remote: 流式回传图片/文件完整二进制数据
    else 脱机蓝牙场景
        Engine->>BLE: 写入 0xFCC0 特征值 (分片封装 + ACK 流控)
        BLE-->>Remote: GATT 指令通知，远端完成分片拼接
    end
```

`notifi_trans` 使用动态 topic（`topic_id = 0xFE`，topic 名随 baseData 下发）；剪贴板固定使用静态 `topic_id = 2`，帧内不携带 `topic.name`。

**SDK 迁移边界（2026-12-06，Linux 开发环境单测）**：桌面应用注册静态 Topic 2 的真实 Handler，
WLAN 入站、出站及已认证 BLE 外设接收均由该注册 Handler 生成业务分类结果，并通过绑定当前 Runtime 的回调直接交付；
不再使用旧物理会话的同步本地结果槽。内联正文、反向拉取参数与不支持的 MIME 诊断不编码为线路回复，
数据通道由原生 SDK 或专用 BLE 拉取建立。总开关或剪贴板开关关闭后，注册 Handler 不再触发；旧代次结果不能继续消费。
主题分类、16,000/16,001 UTF-8 字节边界、文件元数据和混合主题已通过单测，未进行这次迁移后的真实硬件回归。

### 1.1 传输能力矩阵（2026-11 实机结论）

桌面出站补充（自动化）：UDP 监听端口被占用时，已认证本机仍可通过扩展广播提交不足 40 字节的内联文本。已认证 BLE Topic 可以独立投递符合 MessageCenter 内联限制的内容。长文本和单文件的 A2 宣告要求本机能够接收反向 WLAN 请求。纯 BLE 文件反向流尚未实现。应用使用同一份出站历史为每次发布分配业务序号，Topic 和 A2 分别保留入队回执与广播提交状态。运行代次与开关规则见 [模块 11](11_runtime_ownership.md)。

| 场景 | 传输 | 结果 | 依据 |
|---|---|---|---|
| 短文本（广播 A2 可容纳） | BLE 广播内联 | ✅ 可用 | 解密 A2 后直接入库（日志 `Decrypted and extracted inline clipboard text from BLE advertisement!`） |
| 短文本（≤ 16000 字节） | MessageCenter 内联（`topic_id = 2`） | ✅ 可用 | 日志 `MessageCenter 收到剪贴板内联文本 bytes=…` |
| 长文本 / 富文本 + Wi‑Fi | MessageCenter 通知 + 反向通道拉取 | ✅ 可用 | 日志 `小米长文本剪贴板已通过通道拉取完成 bytes=…`；实测 801 字符条目入库 |
| 长文本 + 手机 Wi-Fi 关闭（纯 BLE） | 广播条目元数据 + GATT `RequestTextContent` | ✅ 已验证（限实测组合） | Windows + K60 Pro：`sequence_id=90`、`item_id=0`、`mime=236`，收到 161 字节 |

**BLE 长文本请求上下文**：`RequiresGattPull` 事件携带广播中的 `sequence_id` / `item_id` / MIME；GATT 代理通道建立后直接发送相应 `RequestTextContent`，不先用无上下文的 `RequestThumbnailInfo(timestamp=0)` 探测。真机日志确认手机处理 `item id = 0`，响应 `status=0`，PC 收到完整 20,812 字节。

不带广播条目元数据的周期兜底路径仍可能返回 `status=1` 或空正文（例如旧请求使用 `sequence_id=0`）。这只说明该兜底查询没有取得条目，不能外推为手机拒绝所有 BLE 长文本请求。直接请求路径目前只在 Windows + K60 Pro 上完成长文本实测，其他机型待验证。

### 1.2 BLE 拉取的去重与节流

- **每设备单飞**：同一设备同时只执行一个广播触发的长文本拉取。
- **失败恢复**：逻辑握手为无响应写（WriteWithoutResponse），可能在空中丢失；静默窗口后同连接重发一次握手再等一轮，仍无响应才整轮重试。碎片写失败（实测 464 次抽样）根因均为 `0x80000013 对象已关闭`——手机停止响应后链路被拆、WinRT 随之关闭 GATT 对象，同连接重写无法恢复，直接交由整轮重试（重连即恢复）。
- **连接失败相关性（2026-11 实测，按连接分层）**：失败率由「`BluetoothLEDevice` 对象是否复用」决定，两时代（06 日白天与晚间）一致——复用缓存设备对象的连接失败率 77–97%，全新设备对象的连接成功率 81–93%；`max_write`（`GattSession.MaxPduSize` 记忆值 517/初始值 23）只是对象新旧的伴随标记，不是病因（修复后全新设备对象上 `max_write=514` 的连接同样 6/6 成功，大分片写流可正常工作）。失败时序恒为「写成功 → 手机 2–4 秒无响应 → 链路拆」。**分片大小不是因素**：统一切 20 字节小片与 64 字节小片的对照实验失败率均不变，全新设备对象配大分片同样成功（该假设已三轮证伪）。手机的 GATT 服务器对「复用的旧连接」上的新会话不再响应，因此 `Link::drop` 解除保活、`Close` 共享 `GattSession` **并 `forget_device` 清理设备句柄缓存**：WinRT 的 `BluetoothLEDevice` 按设备 ID 复用，只有清缓存才能让下次连接全新建立；此前仅错误路径清理，正常路径永远复用陈旧对象。修复实测：清缓存后 4 分钟窗 6 拉 0 重试全部完成（修复前同口径 3–8 重试/窗）；分层终值——`max_write=514` 连接修复前 387 失败/113 成功（77% 失败），修复后 12 失败/59 成功（16%，与全新对象基线一致），同一 MTU 值结局剧变，确证 MTU 与写片大小均非因果。
- **失败恢复与地址自愈（2026-11 实测）**：拉取失败只把坏地址记入 15 秒跳过名单，**不把设备移出 `successful_ble_peers`**——周期兜底只遍历该表，摘除会使设备在一次失败后彻底停摆（实测 15S 单次失败后 23 分钟无兜底，靠广播拉取偶然救回）。BLE 地址是 RPA，会轮换：广播观测到设备地址变化时就地更新既有条目地址，否则周期兜底会反复拉取死地址（`Xiaomi GATT service not found`）无法自愈（实测两台手机同时轮换后旧地址被打 4 分钟，重启才恢复）。
- **序列与内容去重**：短文本按设备、序列和内容识别重复广播；长文本按广告条目限流，空响应不会永久封禁可回绕的序列号。
- **广告优先级**：新长文本广告优先于无变化的后台轮询和旧广告重拉。后台任务在等待 GATT 会话锁或通知时让出，并保留原待办；回退轮询已收到正文或指向正文的缩略记录时，会先完成该请求。WinRT 正在执行的连接、订阅或写操作需等待该调用返回，不能保证立即让出。GATT 会话锁按 BLE 地址粒度（`gatt_client::gatt_session_lock`）：不同设备并发、同一设备串行；高优先级（MiShare/响铃）让出保持全局粒度。
- **周期兜底**：已认证且完整解析为非剪贴板静态主题的广播，不按其密文变化触发额外拉取；仍保留首次发现和每设备周期兜底。周期兜底间隔按链路状态分级（`ble_poll_scheduler.rs`）：已有 WLAN 会话的设备为 45 秒；尚无 WLAN 会话（手机刚入网、端点待确认）的设备为 30 秒，用于尽快发现手机换网/入网。无法认证、无法解析或含动态主题的载荷继续使用原有回退路径。
- **设备信息同步**由 `ble_inbound/identity_refresh.rs::device_info_sync_gate` 按对端控制。该对端已有已认证的 WLAN MessageCenter 时，保留剪贴板拉取，跳过主动建立 BLE `00150323` 设备信息路由。等待 GATT 或逻辑应答期间 WLAN 也可能就绪，因此发送前复查。手动刷新与对端主动请求仍可交换设备信息。
- **无 WLAN 会话时**，当前身份代次未成功同步过的设备在首次拉取时就请求设备信息。已有同步记录时，按端点缓存决定重试间隔。手机报告在网时为 15 秒，报告离网时为 30 秒，记录缺失或超过 5 分钟时为 10 秒。主动请求可在剪贴板代理打开后或静默超时时发起，已接受的路由不重复打开。
- **可见设备与连接状态边界**：设备列表仅展示当前实时发现或存在活跃 WLAN/BLE 认证路由的设备，`ble-wlan-endpoints.json` 中的离线历史缓存不再合成可见设备卡片（仅保留为后台重连线索与元数据补全）。在线状态与通道徽标严格由当前活跃认证路由推导，不再使用 45 秒端点缓存新鲜度窗口推断 Wi‑Fi 在线态。
- **手动强制刷新**：设备互联页顶部的刷新按钮触发 `service.refresh_devices`（`ble_inbound/pull.rs`）：对所有已知 BLE 设备清空设备信息同步节流、忽略门控立即排入一轮拉取，并在 `00150323` 交换落地后清除强制标记。已在途的拉取不受影响，该设备的强制交换在下一次拉取执行；BLE 未运行时请求被忽略，仅刷新快照。
- **跨通道投递**：WLAN 最近成功投递过一个条目，不能证明之后的 BLE 公告是同一条目；BLE 不再按设备和时间一概跳过。已知序号按设备、序号及内容指纹去重，序号 0 是有效值；无序号的历史查询保留有界内容去重。相同内容的新序号允许重新入库。系统剪贴板与历史存储通过 `clipboard_delivery.rs` 的同一事件账本分别领取和结算。两个落点均成功时抑制重复；重新收到部分失败的事件时，仅领取失败落点，成功系统写入、提示及已入库记录不会再次执行。普通去重窗口为 4 秒，失败恢复窗口为 60 秒（自最近一次结算起），账本最多 64 项，切换账号或运行代次时清空。不依赖永久唯一的手机序号，也不承诺窗口之外的精确重放。`service.snapshot.clipboard_apply_outcomes` 暴露两者结果；`clipboard_publications` 暴露每个认证对端的提交状态，BLE 广播注册成功不代表手机接收。配置关闭持久化时，内存历史成功为有效终态，不因未落盘而重试。
- **Windows 扫描**：同一广播若同时带厂商数据和 `0xFCC0` 服务数据，优先解析后者，保留 A2 剪贴板载荷。
- **来源设备名**：BLE 广播未提供名称时，按设备短 ID 使用设备列表或本地已知设备信息；旧历史的占位名在读取时补全，不修改原数据库记录。
- **可观测性**：`service.snapshot` 暴露 `ble_long_text_refusals` 与 `wlan_clipboard_deliveries`；设置弹窗「诊断」页显示为 `WLAN 成功 N 次 / BLE 未返回正文 M 次`。

---

## 2. 核心协议帧规范与编解码细节

### 2.1 MessageCenter 帧结构 (`topic_id = 2`)

小米澎湃互联将剪贴板负载严格分为独立的两个字节数组：`baseData` 与 `extendData`，非传统的单个粘包。

#### (1) `baseData` 格式规范

`baseData` 用于传输剪贴板元数据与内容分类索引，最大容纳 7 个项目（`MAX_BASE_ITEMS = 7`）：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
| Sequence ID (7 bits) | Adv (1)| MIME Index 0  | MIME Index 1  | ...
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **Byte 0**：
  - `Sequence ID`（高 7 位）：自增序列号（`0..=127`，`MAX_SEQUENCE_ID = 127`），用于端侧辨析重复广播。
  - `need_advanced_channel`（最低 1 位）：`1` 表示需要走 Channel RPC 高级通道按需拉取；`0` 表示正文已内联在 `extendData` 中。
- **Byte 1..=7**：每个字节为一个 `u8`，直接对应 `MIME_TABLE` 查表索引。

#### (2) 243 项 MIME 映射字典 (`MIME_TABLE`)

协议在 `com.milink.service` 的 `MimeUtils.mMimeMap` 中预置了 243 种标准 MIME 映射表（`MIME_TABLE: [&str; 243]`）。剪贴板自身使用四个专属码：

- `0xEC`：`text/universal`（纯文本）
- `0xED`：`text/universal-html`（富文本 HTML）
- `0xEE`：`image/universal-bmp`（位图）
- `0xEF`：`text/universal-both-text-html`（文本 + HTML 复合）

通用字典中常用于剪贴板/文件关联的条目：

- `0x00`：`application/octet-stream`（二进制流 / 通用文件）
- `0x0B`：`application/pdf`
- `0x0F`：`application/rar`，`0x12`：`application/zip`，`0x13`：`application/vnd.android.package-archive`（APK）
- `0x24`：`...wordprocessingml.document`（docx），`0x27`：`...spreadsheetml.sheet`（xlsx），`0x2A`：`...presentationml.presentation`（pptx）
- `0x42`：`application/x-bcpio`，`0x44`：`application/x-cdf`，`0x46`：`application/x-chess-pgn`，`0x47`：`application/x-cpio`
- `0x89`：`audio/mobile-xmf`，`0x8C`：`audio/prs.sid`
- `0x98`：`image/gif`，`0x9B`：`image/jpeg`，`0x9D`：`image/png`
- `0xB9`：`text/html`，`0xBD`：`text/plain`

`image/webp` 不在该 243 项表中；遇到 webp 时按 `application/octet-stream` 或文件扩展名回退处理，不要凭空写入索引。

#### (3) `extendData` 内容格式

- **单条文本/HTML**：直接以纯 UTF-8 字节存放在 `extendData` 中，无额外包头。
- **多项目复合文本**：按 Little-Endian 打包：`[MIME Table Index: u32 LE][Data Length: u32 LE][UTF-8 Payload Bytes]...`。
- **高级通道阈值**：
  - `INLINE_TEXT_LIMIT_BYTES = 16_000`：超过 16000 字节时，`need_advanced_channel` 置为 1，`extendData` 留空。
  - `ADVANCED_TEXT_THRESHOLD_BYTES = 20_480`：单条直接文本 `extendData` 的发布上限，超过则拒绝内联发布。

---

## 3. 按需拉取与虚拟粘贴机制 (Virtual Paste)

对于图片、附件和超长文本，桌面端不会在复制时全量推送，而是注册虚拟粘贴状态机：

1. **内容发布 (`PublishedClipboard`)**：
   - 本地捕获文本/图片/文件后，在内存中保留完整记录的 `Arc<[u8]>`（二进制零拷贝共享）。
   - 生成低分辨率缩略图（最大边长 320px），随宣告推送。
2. **通道协商与拉取 (`Channel RPC`)**：
   - 远端设备在用户执行粘贴手势时，向桌面端发起 `pcmanager:universalClipboard` Channel RPC 请求。
   - 请求使用 `(sequence_id, item_id)` 定位条目：`sequence_id` 为 MessageCenter 序列号，`item_id` 为该序列内复合数据的项目索引。
   - 桌面端以 `CHANNEL_FILE_DATA_CHUNK_LEN = 64_592` 字节为块大小进行流式管道回传。
   - 已认证的 `universalClipboard` / `UniversalClipboard` Socket 在 SDK 中统一注册为一个 Stream Handler；剪贴板业务根据明确的 Protobuf `MessageType` 分派文本/缩略图/文件信息应答或文件流，后者通过 `EncryptedChannelStream` 发送。历史记录由所属服务运行代次绑定，剪贴板功能关闭时撤销既有注册通道。
   - 2026-12-06 Linux 本地 KCP 回环测试覆盖应用原 Socket worker 经 Registry 同一通道返回文本及 150,000 字节多块文件；测试不向旧 fallback 注入历史，验证应答来自已注册 Handler。手机真机的粘贴时序仍待复验。
3. **生命周期与容量治理**：
   - 发布记录以 `sequence_id` 为唯一键：同一 session 再次发布相同 `sequence_id` 时，旧记录被替换（手机端 2 分钟冲突窗口内不允许同一 `sequence_id` 出现两条记录）。
   - 记录集合受 `MAX_HISTORY_ITEMS`（50）与 `MAX_OUTBOUND_HISTORY_BYTES` 双重约束，超出时从队首裁剪；`trim_for_incoming` 在写入前预留本次负载大小。
   - 10 分钟保留期只作用于缩略图（`THUMBNAIL_RETENTION_WINDOW_MS = 600_000`，缩略图总预算 `768 KiB`），不是整条剪贴板对象的引用生命周期。
   - `sequence_id` 读取路径存在 0..=126 的 `clamp`（`services::clipboard::history`），而编码器允许 0..=127；这是已知的内部边界差异，抓包确认前不要改动。

---

## 4. 本地桌面集成与防回环机制 (Anti-Loopback)

为防止「A 设备复制 → 同步给 B → B 写入本机剪贴板 → B 误以为是本地新内容又同步回 A」的无限镜像风暴，系统建立了严格的防回环与去重状态机：

```mermaid
stateDiagram-v2
    [*] --> Idle: 系统就绪

    state "本地复制事件" as LocalCopy {
        Poll: arboard 轮询 (默认 500 ms)
        CalcHash: 计算内容 SHA-256 指纹
        CheckRemote: 对比本地抑制哈希
    }

    state "远程写入事件" as RemoteInject {
        Recv: 接收到远端广播
        RecordHash: 登记被抑制的单个哈希
        WriteLocal: 写入本地剪贴板 (3 秒内忽略本进程写入)
    }

    Idle --> Poll: 轮询周期
    Poll --> CalcHash: 内容变化
    CalcHash --> CheckRemote
    CheckRemote --> Idle: 命中抑制哈希 (回环抑制, 丢弃)
    CheckRemote --> Broadcast: 新内容 (更新本地库并广播远端)
    Broadcast --> Idle

    Idle --> Recv: 收到远端内容
    Recv --> RecordHash
    RecordHash --> WriteLocal
    WriteLocal --> Idle
```

### 关键实现点

- **轮询而非事件监听**：本机剪贴板由 `arboard` 轮询（`config.poll_interval_ms`，默认 500 ms，运行时 `clamp(100, 5000)`）。不使用 `XFixesSelectSelectionInput`，也不使用 `wl_data_control_device_v1` 监听器。
- **本地单哈希抑制**：`ClipboardMonitor` 只登记**一个**被抑制的哈希及其到期时间（`suppressed_hash` / `suppression_until`）；远端写入后 3 秒内的同值轮询结果被丢弃。图片写入另有短暂的整段抑制窗口，避免通道格式差异导致的误判。
- **远端事件去重**：进程内事件流保留最近 64 条记录（`MAX_RECENT_XIAOMI_EVENTS`），在 4 秒窗口（`XIAOMI_EVENT_DEDUP_WINDOW`）内视为重复并丢弃。
- **SQLite 历史治理**：`clipboard.db` 保存历史条目，支持收藏置顶；保留周期选项为 1 小时 / 12 小时 / 24 小时 / 7 天 / 30 天（`RETENTION_OPTIONS`），默认 12 小时（43200 s），运行时边界 `clamp(1h, 30d)`。
- **临时免记录**：`clipboard.set_polling_suspended` 与 `clipboard.cleanup_ephemeral` 提供暂停轮询与清理临时条目。
- **桌面弹窗开关**：「设置 → 通用 → 桌面提醒 → 剪贴板」控制收到文本、媒体开始接收及媒体/文件接收完成的桌面通知，不影响剪贴板同步、写入与历史入库，也不影响「状态栏图标闪烁」。详见[模块 03](03_notification_relay.md#46-桌面通知业务级开关)。

---

## 5. 调试与验证方法

当前仓库只有一个 bin target，没有 `tests/`、`[lib]` 与 `[[test]]`，不存在可运行的 `cargo test --test ...` 目标。按下述手工步骤验证。

### 启动与日志观察

```bash
cargo build --release --bin xiaomi_interconnect
RUST_LOG=info,xiaomi_interconnect::services::clipboard=debug ./target/release/xiaomi_interconnect
```

- 复制任意文本：观察剪贴板入库与出站发布日志，确认序列号递增、`need_adv=0`。
- 复制大图或文件：确认宣告走高级通道，远端粘贴时 `Channel RPC` 回传 64 KiB 分块。
- 手机端复制内容：确认桌面端历史列表秒级更新，且不会立即在手机上又出现一次相同内容（防回环生效）。
- 断开手机 WLAN、仅保留蓝牙：确认短文本可由 `0xFCC0` 广播 A2 内联到达；复制长文本后观察 GATT 直接请求日志包含广告中的 `sequence_id` / `item_id` / MIME，并验证响应 `status=0`、`text_len` 等于正文长度。已在 K60 Pro 断开 Wi-Fi 时收到 161 字节；其他机型单独记录，不把空兜底查询当成 BLE 通道全面不支持。
- 双手机竞争：保持手机亮屏、解锁，在一台手机的后台 GATT 轮询期间从另一台复制长文本，检查 `BLE clipboard background poll yielded to an advertised pull`、新正文入库及后台轮询恢复。2026-11-06 在 Windows 10.0.26200、K60 Pro（Android 16，亮屏解锁）上，一次 369 字节复制从发起到收到约 2.1 秒；该单次结果不保证所有连接或息屏场景的时延。
- WLAN 恢复后再复制文本：确认日志出现 `MessageCenter 收到剪贴板内联文本` 或 `小米长文本剪贴板已通过通道拉取完成`；WLAN 的旧投递不应阻止后续不同的 BLE 条目。
