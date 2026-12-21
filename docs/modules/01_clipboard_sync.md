# 模块 01：跨端剪贴板同步 (`universalClipboard`)

> 文档状态：已跑通验证（WLAN 长文本可用；纯 BLE 支持广播内联短文本及按广告元数据 GATT 拉取长文本，Windows + K60 Pro 已验证）
> 核心协议服务：`com.milink.service:universalClipboard` / MessageCenter 静态 `topic_id = 2`（`UNIVERSAL_CLIPBOARD_TOPIC_ID`）
> 涉及关键源码：
> - `src/services/clipboard/message_center.rs`：MessageCenter 静态/动态 topic 记录编解码
> - `src/services/clipboard/topic_payload.rs`：BaseData / ExtendData 编解码与 243 项 MIME 字典映射
> - `src/services/clipboard/history.rs`：出站历史缓存、发布文件封装与按需粘贴提供器
> - `src/services/clipboard/thumbnail_sync.rs`：远端剪贴板缩略图同步控制器
> - `src/services/clipboard/paste_event.rs`：按需粘贴（Virtual Paste）异步拉取状态机
> - `src/continuity/channel_rpc/`：大文本、图片、文件高级数据代理通道
> - `src/bluetooth/gatt_client/clipboard_gatt.rs`：BLE GATT 离线剪贴板分片接收与推送
> - `src/host/local_clipboard.rs`：系统剪贴板轮询（arboard）、注入与防回环
> - `src/runtime/clipboard_store.rs`：历史入库、去重与清理生命周期

---

## 1. 业务全景与数据流架构

跨端剪贴板支持文本、富文本 HTML、图片及大文件的双向端到端实时流转，具备两级自适应传输能力：

1. **短文本通道（MessageCenter 广播）**：单条文本 ≤ 16000 字节（`INLINE_TEXT_LIMIT_BYTES`）时，直接走 MessageCenter 广播帧内联同步，毫秒级送达。
2. **高级数据通道（按需拉取）**：文本超过 16000 字节、图片、文件或多格式复合数据时，通过 MessageCenter 宣告元数据与缩略图，接收端聚焦粘贴时再通过已建立的 Channel RPC 高速传输正文，节省网络开销。
3. **脱机低功耗蓝牙通道（BLE GATT）**：手机 Wi-Fi 关闭时仍会通过 BLE `0xFCC0` 广播唤醒桌面端；短文本可由加密 A2 字段内联送达。广播标记需拉取的长文本时，桌面端使用广播中的 `sequence_id`、`item_id` 和 MIME 直接请求 GATT `RequestTextContent`。Windows + K60 Pro 已通过 GATT 收到 20,812 字节，并在手机 Wi-Fi 关闭时验证 161 字节；其他机型尚待验证，详见 §1.1。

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

### 1.1 传输能力矩阵（2026-11 实机结论）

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
- **设备信息同步**：`00150323` 设备信息交换是否随本次拉取发起，由链路状态决定（`ble_inbound/pull.rs::needs_device_info_sync`），不再套用统一 60 秒闸门：已有 WLAN 会话为 60 秒兜底；端点显示手机在网但无会话为 15 秒快速重确认；端点显示手机不在网为 30 秒（手机可能随时重开 Wi-Fi，成本是每次 GATT 会话内多一次 00150323 往返）；无有效认知（从未同步或端点记录超过 5 分钟）为 10 秒。上次交换未成功时始终继续尝试。`00150323` 路由在 Quick-Connect 接受或 SameAccount 认证完成时即发起（`clipboard_gatt.rs::build_device_info_route_packet`），不再等剪贴板代理就绪——实测代理建立耗时 0.1–4 秒不等，提前发起可将该段移出关键路径；请求 3 秒无回复时补发一次，路由被接受后不再补发，代理打开处保留兜底。
- **WLAN 端点显示新鲜度**：`ble-wlan-endpoints.json` 中端点在 45 秒内（`devices.rs::WLAN_ENDPOINT_FRESHNESS_MS`）视为"仍在 Wi-Fi"，用于设备列表的通道徽标与 `Connected` 状态推导；窗口须覆盖降级拉取周期（30 秒），否则徽标会在两次信息交换之间回落。手机离开 Wi-Fi 由下一次信息交换清空端点，误报窗口由检测延迟决定。
- **手动强制刷新**：设备互联页顶部的刷新按钮触发 `service.refresh_devices`（`ble_inbound/pull.rs`）：对所有已知 BLE 设备清空设备信息同步节流、忽略门控立即排入一轮拉取，并在 `00150323` 交换落地后清除强制标记。已在途的拉取不受影响，该设备的强制交换在下一次拉取执行；BLE 未运行时请求被忽略，仅刷新快照。
- **跨通道投递**：WLAN 最近成功投递过一个条目，不能证明之后的 BLE 公告是同一条目；BLE 不再按设备和时间一概跳过。文本交付还使用有界时间窗口去重。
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
