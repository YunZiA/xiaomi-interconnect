# 模块 06：妙享投屏与反向控制 (`screen_mirroring`)

> 文档状态：协议栈、解复用、反向触控与独立 `wgpu` 硬件渲染窗口已实现（待更多机型与 GPUI 主工作台内嵌联动进一步收口）
> 核心协议服务：`com.milink.service:miplayService`（NetBus 服务 URN `00070727`）/ `com.xiaomi.mirror:cast`（`mirror_cast`）
> 涉及关键源码：
> - `src/services/mirror/lyra_adv.rs`：Lyra `00070727` 广播 22 字节位打包结构与 mDNS `wlanMac` 扩展
> - `src/services/mirror/signaling.rs`：`miplayService` 信令协议状态机与 `_miplay_lan._tcp.local.` 5 字节 TLV 帧
> - `src/services/mirror/rtsp_sink.rs`：Wi-Fi Display (WFD) + 小米 MiPlay RTSP 1.0 Sink 客户端（M1–M7 握手）
> - `src/services/mirror/rtp_receiver.rs`：RTP + MPEG-2 TS（PAT/PMT/PES）与 RFC 6184 H.264/HEVC NALU 解复用器
> - `src/services/mirror/protocol.rs` / `protocol/`：控制通道服务入口、消息模型、编解码、对端状态与入站/出站分发
> - `src/services/mirror/touch_injector.rs`：反向多指触控、滚轮、按键与 `ControlMessage` 二进制编码器
> - `src/services/mirror/session.rs` / `session/`：投屏生命周期、MiPlay 接收器、RTSP 循环、RTP 重排与 WGPU 视频窗口
> - `src/services/mirror/audio_sink.rs`：投屏音频低延迟解码（ADTS AAC-LC / 小米 `0x83` 与 WFD `0xA0` LPCM）及跨平台声卡播放（Linux `libpulse-simple` / Windows `winmm` `waveOutWrite`）
> - `src/services/mirror/wgpu_window/` 管理窗口生命周期、最新帧信箱、布局几何、反向输入、wgpu 渲染与 Linux、Win32、macOS 原生窗口后端。WGSL 位于独立的 `mirror.wgsl`，协议会话访问集中在 `session_control.rs`。
> - `src/services/mirror/media/decoder/`：独立 H.264/HEVC 解码层（Linux `libavcodec` / Windows Media Foundation / `ffmpeg` 回退），统一输出紧密排列的 YUV420P 帧。
> - `src/gpui_app/views/device_detail.rs`：设备详情页投屏状态展示、发声端切换与控制栏操作
> - `src/services/mirror/ble_gatt.rs`：无局域网 IP 时通过 BLE GATT 触发手机创建 Wi-Fi Direct (P2P) Group Owner (`DIRECT-xx`) 的投屏建组协商

---

## MacBook 同网投屏

从 Mac 的「设备互联」选择手机并点击「投屏」，无需先在手机的融合设备中心选中 Mac。手机端「妙享桌面」授权列表与设备中心候选列表的区别见[模块 13](13_macbook_identity.md#手机端的-macbook-可见性)。

参考本机小米互联服务 Mac 4.0.5（800）及手机妙享 18.06.01。桌面没有 Android MRM 设备证明能力，不注册 `com.xiaomi.trustservice:mitrustservice`。此前用空签名和空证书回复时，手机会显示安全检测失败。手机端安全服务、账号证书校验及投屏确认流程均保持启用。

手机的 `Display` 和 `MirrorCallService` 都使用事件 23。携带通话端点的事件不能更新屏幕鉴权状态。仅在 MacBook 身份、同账号认证的 WLAN 投屏通道、事件 23 且会话号为 0 时识别 Mac 专用显示参数。显示参数须匹配手机的零端口及完整编码，绑定到当前信令租约。普通公钥要约仍需协商并等到本轮应答提交。连接替换或切换身份会清除旧材料。

2026-12-25（东八区）在 macOS 27.3 和 Xiaomi 17（Android 17）上打开本机测试页，从 Mac 发起整屏投屏及一次触控。手机回报点击，Mac 独立窗口采样区域中蓝色占比由 35% 降至 0%，绿色由 0% 升至 35%。视频持续增长至 775 帧，关键帧 5 个，丢包计数为 0。未见安全检测失败提示或换网，P2P 入组为 0。该项只验证了单点反控，详见[模块 13](13_macbook_identity.md#macbook-投屏与互传复验)。

## 手机设备中心发起整屏投屏

妙享 18.06.01 的手机端按目标类型为 `com.xiaomi.mirror:cast` 选择初始介质。设备中心能否显示该目标还受双方能力影响，详见[模块 13](13_macbook_identity.md#手机端的-macbook-可见性)。

| 目标身份 | 手机初次建连 | 桌面处理 |
| --- | --- | --- |
| 小米电脑（4） | `RemoteDevicePC` 请求 Wi-Fi Direct（32），同一局域网也会请求 | 已识别同网时拒绝升级。异网收到手机建组参数后按平台能力和服务许可决定是否入组。单无线网卡可能暂时离开当前 Wi-Fi，释放连接时尝试恢复。 |
| MacBook（14） | `RemoteDeviceMac` 使用 WLAN（128） | 保留局域网投屏，不因投屏请求加入手机临时网络。 |

手机发起的直连升级要求对端未被判定为同网，且完整的投屏服务名、电脑身份、跨设备流转和投屏开关都匹配。入组前及关联期间复核这些条件。若手机只接受介质 32，同网请求可能无法完成。

电脑主动投屏时，缓存地址本身不足以证明同网。跳过缓存拨号后，若手机通过 BLE 再次上报相同地址和端口，[投屏选路](../../src/services/mirror/lan.rs)会按应答时各活动网卡的实际 IPv4 掩码重新判断。只有本轮已尝试且失败的端点才会因拨号失败被排除，同一地址换端口仍可尝试。实时发现确认同网或已选中 BLE 上报的 WLAN 端点后，局域网连接失败即终止本次请求，保留当前 Wi-Fi。

升级只负责建立信令通道，仍需收到手机的投屏预备事件才请求显示。启用视频窗口时，只有 RTSP 进入播放阶段且本地输出就绪才报告播放中。窗口启动失败会结束本轮媒体接收并清理对应屏幕。验证时只统计本次进入播放后增长的帧，不能沿用上次拆链时保存的计数。安装包分身份结果见[模块 13](13_macbook_identity.md#安装发布版分身份复验)。

以下是实施同网拦截前的手机端直连排查记录。

2026-12-25，macOS 27.3、HyperOS 4、妙享 18.06.01。电脑身份下双方已同网认证，从手机设备中心选择本机并点击“妙享桌面共享至电脑”。原程序回复普通 WLAN 应答，手机等待直连升级约 20 秒后报告 `15006`。修复后手机开始建组，Mac 收到组参数。在未获定位授权时，macOS 系统日志显示扫描结果过滤了网络名称，定向扫描未命中，尚未进入投屏信令阶段。

同日复测，直连首次定向扫描未命中时由系统询问定位权限，仅用于识别 Wi-Fi 网络。用户授权后，下一轮 Mac 尝试关联，手机在建组期间报告 `AP-STA-POSSIBLE-PSK-MISMATCH`。未完成入组，未收到投屏预备事件。失败后 Mac 的网关与地址恢复到实测前的值。该提示不能证明哪一端的参数有误。随后将 macOS 驱动改为原样传递入组口令，尚未验证这项调整能否解决认证问题。

在同一电脑身份下，从 Mac 使用已安装版本的“投屏”入口连接同一台手机，独立窗口可见，RTSP 进入 Playing，视频帧数从 42 增至 232，Wi-Fi Direct 入组计数保持为零。此项只验证了 Mac 发起的局域网路径。

## 1. 业务全景与能力概述

妙享投屏模块让桌面端作为小米手机/平板的原生无线显示接收端（Sink），无需开启 USB 调试（ADB）即可实现低延迟音视频流接收与桌面反向键鼠/触控操作：

1. **双通道服务宣告 (`lyra_adv`)**：
   - 在 Lyra mDNS 广播 `AppData` 中注入 `0x27`（对应服务 URN `00070727`）的 22 字节紧凑位流（`LyraAdvCommand`），声明支持投屏流转能力（`SUPPORT_MIRROR_FLOW`）。
   - 内部 `device_type` 设为 `3`（TV/Sink），触发手机侧 `LyraDiscovery` 优先选择局域网 WLAN IP 建立高速投屏链路。
2. **信令握手与参数协商 (`signaling` + `rtsp_sink`)**：
   - 在 `com.milink.service:miplayService`（`trust_level = 48`）通道上完成设备信息交换、验证码自动确认与 `DisplayPreparedData`（默认端口 `7236`）拉起。
   - 作为 WFD RTSP Sink 连接手机 `WifiDisplaySource`，自动完成 M1–M7 标准与小米扩展参数（`wfd_video_enctype`、`wfd_video_bitrate`、`wfd_idr_request`）协商。
   - **BLE $\to$ Wi-Fi Direct (P2P) 异网/无路由直连投屏 (`src/services/mirror/ble_gatt.rs` + `src/services/ringfind/ble_gatt.rs`)**：当目标手机未与桌面端处于同一局域网（仅 BLE 广播可达）时，桌面端先通过 BLE GATT 建立 `MessageCenter`（同步 `medium_types = 0` 的本机 `TrustedDeviceInfoFrame`，P2P 能力由 `PhysConn` 与后续 `ServerQuery` 宣告），再发起 `com.xiaomi.mirror:cast` 请求并附带 `LogiConnUpgradeFrame(frame_type = 2, ServerQuery)`（`can_be_client = true, can_be_server = false`）。手机侧 `ServerClientSelectorP2P` 自动拉起 `DIRECT-xx` P2P GO 热点并通过 `ServerAvailable (frame_type = 1)` 返回 SSID、密码与 `192.168.49.1` KCP 端口；桌面端自动入组并在 P2P KCP 链路上发送 `LogiConnResponseAck + ClientIntroduction (frame_type = 3)` 完成通道升级与 RTSP 投屏，会话期间持有 `JoinGuard` 保活 P2P 网卡并在投屏结束时自动恢复原 Wi-Fi。
   - **手机端主动发起镜像投屏 (`com.xiaomi.mirror:cast` 入站 `EVENT_PREPARE_ADVANCED_CONNECTION`)**：当用户在手机端设备中心或 NFC 触碰主动开启镜像时，手机连接 `com.xiaomi.mirror:cast`（必要时经 BLE GATT 协商 P2P GO 入组）并发送 `ProtoSimpleEvent(event = 16, v_uint32 = 2)`（`REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR`）阻塞等待应答；桌面端回复 `ProtoSimpleEvent(event = 17, v_uint32 = 1)`（`RESULT_PREPARE_ADVANCED_SUCCESS`）并紧接着下发 `ProtoTrust`、`ProtoHandshake`、`SYNC_SCREEN_INFO` 与 `OPEN_MIRROR_SCREEN (4)`，触发手机创建虚拟屏幕、启动 `:7236` RTSP 服务端并回推 `ON_CREATE` 拉起桌面投屏窗口。
3. **媒体流解复用与多窗口硬件渲染 (`rtp_receiver` + `session` + `wgpu_window`)**：
   - **多台设备和同一设备的多个屏幕**可以共享设备信令。每个显示会话独立维护 RTSP 接收线程、统计计数和原生 `wgpu` 渲染窗口。
   - 接收 TCP Interleaved（`$0`）或 UDP RTP 流，解复用 188 字节 MPEG-2 TS（PAT/PMT/PES）或 RFC 6184 裸 NALU，重组 H.264 / HEVC Annex-B 帧与 AAC / PCM 音频。
   - 通过内存级低延迟解码器输出紧密排列的 YUV420P（I420）平面，交由独立 `wgpu` 窗口通过 WGSL 片段着色器在 GPU 端直接完成色彩空间转换与绘制。
4. **按设备隔离的反向控制 (`touch_injector` + `protocol`)**：
   - 每个投屏窗口绑定所属设备标识，捕获鼠标点击、拖拽、滚轮、键盘按键及底部导航栏（`◁ 返回` / `○ 主页` / `□ 多任务`），编码为 `mirror_cast` Protobuf 或 MiPlay `ControlMessage` 并按对端路由精准回传，多设备并发投屏互不串流。
```mermaid
sequenceDiagram
    autonumber
    participant Phone as 小米手机 (WifiDisplaySource)
    participant Sig as 桌面端 miplayService 信令
    participant Rtsp as 桌面端 WfdRtspSession / MiPlayCastSink
    participant Win as 桌面端 解码器 & wgpu 投屏窗

    Note over Phone,Sig: 1. 发现与信令阶段 (Channel: com.milink.service:miplayService)
    Sig-->>Phone: mDNS AppData 广播 URN 00070727 (LyraAdvCommand 22B)
    Phone->>Sig: ClientDeviceInfo (type=1, 携带机型与媒体能力)
    Sig->>Phone: VerifyCode (type=4, verify_step=CONFIRM_SUCCESS=3)
    Sig->>Phone: ServerRequestDisplay (type=2, 请求分辨率/帧率/码率)
    Phone->>Sig: ClientDisplayReady (type=3, 携带 RTSP IP 与端口 7236)
    Sig->>Phone: HistoryCmd (type=5, dataType=BIND_SUCCESS=39)

    Note over Phone,Rtsp: 2. WFD RTSP 1.0 握手阶段 (TCP :7236)
    Sig->>Rtsp: 触发后台连接 (ip:7236)
    Phone->>Rtsp: M1: OPTIONS * RTSP/1.0
    Rtsp->>Phone: M2: 200 OK + OPTIONS * RTSP/1.0
    Phone->>Rtsp: M3: GET_PARAMETER (wfd_video_formats / codecs / rtp_ports)
    Rtsp->>Phone: M3 200 OK (宣告 H.264/HEVC、AAC/LPCM 与 TCP Interleaved)
    Phone->>Rtsp: M4: SET_PARAMETER (选定编码格式与码率)
    Phone->>Rtsp: M5: SET_PARAMETER (wfd_trigger_method: SETUP)
    Rtsp->>Phone: M6: SETUP rtsp://.../streamid=0 (RTP/AVP/TCP;interleaved=0-1)
    Phone->>Rtsp: M6 200 OK (Session ID)
    Rtsp->>Phone: M7: PLAY
    Phone->>Rtsp: M7 200 OK

    Note over Phone,Win: 3. 媒体传输与反向控制阶段
    Phone-->>Rtsp: TCP Interleaved ($0) -> RTP -> MPEG-2 TS (PAT/PMT/PES)
    Rtsp->>Win: 回调输出 H.264/HEVC Annex-B 访问单元
    Win->>Win: 低延迟解码 -> YUV420P 邮箱 -> wgpu WGSL 渲染
    Win->>Phone: 鼠标/键盘/导航栏 -> MirrorCast Protobuf / ControlMessage
```

---

## 2. Lyra `00070727` 广播报文格式 (`lyra_adv.rs`)

手机端 `MiPlayLyraBase` 监听 NetBus 服务 URN `00070727`（mDNS `AppData` 扩展标签 `0x27`）。`LyraAdvCommand` 采用按位紧凑编码（`TransferBitOutputStream`），固定总长 **22 字节**：

| 字节偏移 | 位宽 | 字段名 | 取值与说明 |
| :--- | :---: | :--- | :--- |
| `0` | 8 bits | `commandType` | 固定为 `15`（`COMMAND_TYPE_LYRA_ADV`） |
| `1` | 8 bits | `commandLength` | 固定为 `20`（`ceil(156 bits / 8)`） |
| `2` | 4 + 4 bits | `major_version` \| `sub_version` | 高 4 位 `0`，低 4 位 `3`（`V3_PLAIN`）或 `4`（`V4_AES_4K`） |
| `3..5` | 16 bits BE | `device_id` | 本机 16 位 MiPlay 短标识（由设备 ID 哈希派生） |
| `5..7` | 16 bits BE | `extra_data` | 能力位掩码：`SUPPORT_MIRROR_FLOW (1) \| SUPPORT_PIP (16) \| SUPPORT_DISCOVERY_SWITCH (128)` |
| `7..9` | 16 bits BE | `extra_data_backup` | 与 `extra_data` 保持一致 |
| `9..21` | 96 bits | `mac` | 12 字节大写 ASCII 十六进制字符（无冒号，如 `b"AABBCC112233"`） |
| `21` | 4 + 4 bits | `device_type` \| `padding` | 高 4 位填 `3`（`DEVICE_TYPE_TV`），使手机 `LyraDiscovery` 选取局域网 IP 而非强制 P2P |

---

## 3. 信令协议与 WFD RTSP 状态机

### 3.1 `miplayService` JSON 信令信封 (`signaling.rs`)

在 `com.milink.service:miplayService` 通道上，所有消息封装为外层 JSON：
```json
{
  "type": 1,
  "data": "{...内层序列化 JSON 字符串...}"
}
```

| `type` 值 | 常量名 | 方向 | 载荷作用 |
| :---: | :--- | :---: | :--- |
| `1` | `CLIENT_DEVICE_INFO` | 手机 $\to$ 电脑 | 上报手机 `deviceId`、`deviceName`、`playType`、`connMediumType` |
| `4` | `VERIFY_CODE` | 双向 | 投屏鉴权步进；桌面端直接回复 `verifyStep = 3`（`CONFIRM_SUCCESS`）免除手动输入 PIN |
| `2` | `SERVER_REQUEST_DISPLAY` | 电脑 $\to$ 手机 | 下发期望的分辨率、帧率与编码配置 |
| `3` | `CLIENT_DISPLAY_READY` | 手机 $\to$ 电脑 | 通知手机 RTSP 服务已就绪，提供 `ipAddress`、`displayPort`（默认 `7236`）及可选 `encryptKey` |
| `5` | `HISTORY_CMD` | 电脑 $\to$ 手机 | 收到 `CLIENT_DISPLAY_READY` 后应答 `dataType = 39`（`BIND_SUCCESS`），同时拉起 RTSP 客户端 |
| `6` | `CMD` | 双向 | 运行时控制指令，如 `10001`（`CONFIGURATION_CHANGED`，手机横竖屏切换，附带宽高比字符串） |

### 3.2 WFD RTSP M1–M7 握手与丢包恢复 (`rtsp_sink.rs` / `session.rs`)

- **显示就绪与鉴权参数到达顺序**：`ON_CREATE` 与 `mirrorCallKey` 可能先后到达。`session/display_ready.rs` 在独立工作者中短暂等待同一对端、同一屏幕会话的最新配置，不阻塞信令处理；屏幕关闭或会话被替换时取消启动。RTSP 使用该轮参数，不借用其他对端或上一次会话的鉴权信息；正式信令已启动时不再并发发起备用直连探测。
- **状态区分**：投屏请求可复用同对端的认证连接及未服务旧操作的 cast 数据通道；已撤销操作的旧租约不能接管下一次投屏。原生 WLAN 主动认证等待具体 `ConnectionTask`，开通信令等待独立的 `DeliveryReceipt`，无需依赖 `ChannelOpened` 事件；提交传输接口成功仍不等于手机接受投屏。鉴权信令和屏幕配置以认证租约与屏幕 `session_id` 关联，等待真实鉴权材料而非固定延迟后猜测就绪。数据工作者建立只表示信令通道就绪；TCP 连接完成只表示 RTSP 正在协商，只有 RTSP 进入 Playing 才报告媒体正在播放，鉴权拒绝仍为失败。媒体和窗口以具体操作身份绑定，旧窗口退出不能停止新媒体流。历史 MiPlay `CLIENT_DISPLAY_READY` 仍按其协议使用显式提供的可选密钥。
- **2026-12-11 真机日志确认的信令差异**：Linux 上手机主动发起两次投屏，均先发送尚未携带屏幕会话标识的 `mirrorCallKey`，随后发送带具体会话标识的 `ON_CREATE`。原实现按非零屏幕标识精确匹配，等待到期后取消启动，未进入 RTSP。修复按真实认证信令租约保留尚未关联的材料，只允许一次无歧义关联；租约更换、冲突或重复使用均不能成为其他会话的凭据。未改动 RTSP 鉴权检查。修复后的实际媒体播放仍需真机复测。
- **2026-12-11 电脑主动发起的线路实测（Linux / Redmi K60）**：在手机未连接 WLAN 时从电脑发起投屏，BLE 逻辑通道协商成功并返回 GO 参数；NetworkManager 日志显示无线设备进入扫描及认证后退回断开状态，未完成关联，故未进入 KCP / RTSP。同期后台 GATT 业务在投屏入组期间重新连接同一手机。代码检查确认原实现收到 GO 参数即释放 GATT 设备锁、交互优先级及通知订阅，并未等待数据线路接管。修正后 P2P 交接保留这些资源直至 KCP 数据通道实际完成协商；取消投屏同步撤销入组准入，失败则释放资源并报告真实错误。WLAN 开通请求提交后也有相同的媒体启动期限，不再无限停留在协商状态。无线关联失败是否由提前释放租约造成尚未证实；修复后的 P2P 关联和实际播放仍需真机验证。
- **屏幕操作状态**由 `session/screens.rs` 和 `session/operation.rs` 管理。`MirrorScreenKey` 由对端、认证租约、屏幕编号和显示会话编号组成。每个屏幕拥有独立的 `CastOperation`，主动开通的设备令牌可以撤销其全部子操作。换端口时只撤销原屏幕的等待任务和媒体工作者。RTSP 使用 `MediaTicket` 上报播放、暂停和结束，旧窗口及旧线程不能结算新代次。设备状态从所属操作汇总，窗口 IP 列表仅用于展示。
- 2026-12-10 Linux 回归排查：应用日志确认一次显示就绪先于鉴权信令，随后 RTSP OPTIONS 返回 401，另一轮已有鉴权参数时同样返回 401。已修复信令时序及参数残留问题并通过回归测试；尚未确认手机端能否恢复成功握手，不应将本轮测试结果当成真机投屏验证。
- 2026-12-11 Linux 电脑主动发起复测：WLAN 请求已交付，同轮 `mirrorCallKey` 与 `ON_CREATE` 都已到达，随后手机拒绝 RTSP OPTIONS（401）；未进入播放。另一次 Wi-Fi Direct 路线已成功关联手机 GO 并发送 KCP 交接信令，但未取得数据端口。这是不同阶段的故障。媒体侧排查发现定长 `keyBytes` 在原代码经过有损 UTF-8 转换；修正为按原字节传入 RTSP，并拒绝从不明封装截取材料。诊断只记录长度、鉴权能力与失败阶段，不记录凭据；拒绝仍终止握手，待实测确认具体封装及播放结果。
- 同日 Linux/WLAN 再次从电脑发起：真机发送 91 字节 `keyBytes`，并返回 `ON_CREATE`；当时的定长密钥解析明确拒绝，RTSP 未启动。兼容设备的 `SinkKeyHolder` 处理流程（本地参考源码 `AbstractC0896v` / `C0657n`）区分 SPKI 编码的 P-256 公钥与媒体密钥，接收端须以本轮公钥应答并计算共享材料。客户端现在按实际 DER 类型判定，只有通过解析的公钥才进入协商；公钥应答必须由原认证信令租约提交，且凭据仅关联本轮屏幕会话。没有将公钥前缀当作密钥，也不回退为无鉴权。真实手机是否接受应答、RTSP 能否进入播放仍以复测为准。
- **2026-12-21 Linux / WLAN 端点顺序复核**。电脑主动投屏时，三次均收到 `ON_CREATE`，随后手机在 RTSP OPTIONS 返回 401，未进入播放。手机只声明 `authKeyType=1`，即使收到信令密钥也应使用本次 TCP 连接的端点。根据本地参考包 `com.milink.service` 18.1.2.2.2608192125 中的 `TCPSession::writeMore` 和 `WifiDisplaySink::genAuthKey`，顺序为 RTSP 服务端地址与端口、客户端地址与端口。桌面主动连接时手机在前，电脑在后。修正后固定测试向量和 TCP 回环播放测试通过。尚未用真机确认此次 401 是否消失。
- **传输模式**：优先协商 `RTP/AVP/TCP;interleaved=0-1`，使 RTSP 控制信令与 RTP 媒体流复用同一条 TCP 连接（通道 `0` 承载 RTP 数据，通道 `1` 承载 RTCP），规避桌面防火墙拦截 UDP 端口的问题；同时保留 UDP 双端口回退能力。
- **低延迟流式接收**：TCP 媒体流在 Linux 下启用并按次续期 `TCP_QUICKACK`（消除单向媒体接收触发内核 40ms Delayed ACK 造成的发送端窗口停顿），配合 `1 MiB` 防膨胀接收缓冲与 `RtspStreamDeframer` 的 O(1) 游标解帧，避免高频 RTP 帧逐包搬移内存。
- **IDR 关键帧请求**：当解复用器检测到 RTP 序号不连续、P 帧队列突发积压超过约 100ms（6 帧）或解码异常时，通过 RTSP 连接在 2ms 轮询周期内发送 `SET_PARAMETER` 携带 `wfd_idr_request\r\n`，强制手机编码器立即输出完整 SPS/PPS + IDR 关键帧。

---

### 3.3 手机发送应用与多屏关联

2026-12-21 在 Linux 电脑与手机已连同一 WLAN、未开启主屏时，从手机发送应用。电脑应答了 `com.xiaomi.mirror:cast` 子路由，但未收到 `ResponseAck`。约 20 秒后手机在 `kMediumUpgradeAsClient` 阶段报告逻辑连接超时，电脑未收到事件 16。此时尚未进入应用屏幕协商。该次失败不能用来判断手机是否支持消息 62。

本地 MirrorOS3 参考实现的 `k2.m` 可以复用对端建立的投屏通道。早期实现曾通过 `session/standby.rs` 在后台主动为所有局域网手机保持空的 `com.xiaomi.mirror:cast` 待机通道；2026-12-23 多机同局域网实测确认，手机端 `com.xiaomi.mirror` 仅允许同时存在一条活跃的 `com.xiaomi.mirror:cast` 通道，另一台电脑发起建链会立即触发手机侧 `DestroyChannel`（对端收到 `status=52011`），导致两台电脑的后台待机循环互相抢占并打断正在使用的投屏与应用窗口。现已对齐原生客户端策略：取消后台主动待机，`com.xiaomi.mirror:cast` 仅在用户发起投屏或点击最近应用时按需建链，并在最后一个窗口关闭后主动释放；手机主动发起应用流转时仍正常接收其入站通道。

### 电脑端解锁手机

设备列表和详情页在投屏归属身份支持跨端解锁（`MacBook`、`XiaomiPad`、`XiaomiPc`）时，对已连接的小米手机、平板显示“解锁手机”入口；`OtherPc` 身份不启用该入口且后端会直接拒绝。点击后通过 `com.xiaomi.mirror:cast` 信令发起显式解锁流程（冷启动时按 `Handshake -> StatusAction(event_mode = 1, capabilities = 1)` 顺序下发，并吸收手机早推的 `code = -2000` 开关状态）：

1. **配套信任通道与安全边界（`com.xiaomi.trustservice:mitrustservice`）**：在 `MacBook`、`XiaomiPad` 与 `XiaomiPc` 身份下启用并广播该服务，由 [trust_service](../../src/services/trust_service/mod.rs) 实现 QuickAuth Side-A 协议（同时继续静默忽略 `event_name == 16 / 17` 的 Android MRM 硬件证明查询，不伪造证明）。该通道强制 `TrustPolicy::SameAccount` 并在处理器内二次校验同账号信任级；除只读状态查询 `578` 外，绑定密钥协商与解锁签发事件（`595/594/546/562`）全平台统一受显式解锁会话门禁（`unlock_gate`，默认 fail-closed）保护，仅当本机桌面端已发起针对该对端的显式解锁请求时才放行，且后台本机验证线程并发受上限约束。
   - **设备类型兼容边界**：手机端 `com.xiaomi.mirror` 的 `LocalTrustManager.getAuthCompatibility` 白名单包含 `MacBook`（14）与 `XiaomiPad`（2），不包含 `XiaomiPc`（4），因此 `XiaomiPc` 会收到纯 `compatibility == 4`（bit 2 = `remote not tested`）。客户端在 `MacBook` 与 `XiaomiPad` 身份下严格要求 `compatibility == 0`；**仅在 `XiaomiPc` 身份下放行纯 `compatibility == 4`**（其余任何非零错误位如 `1/2/5/8` 仍严格拒绝），以便继续走手机端未拦断的 `BindAction` / `AuthAction` 流程（绑定弹窗缺少 `pc` 标题资源时手机端会跳过 `mainTitle` 并回退默认确认界面）。
2. **首次绑定与密钥持久化**：手机查询状态（`578 -> 577`）后，若 `local_keyguard_status == 0 && remote_keyguard_status == 0` 且尚未绑定（`bind_status != 0`），桌面端自动下发 `BindAction`；手机拉起锁屏密码确认界面并执行 `595 -> 593 -> 594` 会话密钥协商及 `546 -> 547` 绑定（使用 AES-256-ECB + PKCS#7 与对密文十六进制 ASCII 字节计算的 HMAC-SHA256 传输 275 字节 `0x33` TLV 编码的 RSA-2048 公钥）。私钥按身份目录以 `0600` 权限持久化于 `trust_quickauth_keys.json`；为兼容手机 `MiTrustService` 通道 35 秒空闲回收而密码弹窗最长等待 60 秒的行为，绑定 TLS 会话密钥在通道空闲关闭后按 90 秒 TTL 保留，直至绑定消费或收到显式取消 `537`。
3. **跨端认证、验签与平台差异**：绑定就绪后桌面端下发 `AuthAction(type = 4, feature = 1)`；收到手机 `562`（`auth_token_B`）后立即回传 `563`（`flash_timestamp: true`），唤起本机身份认证通过后以 RSA-2048 PKCS#1 v1.5 SHA-256 签发 `auth_token_A` 并回传 `563`。手机 HAL 验签通过后完成解锁并返回 `AuthEvent(type = 5, code = 0)`；普通投屏的 Trust 状态查询不创建解锁请求，也不会自动发送 `VerifyAction` / `BindAction` / `AuthAction`。平台本地二次认证边界：macOS 通过 `LocalAuthentication.framework` `LAContext`（`LAPolicyDeviceOwnerAuthentication`）强制系统 Touch ID / 登录密码确认；Linux 与 Windows 当前无额外系统二次认证弹窗，依赖活跃桌面会话中用户显式点击触发的 `unlock_gate` 与 `SameAccount` 加密通道鉴权（Windows Hello / Polkit 接入待后续补充）。
4. **锁屏投屏自动解锁与窗口快捷解锁按钮**：手机投屏建链及锁屏态变更时会下发 `ProtoValueChanged`（`msg_type = 15`，`value_type = 6` `KEYGUARD_LOCK`）。桌面端采用“自动触发一次 + 窗口快捷按钮兜底”的组合策略：
   - **锁屏发起投屏自动解锁（单次武装）**：桌面端主动发起整屏投屏或新建最近应用窗口时，仅在支持跨端解锁的身份下短时武装（15 秒 TTL）；收到 `KEYGUARD_LOCK = true`（或复用已锁屏存活租约）时立即消费武装，并在释放会话锁后通过独立后台线程（`mirror-quick-unlock`）发起一次跨端解锁，不阻塞投屏信令收包。自动解锁在拉起 Touch ID 前会先事件驱动等待投屏窗口完成打开登记（上限 1.5 秒），避免认证面板抢跑在投屏窗建窗之前。若起屏时手机未锁屏（收到 `KEYGUARD_LOCK = false`）或用户取消认证，立即解除武装，会话中途再次息屏/锁屏不会主动弹窗打扰。
   - **投屏窗口快捷解锁按钮与 macOS 主窗口原位保序**：只要手机处于 `KEYGUARD_LOCK = true` 且本机身份支持解锁，三端 WGPU 投屏窗口顶部工具栏保持展开并展示蓝色挂锁快捷按钮（`id = 23`），经 `HostControl::Init / DisplayState`（`phone_locked`、`unlock_in_progress`、`focus_generation`）与 `WindowEvent::UnlockPhone` 同步。点击按钮随时可重新发起跨端解锁；手机解锁或收到 `AuthEvent(code = 0)` 后按钮立即隐藏，顶栏恢复自动收起。在 macOS 上，`TrustService` 在 `LAContext` 本机验证起止点（`t = 0ms`）零延迟广播 `ServerEvent::MirrorUnlockGuard` 并递增 `focus_generation`（锁屏/解锁期间状态同步间隔收窄至 16ms）：`--ui` 在 Touch ID 弹出前通过 `CGWindowListCopyWindowInfo` 快照主窗口正上方的其他进程窗口锚点，若 `CoreServicesUIAgent` 退场误激活 `--ui`（且无用户鼠标点击），立即经跨进程 `orderWindow:NSWindowBelow relativeTo:` 将主窗口原位钉回原上方窗口之下并让出激活态；同时投屏窗口通过 `PostUnlockFocusGuard` 收回前台焦点，确保投屏解锁既不遮挡投屏窗，也不会把主窗口从其他应用下方抬升出来。
5. **真机验证记录**：
   - **2026-12-30（macOS + Xiaomi 17，WLAN，`MacBook` 身份）**：实测确认从零绑定到解锁认证全链路一次通过——`mitrustservice` 建链、`578 -> 577` 状态协商、`BindAction` 拉起手机锁屏密码确认、`595/593/594 + 546/547` 绑定公钥入库，以及 `AuthAction + 562/563` 触发 Mac Touch ID 并由手机 HAL 验签解锁（`onAuthAction callback code: 0`）。
   - **2026-12-31（macOS + Xiaomi 17，WLAN，`XiaomiPc` 身份）**：实测确认放行纯 `compatibility == 4` 后，首次绑定与后续连续跨端解锁均成功完成（连续 3 次均 `code = 0`）。

同时，桌面点击手机「最近应用」发送 `ProtoRequestAppScreen`（消息 62）时，统一使用已实机验证的 `window_type = 2`（`WINDOW`）、`orientation = 1`（`VERTICAL`）、`request_type = 0` 且宽高密度置零，让手机按原生竖屏比例创建应用子屏（横屏应用仍可由手机通过 `SIZE_CHANGED` 自主横屏），避免 `window_type = 1` + `orientation = 0` 触发 3:2 平板横屏布局。

同日 Linux 真机复测，保持电脑主屏关闭，从手机先后发送两次应用。手机复用了 WLAN 控制通道。两次均收到事件 16、原因 1，电脑回复事件 27 并提交消息 62，手机返回来源 6 的 `ON_CREATE`，屏幕编号分别为 1 和 2，显示会话编号均为 0。事件 23 在第一次预备请求前已完成应答，两次建屏之间没有新的要约。原处理在预备时丢弃早到的材料，首屏等待鉴权超时，次屏被判为重复会话。以下实现综合了该次信令、本地 MirrorOS3 参考实现与回环测试。

1. `relay.y0.A` 收到事件 16、原因 1 后调用 `K.h`，传入 `SEND_APP=6`。手机的 `C0674s0.q0` 从待发送状态读取包名、任务号和目标组件。桌面端无需猜测包名或任务号。`RELAY_APP=7` 与电脑最近应用的 `OPEN_OUTBOUND_APP=3` 各有独立入口。
2. 参考实现通过 `B.w` 选择事件 27 或 17。本项目在已认证的原生 WLAN 和 P2P 路径选择 27，无租约兼容入口选择 17。该映射是兼容策略。冷启动时先发送带设备名的握手，再补充信任查询和屏幕参数，已有屏幕时复用设备状态。普通投屏只读取 Trust 状态，不自动发送 `VerifyAction` 拉起手机解锁界面。相同预备会话重传只回复应答。
3. `CommonMessageHandler`、`sink.g.P0/V0`、`AbstractC0730j.a` 和 `RequestAppScreenOuterClass` 给出了窗口能力与字段布局。非握手消息 64 声明 `app_drag_drop` 时发送 62 请求开窗，否则发送动作 4 并携带来源 6。两者互斥。消息 62 不带预备会话编号，实际屏幕编号以手机返回的显示配置为准。
4. `protocol/app_relay.rs` 跟踪应答和开屏提交，建屏期限为 25 秒。若显示会话编号不同，仅在来源匹配且待处理请求唯一时关联。显示就绪后由屏幕操作等待鉴权 12 秒，RTSP 协商期限为 25 秒。
5. 参考实现 `DisplayManagerImpl.openDisplay` 包含 `Display.A0` 逐屏交换和使用 WLAN 通道材料的分支。本项目的 `protocol/window_auth.rs` 将会话编号 0 视作未分配编号。只有具备显式窗口能力、当前认证租约已提交初始公钥应答、唯一发送应用的开屏请求已提交且来源匹配时，才允许无编号应用屏幕按实际屏幕编号分别启动。带编号会话仍执行逐屏关联。换租约后不能沿用旧凭据。每个媒体连接都须单独完成 RTSP 协商。
6. 窗口关闭按实际屏幕编号发送销毁指令。仅主屏关闭时恢复手机发声。设备级停止逐屏销毁，租约结束时只撤销该租约拥有的操作。
7. 工作台基于本地 `SessionId` 路由窗口命令，原生窗口还校验 `MediaTicket` 代次。导航按键携带该窗口的 `screen_id`。各操作独立持有关键帧请求和本地播放开关。现有声音事件 32 只有会话号，应用屏幕可能复用编号 0，因此仅主屏发送该事件，应用窗口只控制本地静音。此策略已通过模拟窗口回归，手机实际混音及扬声器行为仍待真机验证。

2026-12-21 Linux 同一 WLAN 复测，未先开启主屏，从手机发送一个应用。应用屏幕返回来源 6、会话编号 0，成功关联初始交换。RTSP 按手机声明的类型 1 完成端点鉴权并进入播放，桌面开启 H.264 独立窗口，用户确认窗口弹出，超过一分钟仍收到 RTSP 保活。双应用并发和逐屏关闭的隔离已用回归测试验证，仍需真机复测。

此次复测还发现，消息 62 沿用桌面横屏宽高时，手机把竖屏应用宽度按横屏短边折算，同时保留手机显示密度，导致应用内容过大。根据 MirrorOS3 参考实现 `DeviceUtils.b`、`RelayAppLocalHelper.q0/s0`，电脑请求手机发送应用时将消息 62 的宽高同时置零，让手机选择原始尺寸，密度同样交由手机决定。桌面参数仍通过 `SYNC_SCREEN_INFO` 单独同步。窗口比例和反控使用实际返回的显示尺寸。

2026-12-21 在同一 Linux 环境重新流转同一应用，手机为独立应用屏幕返回了与主屏相同的原始宽高。电脑完成 RTSP 协商并打开窗口，用户确认文字、控件大小与顶部留白均恢复正常。

排查时在 Info 日志筛选 `mirror:cast`，按匿名关联号、租约和相对毫秒数检查 `received`、`generated`、`submitted` 或 `failed`。`submitted` 仅表示本地传输已接受，仍需检查手机后续配置和 RTSP 播放状态。未知帧只记录长度及至多 24 对字段号和线路类型。分别检查无主屏发送应用、主屏播放中发送应用、电脑打开最近应用三个场景，再单独关闭应用窗口，观察主屏能否继续播放和反控。

### 3.4 妙享资源端口与远程目录能力

妙享 18.06.01 的 `MessageManagerImpl.sendHandshake` 将 HTTP 资源监听端口写入
`ProtoHandshake.fileServerPort`（消息 1，字段 5）。`65538` 是远程内容服务使用的连接类型。
投屏媒体端口、屏幕创建、应用拖放能力和电脑发出的握手均不能证明手机提供远程目录访问。

按同一信令租约检查手机发往电脑的 `direction="rx"`、`kind=1`，通过 `mirror.status`
的 `mirror_cast_sessions[].file_server` 区分未观察到握手、未声明端口、非法端口与有效声明。
地址变更、租约替换或关闭后撤销声明。即使得到有效端口，仍需手机启用远程内容服务，
并通过已授权的资源连接收到对应目录查询的有效应答，才能确认目录访问可用。索引缓存和预设目录不参与判定。

2026-12-21 在 Linux 桌面端和 Android 17 手机上分别观察了电脑发起投屏、手机发起整屏投屏、
手机向电脑发送应用。三种流程均收到建屏配置，已有信令记录中均未观察到手机发来的消息 1。
后两种流程中电脑提交了消息 1。此次没有可用的资源端口声明，未执行目录查询。
这组观察仅覆盖上述会话，无法据此判定手机上的远程内容服务开关状态。

#### 远程内容服务的启用条件

2026-12-28 在 Xiaomi 17（HyperOS 4、Android 17）上通过 ADB 只读核对妙享
`com.xiaomi.mirror` 的预装版 18.02.01 和在用版 18.06.01。对照两版 APK 的设置页、
配置读写和请求处理代码，再检查在用服务与权限状态。

- 两版的 `MainService.onCreate` 都从应用私有的 `SharedPreferences("Mirror")` 读取布尔值
  `remote_resolver_enabled` 并缓存，缺省为 `false`。两版均未找到写入该键的设置入口。
  系统设置中的同名键不参与读取。复用同一个 `MainService` 实例时，未见重连后重新读取的路径。
- 在用版的 `MainService` 正在运行，`com.xiaomi.mirror.permission.REMOTE_RESOLVER` 已授予。
  该权限用于检查本机应用对 `RemoteResolverProvider` 的调用，不能证明手机已接受对端的内容查询。
  普通 ADB 无法读取本机实际保存的值，本次未修改配置或发起目录查询。
- 在用版处理 `/content/**` 时先检查缓存的开关。关闭时 `RpcServer` 走 `not enabled` 分支，
  对应异常映射为 HTTP 404。路由或目标内容提供者不存在也可能返回 404。该版本默认不向
  Logcat 输出这条 RPC 日志，仅凭状态码或日志缺失无法判断开关。开启后仍需目标内容提供者
  已导出并允许相应查询。

### 3.5 单网卡并发保护、禁扫描与物理直连共享

完整规范见[《单网卡并发直连适配实施方案》](../single_nic_concurrent_direct_plan.md)。当前分支已完成以下单网卡投屏稳定性机制的工程落地与离线回归覆盖（多品牌真机 30 分钟连续播放与并发压测仍待阶段 10 验证）：

- **投屏播放期全局禁后台无线扫描（`set_background_scan_suppressed`）**：只要任一设备进入 `CastSessionState::Streaming`，即通过 `WifiP2pDriver::set_background_scan_suppressed(true)` 全局抑制本进程主动发起的后台无线扫描（覆盖 Windows `WlanScan`、Linux `nmcli device wifi rescan` 与 macOS `CoreWLAN` 扫描），消除单无线网卡周期性离信道 50～150 ms 造成的投屏卡顿；全部投屏会话退出播放后自动恢复扫描许可。
- **投屏优先带宽退让联动**：当用户启用「投屏优先」（`NetworkAdvancedSettings::prioritize_mirror`，默认开启）且存在活跃投屏流时，投屏状态与媒体丢包/重排指标会联动 `TransferRateCoordinator`，即时压低同机正在进行的小米互传（KCP / Express TCP）带宽配额并限制单次突发，保障音视频流低延迟；投屏结束后互传配额平滑恢复。
- **同对端物理直连共享**：当同一已认证手机已通过虚拟 GO 或并发直连建立物理链路时，妙享投屏与小米互传共享该物理连接地址并由 `P2pPolicy` / `src/runtime/p2p_services.rs` 维护引用计数租约，各自保持独立的加密逻辑通道与会话代次；文件互传结束不会提前撕毁正在进行的投屏链路，直至全部关联业务退出后再统一回收。

## 4. 媒体解复用、硬件解码与反向触控

### 4.1 RTP + MPEG-2 TS 解复用 (`rtp_receiver.rs`)
手机端 `libmirror-jni.so` 默认将音视频打包为 `PT = 33` 的 MPEG-2 TS 流（每包 `188` 字节，同步头 `0x47`）：
1. 对已对齐 `0x47` 的完整 188B 分组直接在输入切片上零拷贝消费，跨包残留通过游标一次性紧缩；
2. 解析 PAT（`PID = 0x0000`）定位 PMT PID；
3. 解析 PMT 提取视频流 PID（Stream Type `0x1B` = H.264，`0x24` = HEVC）与音频流 PID（`0x0F` = ADTS AAC，`0x83` = LPCM）；
4. 拼接 PES 包并剥离 PES 头，按 Annex-B 起始码（`00 00 01` / `00 00 00 01`）切分 NALU，自动缓存最新 SPS/PPS 并在 IDR 帧前注入。

### 4.2 跨平台低延迟解码、`wgpu` 渲染与声音流转 (`media/decoder/` / `wgpu_window/` / `audio_sink.rs`)
- **视频解码器选型**：
  - **Linux**：运行期通过 `dlopen` 动态加载系统 `libavcodec.so` + `libavutil.so`，按 FFmpeg 4–9 的 ABI 版本成对依次尝试 `libavcodec.so.63`–`.58` 与 `libavutil.so.61`–`.56`（其中 H.264 按 `AV_CODEC_ID_H264 (27)` 查找以兼容 `libopenh264`，HEVC 通过 `avcodec_find_decoder_by_name("hevc")` 查找以规避跨主版本的枚举值漂移），启用 `AV_CODEC_FLAG_LOW_DELAY`、`flags2 = +fast` 及零帧缓冲的条带级多线程并行（`thread_type = slice`、`threads = 4`），零子进程管道开销；突发追赶时中间非关键帧仅推进 DPB 参考帧而不重复分配/拷贝 YUV 平面。若未安装对应动态库则自动回退至带 `AUD + 1024B` 即时冲刷填充的 `ffmpeg` 管道。
  - **Windows**：原生调用 Media Foundation `IMFTransform` 硬件/低延迟解码器（设置 `CODECAPI_AVLowLatencyMode`）；不可用时回退至 `ffmpeg`。
- **帧投递与渲染**：解码线程将每轮批次最新的 `DecodedYuvFrame`（Y/U/V 三平面）写入 `LatestFrameMailbox`，并通过 Linux `eventfd`（配合 `poll(2)` 同时监听 X11 连接文件描述符）或跨平台 `Condvar` 在微秒级唤醒渲染线程，消除固定休眠轮询抖动；`wgpu` 表面优先选用 `PresentMode::Immediate`（次选 `Mailbox`，`desired_maximum_frame_latency = 1`），上传至三张 `R8Unorm` 纹理后由 WGSL 片段着色器按 BT.709 矩阵合成为 RGB 画面，并绘制顶部状态栏与底部 Android 三大金刚键。画面圆角对主屏与独立应用子屏统一生效：优先读取当前屏幕通过 `ProtoScreenConfigurationChanged.rounded_corner_radius`（`ScreenCornerRect`）上报的非零四角物理半径，未上报时继承同设备主屏已上报的非零圆角，按参考分辨率与窗口 `video_rect` 等比缩放（并随横竖屏旋转自动映射四角）后传入 `sd_rounded_box4` 裁剪；若均未上报有效圆角则统一回退至按短边 `8.2%` 估算值。
- **音频流转解码与电脑/手机发声切换 (`audio_sink.rs` + `EVENT_PAD_SOUND_ON = 32`)**：
  - **解码与输出链路**：MPEG-2 TS 解复用出的音频基本流（48 kHz 16-bit 双声道 ADTS AAC-LC `0x0F` 或小米 `0x83` / 标准 WFD `0xA0` LPCM；若 RTSP M4 启用 `wfd_type_encryp` 则按每个 PES 包起始重置 IV 执行 AES-128-CBC 解密）通过独立有界队列送入 `MirrorAudioPlayer`（队列超限时自动裁剪陈旧包以防音频积压滞后，绝不阻塞视频接收线程）。Linux 下优先 `dlopen` `libavcodec.so` 解码 AAC 并通过 `libpulse-simple.so.0`（约 25ms `tlength` 低延迟缓冲）输出至 PipeWire/PulseAudio，缺省时回退至 `ffmpeg` / `pw-cat` / `aplay`；Windows 下调用 Media Foundation `CLSID_CMSAACDecMFT` 解码并通过 `winmm.dll` `waveOutWrite` 环形缓冲播放。
  - **发声设备路由协议**：桌面端在 `ProtoHandshake` 中声明 `"media_switch"` 能力；收到主镜像屏 `ON_CREATE (screen_id = 0)` 时自动回复 `ProtoSimpleEvent(event = 32 = EVENT_PAD_SOUND_ON, v_bool = false)`（手机端执行 `updateMirrorAudioState(!booleanValue)`，故 `false` 代表将声音流转至电脑播放并静音手机外放，`true` 代表切回手机扬声器）。用户可随时通过独立 `wgpu` 投屏窗顶部扬声器按钮或 GPUI 设备详情页控制栏切换「电脑发声 / 手机发声」；关闭投屏时自动补发 `v_bool = true` 立即恢复手机外放。

### 4.3 反向触控与按键注入 (`touch_injector.rs` / `protocol.rs`)
支持两套控制协议栈：
1. **`com.xiaomi.mirror:mirror_cast` Protobuf 通道**：将窗口内归一化坐标转换为手机物理像素坐标，封装为 `ProtoFinger`（多指触控，拖拽移动按 250Hz 采样并通过 `queue_coalesced_finger_move_for` 自动合并队列末尾未发出的陈旧 `ACTION_MOVE` 坐标）、`ProtoMouse`、`ProtoKeyboard` 或 `ProtoCommand`（返回、主页、多任务、锁屏、音量、剪贴板同步）。各 KCP 控制通道以 `2ms` 周期轮询并复用预初始化的 AES-256-GCM 密码实例，数据包经 `ikcp_flush` 直接流水线发出而不再逐包停等对端 Wi-Fi ACK。
2. **MiPlay `ControlMessage` 紧凑二进制格式**：对齐 `ControlMessageReader.java`，支持 22 字节触控包（`type = 2`）、21 字节滚轮包（`type = 3`）及 10 字节按键包（`type = 0`）。

---

## 5. 调试与验证方法

### macOS 台前调度

macOS 13 及以上版本中，`wgpu_window/macos/window.rs` 在首次显示投屏窗口前设置 AppKit 的 [Primary 查看窗口角色](https://developer.apple.com/documentation/appkit/nswindow/collectionbehavior-swift.struct/primary)，并禁止自动合并为标签页。置顶仅改变投屏窗口的层级。应用不改动系统分组设置，也不主动隐藏工作台。

2026-12-22 在 macOS 27.3 开启台前调度时，用同进程的 AppKit 测试主窗口和项目的 `MirrorWindow` 验证。默认角色下两个窗口会同时展开。设置 `Primary` 后，打开投屏、切出应用再切回投屏、在两窗间切换时，只有选中的窗口展开。置顶后切回主窗口，两窗可以同时显示。取消置顶后恢复独立切换。关闭主窗口后投屏窗口仍在，关闭投屏窗口后仍打开的主窗口回到前台。本次只验证原生窗口行为，未连接手机或验证媒体播放。

### macOS 投屏标题栏

窗口保留 AppKit 标准关闭、最小化和缩放按钮。透明标题栏下方的 Metal 视图只绘制右侧置顶、刷新和声音工具。标题栏高度取自窗口与 `contentLayoutRect` 的上边缘差值，换算为物理像素后同时用于画面布局和命中测试。全屏时标准按钮的显隐由系统管理。

2026-12-22 在 macOS 27.3 上，用独立 AppKit 测试应用加载项目的 `MirrorWindow`。切换横竖窗口尺寸后，三个系统按钮均已启用，中心与工具栏中线对齐，右侧三个工具位置均命中内容视图。原生缩放、还原和关闭通过。点击黄色按钮后窗口失去焦点，但 `isMiniaturized` 仍为假，普通 `NSWindow` 对照窗口也未报告最小化，未确认窗口收进程序坞。本次未连接手机。

### 投屏模块单元测试

```bash
# 运行妙享投屏全链路单元测试（涵盖 00070727 位流、miplayService 信令、RTSP M1-M7、MPEG-TS 解复用与反向触控）
cargo test --bin xiaomi_interconnect mirror
```
