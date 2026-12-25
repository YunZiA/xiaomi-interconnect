# 剪贴板同步服务 API v1

每个操作都是一对 UTF-8 JSON 请求/响应，由 `Runtime::dispatch_daemon_request`
解析后交给类型化分发器。请求必须携带显式 API 版本。
响应固定为 `{"version":1,"ok":true,"result":{...}}` 或
`{"version":1,"ok":false,"error":{"code":"...","message":"..."}}`。

```json
{"version":1,"method":"service.snapshot","params":{}}
```

## 传输方式

主实例在同一进程内持有 `Runtime`。GPUI 通过 [Application API](modules/12_application_api.md) 的 `AppClient` 发起 Rust 原生命令。Unix 下已有的 `ui.sock` 同时承担单实例唤醒和本地 v1 调试。Windows 的单实例唤醒使用会话内命名对象。

Unix 监听器将套接字权限设为 `0600`，读取命令前校验内核报告的对端 UID。每个连接只接受一条 `activate` 或 JSON 命令，推荐以换行结束。最多同时处理 16 个连接，命令上限为 1 MiB，读写分别限时 2 秒。读写超时不能作为业务取消的凭据。

同一用户的本地程序仍能查询历史和设备信息并执行写命令。不要转发到网络或共享给其他用户。套接字输出会清空热点口令和远程挂载口令，字段形状保留。诊断记录应避免收集原始请求、历史正文、设备标识和本地路径。

入站服务是同一进程内的线程（`src/runtime/service_threads.rs`，线程名
`xiaomi-inbound-service`），事件与命令经 `src/runtime/service_bus.rs` 的强类型枚举
（`XiaomiServiceMessage` 与 `XiaomiServiceCommand`）在内存通道中直接交换，无字符串前缀或
Base64/JSON 二次编解码。

两种入口共享 Runtime 的业务校验与状态写入。互传进度和通知状态经实例内业务接口更新，显式调用 `notify_trans.report` 仍经过统一过滤、去重和入库。

## 方法

下表列出**稳定子集**。完整路由见 `src/runtime/control_plane/mod.rs` 中的
`dispatch_daemon_request_typed`、`dispatch_service_api_typed` 及各领域子模块。

| 方法 | 预期阻塞 | 参数 | 结果 |
| --- | --- | --- | --- |
| `ui.full_snapshot` | ~2s | `{}` | 快照 + 历史、传输、通知、通知流转状态、设备档案、响铃状态与偏好设置 |
| `service.start` | 2s | `{}` | 完整服务快照 |
| `service.stop` | 2s | `{}` | 完整服务快照 |
| `service.snapshot` | 2s | `{}` | 完整服务快照 |
| `service.refresh_devices` | 2s | `{}` | 请求 BLE 运行时立即强制所有已知设备重做一次 `00150323` 设备信息交换（忽略门控间隔），返回即时快照；BLE 未运行时静默忽略 |
| `service.capabilities` | 2s | `{}` | API/协议标识、内容类型、能力清单与宿主平台 |
| `clipboard.send_text` | 2s | `{"text":"..."}` | `{"accepted":true}` |
| `clipboard.send_file` | 2s | `{"path":"/abs/file","mime_type":"..."}` | `{"accepted":true}` |
| `clipboard.send_files` | 2s | `{"paths":["/abs/a","/abs/b"]}` | `{"accepted":true}` |
| `clipboard.write_text` | 2s | `{"text":"..."}` | `{"accepted":true}`（本地写入，3 秒自抑制） |
| `clipboard.history` | 2s | `{}` | 剪贴板记录数组（持久化 DB 或内存快照） |
| `clipboard.clear_history` | 2s | `{}` | `{"deleted":<count>}` |
| `remote_file.rename` | 等待挂载或 SMB 返回 | `{"device_id":"fixture-peer","src_path":"/sdcard/示例.txt","dst_path":"/sdcard/新名称.txt"}` | 成功返回 `{"ok":true}`。仅允许同一设备内的文件或目录重命名和移动。确认目标重名时返回 `remote_file_already_exists`，其他失败返回 `remote_file_rename_failed` |
| `mishare.prepare_send` | 2s | `{"path":"/abs/file"}` | 出站元数据（`transfer_id`、`file_name`、`file_size`、`mime_type`、`sha256_hash`、`total_chunks`、`chunk_size`） |
| `mishare.send` | 立即返回 | `{"path":"/abs/file","paths":["/abs/a",...],"target":"device_id_or_name"}` | `{"status":"accepted","transfer_id":"...","transfer_ids":["...",...],"file_name":"...","file_size":N,"target":"...","transport":"initiating","ble_only_hint":false}` |
| `mishare.cancel` | 2s | `{"task_id":"..."}`（或 `transfer_id`，使用本地进度编号） | `{"status":"cancelled","task_id":"...","packet_len":N}`，停止本地任务，工作线程按实际协议通知对端。长度为 v1 参考包长度。任务不存在或已结束时返回错误。 |
| `mishare.status` | 2s | `{}` | `{"enabled":true,"service":"com.xiaomi.mirror:CrossFileShare","active_transfers":[...],"download_dir":"..."}` |
| `mishare.transfers` | 2s | `{}` | 传输记录组成的**裸 JSON 数组** |
| `ringfind.start` | 2s | `{"device_id":"...","device_name":"...","user_name":"..."}` | `{"status":<响铃状态>}` |
| `ringfind.stop` | 2s | `{"device_id":"..."}` | `{"status":<响铃状态>}` |
| `notify_trans.status` | 2s | `{}` | `{peer_id, phase, attempts, error_code, apps, channel_ready, subscription_delivery}` 数组，`phase` ∈ `disconnected`/`exchanging_key`/`subscribing`/`ready`/`permission_denied`/`switch_off`/`failed`/`timed_out` |
| `notify_trans.history` | 2s | `{}` | `{"notifications":[...]}` |
| `notify_trans.delete` | 2s | `{"id":123}` | `{"deleted":true}` |
| `notify_trans.clear` | 2s | `{}` | `{"cleared":true}` |
| `plugin.capabilities` | 2s | `{}` | 网卡、地址、属性、支持的业务服务及当前 BLE 角色状态（`ble`） |
| `config.device_name.set` | 2s | `{"device_name":str}` | `{"device_name":str}`；首尾空白会去除，名称须为 1–64 个 UTF-8 字节且不含控制字符；写入配置后更新运行中的 BLE 广播，入站 Lyra 广播线程最多每 30 秒读取一次新名称，不会主动断开现有设备连接。 |
| `config.device_profile.get` | 即时 | `{}` | 返回当前 `mode`、`identity_ready`、`macbook_credentials`、`preferences` 与 `confirm_network_switch`。 |
| `config.device_mode.set` | 等待服务切换 | `{"mode":"macbook"}` | 可选 `xiaomi_pc`、`macbook`、`xiaomi_pad`。只读取已有证书，不申请。预检失败保留当前服务，启动失败尝试回滚。成功返回身份状态。 |
| `config.transfer_preferences.set` | 等待配置落盘 | `{"mode":"macbook","preferences":{"prefer_lan":true,"prevent_wifi_switch":true,"allow_cross_network":false}}` | 仅更新当前身份，必须给出三个布尔值。禁止切网优先。失败返回 `invalid_params` 或 `device_profile_failed`。 |
| `mirror.status` | 2s | `{}` | 投屏会话状态、协议、本机 `miplay_id`、当前活跃投屏设备列表（`active_devices`）、按设备索引的 RTSP/MPEG-TS 统计（`device_streams` / `stream_stats`）与信令会话列表。`mirror_cast_sessions[].file_server.status` 为 `unobserved`（未收到认证握手）、`not_advertised`（未声明端口）、`invalid_port`（端口越界）或 `advertised`（同时返回 `file_server.port`）。端口声明不能证明远程目录已授权。 |
| `mirror.cast` | 2s | `{"device_key":"<ip[:port]>","device_id":"..."}` | 启动指定设备的 WFD RTSP Sink 连接手机 `WifiDisplaySource`（默认端口 `7236`）并接收 MPEG-2 TS 流（支持多设备并发） |
| `mirror.open_screen` | 2s | `{"device_id":"...","ip":"...","session_id":0,"screen_id":0}` | 发送 `ProtoScreenAction(OPEN_SCREEN)` 控制消息并在提供 IP 时拉起 RTSP 会话（不影响其他已投屏设备） |
| `mirror.inject_touch` | 2s | `{"device_id":"...","action":"down\|move\|up\|scroll","x":f64,"y":f64,"window_w":f64,"window_h":f64}` | 编码并注入多指触控或滚轮事件至指定设备的投屏控制通道 |
| `mirror.inject_command` | 2s | `{"device_id":"...","command":"back\|home\|menu\|power","key_code":u32,"down":bool}` | 向指定设备的投屏通道注入系统导航指令或 Android KeyEvent 按键消息 |
| `mirror.stop` | 2s | `{"device_id":"..."}`（可选） | 若指定 `device_id`/`ip` 则仅终止该设备的投屏会话与窗口；未指定则终止全部投屏会话 |
| `mirror.request_idr` | 2s | `{"device_id":"..."}`（可选） | 通过 RTSP `SET_PARAMETER`（`wfd_idr_request`）请求指定设备的关键帧。空目标请求全部流，非空目标未匹配时不广播 |
| `mirror.set_audio_routing` | 2s | `{"device_id":"...","ip":"...","audio_to_pc":bool,"toggle":bool}` | 切换指定设备投屏声音输出端（下发 `EVENT_PAD_SOUND_ON (32)` 并同步桌面音频播放器静音/恢复），返回 `{"audio_to_pc":bool,"delivered":N}` |
| `config.notifications.get` / `.set` | 2s | `{}` / `{"enabled":bool}` | `{"enabled":bool}` |
| `config.tray_flash.get` / `.set` | 2s | `{}` / `{"enabled":bool}` | `{"enabled":bool}` |
| `config.cross_device_flow.get` / `.set` | 2s | `{}` / `{"enabled":bool}` | `{"enabled":bool}`；跨设备流转总开关，持久化到 `config.json` 并即时启停本地发现、广播与全部跨设备互联服务 |
| `config.notification_relay.get` / `.set` | 2s | `{}` / `{"enabled":bool}` | `{"enabled":bool}`；跨设备通知流转分项开关，关闭时向活跃设备退订并清理内存密钥，重开时触发新一轮密钥协商 |
| `config.mirror_relay.get` / `.set` | 2s | `{}` / `{"enabled":bool}` | `{"enabled":bool}`；投屏与应用流转分项开关，关闭时终止活跃投屏会话并拒绝入站投屏/应用流转请求 |
| `account.load` | 2s | `{}` | `{"logged_in":bool}` |
| `account.logged_in` | 2s | `{}` | `{"logged_in":bool}` |
| `account.logout` | 2s | `{}` | `{"accepted":true}` |
| `account.store` | 2s | `{"user_id":"...","service_token":"...","c_user_id":"...","ssecurity":"...","pass_token":"..."}` | `{"accepted":true}` |
| `account.user_name` | 2s | `{}` | `{"name":"<显示名>"}`（未登录时为 `"未登录"`） |

所有 `account.*` 方法都只是本地凭据保管箱操作，从不等待网络往返。

`clipboard.history` 与 `ui.full_snapshot.history` 会按 `source_device_id` 精确匹配设备列表及本地已知设备信息，补全缺失或 BLE 占位来源名。已有的非占位名称保持不变；找不到对应设备时保留原值，读取不会改写历史数据库。

### `mishare.send`

处理函数先为全部文件准备元数据和各自的传输记录，再启动
`mishare-send-batch` 工作线程并立即返回。批次内文件顺序发送，跨批次也不会并发占用手机互传通道。
返回的 `transfer_id`、`file_name` 和 `file_size` 保留首文件的兼容字段，
`transfer_ids` 包含本批次全部任务。返回的 `status` 恒为
`"accepted"`，仅表示已登记任务，不表示连接、许可或传输已经开始。初始 `transport` 为 `"initiating"`；`ble_only_hint` 为发现信息给出的介质提示，不是最终介质选择结果。

完成、失败与进度都通过 `mishare.transfers` 观察。传输完成后记录的真实通道标签为
`continuity_kcp`、`express_channel`、`continuity_p2p_kcp`、`continuity_ble_gatt`。
参数接受 `path`（单文件）和/或 `paths`（多文件）；两者都为空时返回
`invalid_params`。

### `mishare.transfers`

返回裸 JSON 数组（没有对象包装）。每条记录是一个 `TransferProgress`：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `transfer_id` | string | 每次传输唯一 UUID |
| `file_name` | string | 文件名（不含目录） |
| `total_bytes` / `transferred_bytes` | i64 | 字节统计 |
| `total_chunks` / `received_chunks` | i32 | 分块统计 |
| `is_complete` | bool | 已确认业务完成 |
| `phase` | string | `connecting`、`awaiting_acceptance`、`transferring`、`awaiting_confirmation`、`completed`、`failed`、`cancelled`、`outcome_unknown` |
| `start_time_ms` | u64 | 墙钟时间 |
| `is_inbound` | bool \| null | 旧版本落盘的记录为 `null` |
| `peer_device_name` | string | 可能为空 |
| `transport_channel` | string | `Wi-Fi`、`蓝牙` 等 |
| `local_path` | string | 已知时保存的文件路径 |

### `ringfind.start` / `ringfind.stop`

两者都返回 `{"status": ...}`。空 `device_id` 操作本机音频，返回本机结果；非空目标则登记独立远端操作，返回协议常量 `OK` 仅表示已受理，不表示手机已经开始或停止响铃。读取 `ringfind.status.remote_operations` 或完整快照的 `ringfind_operations` 查看按设备、操作 ID 维护的手机确认结果。

完整快照的 `clipboard_apply_outcomes` 分别记录系统写入与历史保存（含领取中的 `pending`，重复投递仅重试失败落点），`clipboard_publications` 记录每个对端的交付状态；`mirror_operation_states` 区分投屏协商、播放、暂停及终止，`mirror_devices` 仍描述已打开的实际窗口。`mirror.status` 的全局阶段、活跃设备及 `operation_states` 取自同一操作快照；直接 `mirror.cast` 返回当前实际阶段，TCP 连接成功时不再固定返回 `streaming`。

`notify_trans.history` 与 `ui.full_snapshot.notifications` 的每条历史记录都含
`app_icon_path` 字段：可用的本地 PNG 绝对路径，或不可用时的 `null`。图标按 Android
包名从小米公开应用商店解析，磁盘缓存 30 天。查询/刷新在后台线程执行，客户端在下一次
快照中取到结果。历史文件无需迁移。

```json
{
  "version": 1,
  "ok": true,
  "result": {
    "running": true,
    "service_requested": true,
    "service_running": true,
    "engine_state": "running",
    "wlan_listener_error": null,
    "listener_running": true,
    "transport_ready": true,
    "clipboard_monitor_running": true,
    "connected_device_count": 2,
    "protocol": "xiaomi_lyra",
    "platform": "linux",
    "app_version": "0.1.10",
    "build_id": "a1b2c3d",
    "ble": {
      "state": "not_started",
      "capabilities": {
        "observe": true,
        "connect": true,
        "serve": true,
        "advertise_manufacturer": true,
        "advertise_connectable": true,
        "extended_advertising": true,
        "mtu_hint": null
      }
    },
    "ble_adapter_info": {
      "name": "蓝牙",
      "address": "AA:BB:CC:DD:EE:FF",
      "powered": true,
      "discoverable": false,
      "pairable": false
    },
    "ble_observed_devices": 0,
    "ble_authenticated_peers": 0,
    "ble_clipboard_ready": false,
    "ble_long_text_refusals": 0,
    "wlan_clipboard_deliveries": 0,
    "p2p": {
      "state": "ready",
      "reason": "",
      "backend": "wlanapi",
      "interface": "Intel(R) Wi-Fi 6 AX201 160MHz",
      "interface_guid": "4563c7c1-04b9-4ca8-bb57-ee3b1b011d28",
      "advertised_medium": true,
      "preference": "auto",
      "wifi_mac": "AA:BB:CC:DD:EE:FF",
      "wifi_frequency": 5745,
      "winrt_p2p": false,
      "joins": 0,
      "failures": 0,
      "last_join": null
    },
    "service_start_count": 1,
    "pending_event_count": 0,
    "logged_in": true,
    "state": {"phase":"message_center_ready","trusted_devices":2},
    "devices": [],
    "last_error": null
  }
}
```

`ble` 是平台蓝牙能力的只读状态，`state` ∈ `unsupported` / `not_started` / `running` / `failed`：
`unsupported` 与 `failed` 带 `reason` / `error`；`not_started` 与 `running` 带 `capabilities`
（`observe`、`connect`、`serve`、`advertise_manufacturer`、`advertise_connectable`、
`extended_advertising`、`mtu_hint`）。`capabilities` 中的每个标志表示「该角色本平台可用」，
不是「代码里存在」。能力为 `unsupported` 时相关业务自动走局域网通道，客户端不应把它当错误。
三个计数分别是 BLE 地址表大小、已认证 BLE 对端数与 BLE 剪贴板是否已就绪。
另有两个剪贴板通道计数：`ble_long_text_refusals`（为兼容现有快照字段保留的名称）统计同一广告序列两次 BLE GATT 拉取后仍未取得正文的次数；`wlan_clipboard_deliveries` 是通过 WLAN
MessageCenter 成功投递剪贴板的累计次数。它们只用于诊断展示（设置 →「诊断」页显示为
`WLAN 成功 N 次 / BLE 未返回正文 M 次`）。`ble_long_text_refusals` 不是固定 `status = 1` 的计数，也不是 BLE 能力判定；带广告条目元数据的 `RequestTextContent` 已在 Windows + K60 Pro 上成功返回 20,812 字节。
`ble_adapter_info` 是最近一次启动 BLE 运行时读到的适配器详情（`name`、`address`、
`powered`、`discoverable`、`pairable`）；从未启动过 BLE 时为 `null`，
Windows 上 `discoverable` / `pairable` 恒为 `false`（WinRT 无对应可读状态）。

`p2p` 是 Wi-Fi Direct 接入能力与运行时状态（与 `ble` 同级、同样只读）：

| 字段 | 含义 |
| --- | --- |
| `state` | `ready` 表示平台后端与无线接口可用（不代表已成功加入某台手机的 GO 组）/ `unsupported` 平台或硬件不支持（带 `reason`）/ `failed` 探测失败（带 `reason`）/ `unknown` 老快照没有该段 |
| `backend` | `wlanapi`（Windows `wlanapi.dll`）或 `nmcli`（Linux NetworkManager），不可用时为空 |
| `interface` / `interface_guid` | 选中的无线网卡名与接口 GUID（Linux 侧 GUID 为空） |
| `advertised_medium` | 本轮物理同步帧是否声明 `WIFI_P2P`（medium 32）；与 `PhysConn` 的 `wifi_capabilities` / `network_infos` 同源 |
| `preference` | `MISHARE_P2P` 的值：`auto`（默认；确认对端在同一局域网时保持 WLAN、不声明 P2P）/ `always`（后端可用时强制声明并升级）/ `never`（不声明或接受 P2P；手机仍可能按缓存询问） |
| `lan_peer` | 最近 2 分钟内是否确认过有小米设备与本机在同一局域网（mDNS / 同网段 KCP 端点 / 已认证路由） |
| `lan_wifi` | 本机是否已关联某个 Wi-Fi 热点（仅诊断展示，不参与 `auto` 判定） |
| `wifi_mac` / `wifi_frequency` | 本机无线网卡地址与当前确认频率（MHz）；`0` 表示 Windows BSS 表无法确认，也用于 `ConnectMediumClientConfig` |
| `winrt_p2p` | `Windows.Devices.WiFiDirect` 是否可枚举；后台探测，未完成时为 `false` |
| `joins` / `failures` | 进程内 P2P 加入尝试次数与失败次数 |
| `last_join` | 最近一次加入记录：`ssid`、`result`（`ok`/`scan_miss`/`auth_failed`/`connect_timeout`/`no_dhcp_lease`/`aborted`）、`elapsed_ms`、`error`、`at_ms`；从未尝试为 `null` |

`state != ready` 时相关业务继续走 WLAN，客户端不应把它当错误。
`state=ready` 仅说明 Windows `wlanapi` 或 Linux `nmcli` 接入后端可调用；手机 GO 组关联、DHCP 与 P2P KCP 重连需另外用真机验证。Windows 的成功路径当前仍待验证。
蓝牙配对不由本进程管理：所有业务认证在应用层（证书 + D2D），链路无需绑定即可工作；
若手机单方面要求绑定，由操作系统处理。

错误带有稳定的机器码与长度受限的展示文本：

```json
{
  "version": 1,
  "ok": false,
  "error": {"code":"not_connected","message":"Xiaomi MessageCenter is not connected"}
}
```

## 连接语义

`running` 和 `service_requested` 表示启动意图。`service_running` 表示 SDK 和当前业务端口均在运行，`listener_running` 进一步要求 WLAN 监听已绑定。`engine_state` 为 `created`、`starting`、`running`、`stopping` 或 `stopped`。WLAN 失败时可以继续提供其他介质，具体错误在 `wlan_listener_error` 中。

`connected_device_count` 按短设备 ID 合并当前的认证路由及已连接设备，并归并已知别名。`transport_ready` 要求当前认证 MessageCenter 或专用 BLE 剪贴板通路。仅发现的设备保持 `not_connected`。`ble_clipboard_ready` 表示已认证 BLE Topic 或仍有效的专用剪贴板拉取路径，A2 广播的提交结果通过 `ui.full_snapshot.clipboard_publications` 单独给出。

对小米通用剪贴板而言，发布当前文本只是第一步。内核同时响应由手机发起的 Channel SDK/
KCP 历史 RPC，包括缩略图元数据与全文拉取。因此 HyperOS 可以把条目写入输入法剪贴板
历史并展示来源设备标签，而不是当成一次性的「当前剪贴板」更新。

## `service.capabilities`

结果字段：`api`（`clipboard_sync.service`）、`api_version`、`app_version`、
`protocols`（`["xiaomi_lyra"]`）、`content_types`、`features`、`platform`。

与方向相关的能力名是 `bidirectional_text`、`outbound_images`、`outbound_files`；
**不**宣告入站图片/文件能力。当前树中的完整 `features` 数组为：

```
bidirectional_text, outbound_images, outbound_files,
authenticated_device_presence, remote_clipboard_history,
source_device_labels, mishare_http_pull, express_channel_stream,
shared_channel, device_profile, ring_find, notification_transfer,
cross_device_messenger, app_handoff, distributed_kv_sync,
aiot_actions, audio_cast_receiver, screen_mirror_cast
```

能力名描述的是协议行为，不代表每个宿主操作系统都已经有打包好的适配层。

## 跨平台边界

协议、认证、发现解析、存储以及本 API 契约都是平台中立的 Rust 代码。宿主适配层负责
原生剪贴板、后台生命周期、局域网网卡选择以及实时引擎的打包。Linux 与 Windows 的适配
就在本仓库中；macOS、Android、iOS **没有**仓库内宿主适配层。

| 目标平台 | 共享 API/内核 | 宿主集成 |
| --- | --- | --- |
| Linux | 就绪 | 内置原生运行时：X11/Wayland 剪贴板（`arboard`）、`bluer` BLE 传输 |
| Windows | 就绪 | 内置原生运行时：Win32 剪贴板、WinRT BLE（adapter/central/peripheral/advertiser）、Windows 网卡选择 |
| macOS | 可复用 | 无仓库内宿主适配层；需要剪贴板权限与打包工作 |
| Android | 可复用 | 无仓库内宿主适配层；需要进程内前台服务 |
| iOS | 可复用 | 无仓库内宿主适配层；后台剪贴板访问受限 |

## 单进程桌面模式

GPUI 桌面二进制（`xiaomi_interconnect`）独占剪贴板监视器
（`host::local_clipboard`）、SQLite 连接（`host::storage`）、小米传输层
（`src/runtime/sync`）与入站服务线程（`src/runtime/service_threads.rs`）。
`src/bootstrap.rs` 在取得单实例锁后装配并注入客户端。协议、发现、认证与平台 BLE/P2P 驱动位于同仓独立的 `interconnect-sdk/crates/`，由 `Runtime` 装配。应用无需额外守护进程。

`LaunchMode::from_args` 识别三种模式：

1. `MainWorkspace`（默认）：桌面窗口 + 进程内托盘；第二次启动会还原已有窗口并退出
   （Unix 用 `ui.sock`，Windows 用会话内命名互斥体 + 窗口还原）。
2. `MiShareConfirm`（`--mishare-confirm`）：入站文件接收确认对话框，由进程内入站路径
   在有设备投送文件时派发。
3. `Hidden`（`--hidden`）：自启动入口；窗口以最小化状态创建，关闭后隐藏到托盘，
   因此登录时不会弹窗。

## 小米设备适用范围

服务中没有任何按手机型号分支的逻辑，也没有 Xiaomi 17 专属常量。兼容性完全通过小米
Lyra MessageCenter 与 Universal Clipboard Channel SDK 的线协议协商。判断一台设备是否
受支持的依据是：其 HyperOS 构建暴露出这些协议服务、两端使用同一个小米账号、且局域网
允许它们建立已认证的 KCP/UDP 路由。仅凭机型名既不必要也不充分。
