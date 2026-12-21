# 模块 06：妙享投屏与反向控制 (`screen_mirroring`)

> 文档状态：协议栈、解复用、反向触控与独立 `wgpu` 硬件渲染窗口已实现（待更多机型与 GPUI 主工作台内嵌联动进一步收口）
> 核心协议服务：`com.milink.service:miplayService`（NetBus 服务 URN `00070727`）/ `com.xiaomi.mirror:cast`（`mirror_cast`）
> 涉及关键源码：
> - `src/services/mirror/lyra_adv.rs`：Lyra `00070727` 广播 22 字节位打包结构与 mDNS `wlanMac` 扩展
> - `src/services/mirror/signaling.rs`：`miplayService` 信令协议状态机与 `_miplay_lan._tcp.local.` 5 字节 TLV 帧
> - `src/services/mirror/rtsp_sink.rs`：Wi-Fi Display (WFD) + 小米 MiPlay RTSP 1.0 Sink 客户端（M1–M7 握手）
> - `src/services/mirror/rtp_receiver.rs`：RTP + MPEG-2 TS（PAT/PMT/PES）与 RFC 6184 H.264/HEVC NALU 解复用器
> - `src/services/mirror/protocol.rs`：`com.xiaomi.mirror:mirror_cast` 控制通道帧与 Protobuf 编解码
> - `src/services/mirror/touch_injector.rs`：反向多指触控、滚轮、按键与 `ControlMessage` 二进制编码器
> - `src/services/mirror/session.rs`：`MiPlayCastSink` 会话协调、TCP/UDP 流接收与 `wfd_idr_request` 关键帧请求
> - `src/services/mirror/audio_sink.rs`：投屏音频低延迟解码（ADTS AAC-LC / 小米 `0x83` 与 WFD `0xA0` LPCM）及跨平台声卡播放（Linux `libpulse-simple` / Windows `winmm` `waveOutWrite`）
> - `src/services/mirror/wgpu_window.rs`：独立原生投屏窗口、跨平台内存解码（Linux `libavcodec` / Windows Media Foundation / `ffmpeg` 回退）、`wgpu` YUV420P 着色器渲染与顶栏发声切换按钮
> - `src/gpui_app/views/device_detail.rs`：设备详情页投屏状态展示、发声端切换与控制栏操作
> - `src/bluetooth/gatt_client/mirror_gatt.rs`：无局域网 IP 时通过 BLE GATT 触发手机创建 Wi-Fi Direct (P2P) Group Owner (`DIRECT-xx`) 的投屏建组协商

---

## 1. 业务全景与能力概述

妙享投屏模块让桌面端作为小米手机/平板的原生无线显示接收端（Sink），无需开启 USB 调试（ADB）即可实现低延迟音视频流接收与桌面反向键鼠/触控操作：

1. **双通道服务宣告 (`lyra_adv`)**：
   - 在 Lyra mDNS 广播 `AppData` 中注入 `0x27`（对应服务 URN `00070727`）的 22 字节紧凑位流（`LyraAdvCommand`），声明支持投屏流转能力（`SUPPORT_MIRROR_FLOW`）。
   - 内部 `device_type` 设为 `3`（TV/Sink），触发手机侧 `LyraDiscovery` 优先选择局域网 WLAN IP 建立高速投屏链路。
2. **信令握手与参数协商 (`signaling` + `rtsp_sink`)**：
   - 在 `com.milink.service:miplayService`（`trust_level = 48`）通道上完成设备信息交换、验证码自动确认与 `DisplayPreparedData`（默认端口 `7236`）拉起。
   - 作为 WFD RTSP Sink 连接手机 `WifiDisplaySource`，自动完成 M1–M7 标准与小米扩展参数（`wfd_video_enctype`、`wfd_video_bitrate`、`wfd_idr_request`）协商。
   - **BLE $\to$ Wi-Fi Direct (P2P) 异网/无路由直连投屏 (`mirror_gatt.rs` + `ringfind.rs`)**：当目标手机未与桌面端处于同一局域网（仅 BLE 广播可达）时，桌面端先通过 BLE GATT 建立 `MessageCenter`（同步宣告 `medium_types = 32` P2P 能力），再发起 `com.xiaomi.mirror:cast` 请求并附带 `LogiConnUpgradeFrame(frame_type = 2, ServerQuery)`（`can_be_client = true, can_be_server = false`）。手机侧 `ServerClientSelectorP2P` 自动拉起 `DIRECT-xx` P2P GO 热点并通过 `ServerAvailable (frame_type = 1)` 返回 SSID、密码与 `192.168.49.1` KCP 端口；桌面端自动入组并在 P2P KCP 链路上发送 `LogiConnResponseAck + ClientIntroduction (frame_type = 3)` 完成通道升级与 RTSP 投屏，会话期间持有 `JoinGuard` 保活 P2P 网卡并在投屏结束时自动恢复原 Wi-Fi。
   - **手机端主动发起镜像投屏 (`com.xiaomi.mirror:cast` 入站 `EVENT_PREPARE_ADVANCED_CONNECTION`)**：当用户在手机端设备中心或 NFC 触碰主动开启镜像时，手机连接 `com.xiaomi.mirror:cast`（必要时经 BLE GATT 协商 P2P GO 入组）并发送 `ProtoSimpleEvent(event = 16, v_uint32 = 2)`（`REASON_PREPARE_ADVANCED_FOR_SCREEN_MIRROR`）阻塞等待应答；桌面端回复 `ProtoSimpleEvent(event = 17, v_uint32 = 1)`（`RESULT_PREPARE_ADVANCED_SUCCESS`）并紧接着下发 `ProtoTrust`、`ProtoHandshake`、`SYNC_SCREEN_INFO` 与 `OPEN_MIRROR_SCREEN (4)`，触发手机创建虚拟屏幕、启动 `:7236` RTSP 服务端并回推 `ON_CREATE` 拉起桌面投屏窗口。
3. **媒体流解复用与多窗口硬件渲染 (`rtp_receiver` + `session` + `wgpu_window`)**：
   - 支持**多台设备并发投屏**：`MiPlayCastSink` 与 `CastSession` 按设备端点（`ip:port` / `peer_id`）维护独立的 RTSP 接收线程、统计计数与原生 `wgpu` 渲染窗口，多窗口启动时自动错开初始坐标。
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

- **传输模式**：优先协商 `RTP/AVP/TCP;interleaved=0-1`，使 RTSP 控制信令与 RTP 媒体流复用同一条 TCP 连接（通道 `0` 承载 RTP 数据，通道 `1` 承载 RTCP），规避桌面防火墙拦截 UDP 端口的问题；同时保留 UDP 双端口回退能力。
- **低延迟流式接收**：TCP 媒体流在 Linux 下启用并按次续期 `TCP_QUICKACK`（消除单向媒体接收触发内核 40ms Delayed ACK 造成的发送端窗口停顿），配合 `1 MiB` 防膨胀接收缓冲与 `RtspStreamDeframer` 的 O(1) 游标解帧，避免高频 RTP 帧逐包搬移内存。
- **IDR 关键帧请求**：当解复用器检测到 RTP 序号不连续、P 帧队列突发积压超过约 100ms（6 帧）或解码异常时，通过 RTSP 连接在 2ms 轮询周期内发送 `SET_PARAMETER` 携带 `wfd_idr_request\r\n`，强制手机编码器立即输出完整 SPS/PPS + IDR 关键帧。

---

## 4. 媒体解复用、硬件解码与反向触控

### 4.1 RTP + MPEG-2 TS 解复用 (`rtp_receiver.rs`)
手机端 `libmirror-jni.so` 默认将音视频打包为 `PT = 33` 的 MPEG-2 TS 流（每包 `188` 字节，同步头 `0x47`）：
1. 对已对齐 `0x47` 的完整 188B 分组直接在输入切片上零拷贝消费，跨包残留通过游标一次性紧缩；
2. 解析 PAT（`PID = 0x0000`）定位 PMT PID；
3. 解析 PMT 提取视频流 PID（Stream Type `0x1B` = H.264，`0x24` = HEVC）与音频流 PID（`0x0F` = ADTS AAC，`0x83` = LPCM）；
4. 拼接 PES 包并剥离 PES 头，按 Annex-B 起始码（`00 00 01` / `00 00 00 01`）切分 NALU，自动缓存最新 SPS/PPS 并在 IDR 帧前注入。

### 4.2 跨平台低延迟解码、`wgpu` 渲染与声音流转 (`wgpu_window.rs` / `audio_sink.rs`)
- **视频解码器选型**：
  - **Linux**：运行期通过 `dlopen` 动态加载系统 `libavcodec.so` + `libavutil.so`，启用 `AV_CODEC_FLAG_LOW_DELAY`、`flags2 = +fast` 及零帧缓冲的条带级多线程并行（`thread_type = slice`、`threads = 4`），零子进程管道开销；突发追赶时中间非关键帧仅推进 DPB 参考帧而不重复分配/拷贝 YUV 平面。若未安装对应动态库则自动回退至带 `AUD + 1024B` 即时冲刷填充的 `ffmpeg` 管道。
  - **Windows**：原生调用 Media Foundation `IMFTransform` 硬件/低延迟解码器（设置 `CODECAPI_AVLowLatencyMode`）；不可用时回退至 `ffmpeg`。
- **帧投递与渲染**：解码线程将每轮批次最新的 `DecodedYuvFrame`（Y/U/V 三平面）写入 `LatestFrameMailbox`，并通过 Linux `eventfd`（配合 `poll(2)` 同时监听 X11 连接文件描述符）或跨平台 `Condvar` 在微秒级唤醒渲染线程，消除固定休眠轮询抖动；`wgpu` 表面优先选用 `PresentMode::Immediate`（次选 `Mailbox`，`desired_maximum_frame_latency = 1`），上传至三张 `R8Unorm` 纹理后由 WGSL 片段着色器按 BT.709 矩阵合成为 RGB 画面，并绘制顶部状态栏与底部 Android 三大金刚键。画面圆角优先读取手机通过 `ProtoScreenConfigurationChanged.rounded_corner_radius`（`ScreenCornerRect`）上报的四角物理半径，按参考分辨率与窗口 `video_rect` 等比缩放（并随横竖屏旋转自动映射四角）后传入 `sd_rounded_box4` 裁剪；若对端未上报有效圆角则回退至按短边 `8.2%` 估算值。
- **音频流转解码与电脑/手机发声切换 (`audio_sink.rs` + `EVENT_PAD_SOUND_ON = 32`)**：
  - **解码与输出链路**：MPEG-2 TS 解复用出的音频基本流（48 kHz 16-bit 双声道 ADTS AAC-LC `0x0F` 或小米 `0x83` / 标准 WFD `0xA0` LPCM；若 RTSP M4 启用 `wfd_type_encryp` 则按每个 PES 包起始重置 IV 执行 AES-128-CBC 解密）通过独立有界队列送入 `MirrorAudioPlayer`（队列超限时自动裁剪陈旧包以防音频积压滞后，绝不阻塞视频接收线程）。Linux 下优先 `dlopen` `libavcodec.so` 解码 AAC 并通过 `libpulse-simple.so.0`（约 25ms `tlength` 低延迟缓冲）输出至 PipeWire/PulseAudio，缺省时回退至 `ffmpeg` / `pw-cat` / `aplay`；Windows 下调用 Media Foundation `CLSID_CMSAACDecMFT` 解码并通过 `winmm.dll` `waveOutWrite` 环形缓冲播放。
  - **发声设备路由协议**：桌面端在 `ProtoHandshake` 中声明 `"media_switch"` 能力；收到主镜像屏 `ON_CREATE (screen_id = 0)` 时自动回复 `ProtoSimpleEvent(event = 32 = EVENT_PAD_SOUND_ON, v_bool = false)`（手机端执行 `updateMirrorAudioState(!booleanValue)`，故 `false` 代表将声音流转至电脑播放并静音手机外放，`true` 代表切回手机扬声器）。用户可随时通过独立 `wgpu` 投屏窗顶部扬声器按钮或 GPUI 设备详情页控制栏切换「电脑发声 / 手机发声」；关闭投屏时自动补发 `v_bool = true` 立即恢复手机外放。

### 4.3 反向触控与按键注入 (`touch_injector.rs` / `protocol.rs`)
支持两套控制协议栈：
1. **`com.xiaomi.mirror:mirror_cast` Protobuf 通道**：将窗口内归一化坐标转换为手机物理像素坐标，封装为 `ProtoFinger`（多指触控，拖拽移动按 250Hz 采样并通过 `queue_coalesced_finger_move_for` 自动合并队列末尾未发出的陈旧 `ACTION_MOVE` 坐标）、`ProtoMouse`、`ProtoKeyboard` 或 `ProtoCommand`（返回、主页、多任务、锁屏、音量、剪贴板同步）。各 KCP 控制通道以 `2ms` 周期轮询并复用预初始化的 AES-256-GCM 密码实例，数据包经 `ikcp_flush` 直接流水线发出而不再逐包停等对端 Wi-Fi ACK。
2. **MiPlay `ControlMessage` 紧凑二进制格式**：对齐 `ControlMessageReader.java`，支持 22 字节触控包（`type = 2`）、21 字节滚轮包（`type = 3`）及 10 字节按键包（`type = 0`）。

---

## 5. 调试与验证方法

```bash
# 运行妙享投屏全链路单元测试（涵盖 00070727 位流、miplayService 信令、RTSP M1-M7、MPEG-TS 解复用与反向触控）
cargo test --bin xiaomi_interconnect mirror
```
