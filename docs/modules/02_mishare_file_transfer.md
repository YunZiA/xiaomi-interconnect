# 模块 02：小米互传与隔空投送 (`MiShare`)

## 小米电脑双身份局域网接收

如果希望只用类型 21 上线，并试用双向互传、剪贴板和远程文件管理，可以选择[其他电脑主身份](15_other_pc_identity.md)。以下说明适用于保留小米电脑主身份的双身份方案。

在「设置 → 设备互联」保持「小米电脑」和跨设备流转开启。在「高级网络设置」打开「纯局域网接收」，首次点击「确认申请并开启」才会向小米申请第二份设备证书。手机和电脑需登录同一账号，并能在局域网内互相发现、访问。手机分享时选择名称带「（局域网）」的目标。手机可能缓存或合并名称，需结合电脑的监听状态和传输介质判定。

- 主身份 `PC (4)` 保留原证书、发现、剪贴板、通知、投屏、互传收发和直连策略。手机选中原目标仍可能请求 P2P。副身份失败时不代替用户改选主目标。
- 副身份 `OTHER_PC (21)` 使用独立设备 ID、证书、可信库和 KCP 端口。只在小米电脑主服务就绪时运行。关闭开关、停用跨设备流转、切换主身份或退出账号会停止接收端。再次启用复用该账号已签发的档案。
- 停止时立即撤下副身份的拨号入口。若 SDK 清理超时，运行时保留旧引擎，直到确认停止后才允许重新监听。开关按账号保留用户的最新选择，主身份可以继续运行。若界面提示仍在停止，请稍后重试，无需重新申请证书。
- 副身份只通过 mDNS 发现，物理同步不带 `wifi_capabilities` 或介质 32，可信同步的 `medium_types` 保持 0。只发布 `com.miui.mishare.connectivity:miLyraShare`，标志为 1，不带业务数据。认证后的 WLAN 互传支持 `pcmanager:miLyraShareTransfer` 和 `com.miui.mishare.connectivity:miLyraShareTransfer`，要求同账号认证与线路信任值 `0x30`。两者共用主身份的收件确认、保存目录和任务历史。支持本次连接协商的 Express 数据端口，不为副身份开放固定 TCP 入口。

### 兼容性与验收

[社区 Windows 11 与 HyperOS 的 LAN-only 记录](https://github.com/q1hangfpv/mi-hyperconnect-lite/blob/c7d1cafd1c0a252ae391ba7a0059428c0bf882c1/docs/LAN-ONLY.md)验证了独立类型 21 收件。2026-12-27，本项目在 macOS 上用测试证书和回环网络同时连接主、副身份。模拟手机分别通过两个完整服务名发送文件，接收内容逐字节一致，主身份剪贴板仍可用，关闭副身份后主身份继续发送。该测试未使用真实账号、无线网卡或手机分享页。

真机验收时先用主身份连接手机、建立剪贴板会话，再开副身份，从系统分享页选局域网目标分别发送小文件和大文件。核对请求为 `medium=128`、文件内容一致、主 Wi-Fi 关联未变化、剪贴板仍正常。关闭副身份后复测原目标的收发和其他业务。双身份能否同时显示以及不同版本手机选择的介质仍待实测。

### Windows 主身份的 P2P 兼容

电脑建组时在成功应答 `Response(0).upgrade` 内携带 `ServerAvailable`，换钥后的新请求也遵循此规则。确认和宽限期满只交接监听，不重复下发独立升级帧。手机建组时仍可接收独立的加密建组参数。

`WifiP2pConfig` 的字段 5 传信道号。Windows 按本次建组的 IPv4 地址定位虚拟接口，查询其实际工作频率并换算为信道号。主 Wi-Fi 可能与 GO 不同频，无法确认时填 0。字段 5 参考[社区协议定义](https://github.com/q1hangfpv/mi-hyperconnect-lite/blob/c7d1cafd1c0a252ae391ba7a0059428c0bf882c1/crates/proto/proto/lyra.proto#L252-L259)，字段 6 的设备类型和频段编码仍需真机复核。

[Windows 11 与 HyperOS 4 的反馈](https://github.com/YunZiA/xiaomi-interconnect/issues/4#issuecomment-8101551474)显示，手机开始关联后仍可能遇到驱动拒绝（`status_code=12`）。如需单独试验手机建组，给后台进程设置 `MISHARE_WINDOWS_VIRTUAL_GO=0` 后重启，仍须满足主身份的直连和切网偏好。单网卡加入手机组可能打断主 Wi-Fi 约 3–5 秒。移除变量并重启可恢复默认的本地建组能力。该开关不影响副身份。

## MacBook 模式

业务引擎仍按 `miShareBasic` 归并服务别名，外部声明和线路目标独立配置。参考小米互联服务 Mac 4.0.5 静态资料，`com.xiaomi.hyperConnect` 声明 `miLyraShare`、`miLyraShareTransfer`、`miShareBasic`，其中发现数据为大端八字节整数 1。出站请求发送到 `com.miui.mishare.connectivity:miLyraShareTransfer`。本机应用为 `com.xiaomi.hyperConnect`，平台 5，WLAN 128，信任等级 48，线路协商 15 秒。手机小米互传 5.5.1 已接受正文 `pkg_name` 为 `com.miui.mishare.connectivity` 的请求。

- 普通发送默认复用同网已认证 WLAN。关闭「同网始终优先局域网」后，可优先尝试保留主 Wi-Fi 的并发直连。「大文件直连」仅授权本批次在需要时临时切网。MacBook 关闭独立 Express 监听、固定端口 TCP 回退及同网 `52020` 试探。业务拒收或发送中断后不换线路重复发送。
- 个人热点由用户开启并手动连接。系统已关联时，DHCP、设备发现和认证可能尚未完成。`runtime/sync/mishare/hotspot.rs` 在发送线程最多等 25 秒，要求当前热点操作仍有效、同一对端的认证 WLAN 地址与活动接口同网段。等待期间不拨原网缓存地址，不发起 P2P 升级。取消、关闭热点、重新开启或身份变更会终止旧任务。
- 手机小米互传 5.5.1 在认证的控制通道上先发 Express 握手，数据端口与会话材料仅用于这次传输。互传控制帧仍通过加密的 KCP 通道发送，TCP 只接收或连接与该通道相同的本机及对端地址。收件端在确认前不读正文，不写文件。没有协商 Express 的原生对端仍可使用 KCP 文件流。
- 协商后的 `STREAM_SND` 第 5 号字段为清单中的文件标签，长度 -1 时取清单值。每一片的正文、流编号、偏移和长度一起认证，零长度尾片须精确落在文件末尾。手机可能在收到同意后重复发出同一清单，同一连接只回应一次，避免手机重复启动流。新连接会重新审批。
- 原生接收按本次清单逐一匹配文件标签和大小。流长度为 0 或 -1 时取对应文件的已确认大小，批量接收不依赖顺序或包编号。MacBook 每次确认都使用独立的本地进度标识，控制回复仍保留原任务号。
- 加密流在下载目录中独占临时文件，文件名只能是单个分量。完整接收后校验可识别的十六进制 SHA-256，然后提交文件。并发同名文件依次使用带序号的新文件名，历史记录保留实际路径。只有提交成功才回送流成功帧，提交或摘要校验失败尝试回送 `state=4`。若文件已保存但回执丢失，保留文件并提示确认失败。
- 选择直连时，MacBook 先在 `miShareBasic` 上提交文件声明。手机小米互传 5.5.1 在加密逻辑应答后，可能单独用 V2 复用头返回代理开通通知。仅在路由已认证、目标与客户端编号匹配、代理有效且协商字段长度正确时处理这个通知。文件请求与收件答复仍须通过本轮认证。等待超时会标出当前阶段，通知流结束单独报告。
- 参考小米互联服务 Mac 4.0.5 的 `createBleChannel` 与 `createP2PChannel`，应用分开处理控制和数据通道。手机同意收件后，应用在同一条 GATT 连接上向 `miLyraShareTransfer` 独立请求介质 32，把 `ServerQuery` 放在新请求里。已连通的 Basic 通道不再接收裸升级查询。直连交接须匹配新逻辑连接的编号、双方地址和已认证的网络参数，沿用本轮客户端与已确认的任务。由于此时已发出收件请求，后续建组或握手失败也不能再从 WLAN 请求一次。
- WLAN 根请求、子路由、BLE 双向升级及最终入组均检查宿主策略。协议要求 P2P 本身不构成切网许可。macOS 驱动在扫描后、后备命令及 DHCP 等待时复查许可，撤销、超时或失败释放关联。只清理能确认是本次产生的临时首选项，不重启射频，不抢占用户手动连接的其他网络。

### 验证记录

2026-12-25（东八区）在 macOS 27.3、Android 17 和小米互传 5.5.1 上关闭手机 WLAN，保持蓝牙可用，个人热点初始关闭，MacBook 显式允许异网。原发布版在开通代理时停住。手机侧已发出成功的逻辑应答和带 V2 复用头的代理通知。原程序把等待超时和通知流关闭合并成了同一条错误，不能据此认定手机提前断开 GATT。

分段复测中，处理代理通知后手机确认收件。在已连接的 Basic 路由补发升级查询会被手机丢弃。改用独立数据路由后，手机收到 `miLyraShareTransfer` 并进入角色选择。仅声明 `gc:go` 时，手机当次只保留了 `sta:soft-ap`，返回 36021。角色名和编号对照小米互联服务 Mac 4.0.5 的 `micontinuity_sdk`。以上事实限于本次协商，不代表所有手机关闭 WLAN 后都只保留这种角色。

补充 `sta:soft-ap` 客户端角色后，手机进入服务端升级阶段，但本轮没有收到可通过认证校验的升级应答。未使用未认证的网络参数，MacBook 身份的无热点 P2P 传输仍未通过。

同日另用小米电脑身份测试。手机关闭 WLAN 后仍可能接受 `gc:go` 协商，随后建组报 17007。若本轮已认证的 MessageCenter 交换明确给出 `wifi_switch=2` 且没有 IP，首个 Basic 请求就选择蓝牙，保留原有的代理与收件协商。无有效回复、状态未知或已有地址时不据此改路。验收时以手机端成品摘要、传输通道、两端网络以及热点和 P2P 状态共同判定，详见[分身份复验](13_macbook_identity.md#安装发布版分身份复验)。

2026-12-24 双端认证回环覆盖双向文件、进度、完成、取消、拒收与重试。协议测试覆盖错误摘要、同名文件、错序清单、数据截断和取消清理。

2026-12-25（东八区），macOS 与同账号 Xiaomi 17（Android 17，小米互传 5.5.1）接入同一 WLAN，MacBook 身份开启禁止自动切网、关闭异网直连。从手机文件管理器通过系统分享页选择“我的 MacBook”，反向通过桌面服务向同一台已认证手机发送。两个方向均观察到介质 128、传输进度、完成确认和手机任务成功。单文件、批量、传输中取消和重新发送均通过，成功样本的两端 SHA-256 一致。传输窗口内，两端网络采样均未发现变化，应用未发起入组。该结论限于上述同网环境，未验证 BLE 异网升级。文件大小与中断位置见[模块 13 真机记录](13_macbook_identity.md#真机记录)。

同日复测个人热点。手机退出 WLAN 后，Mac 通过 BLE 开启手机热点，手动连接后不额外等待发现刷新便提交发送。修复前因新地址尚未认证而失败，修复后经热点 Wi-Fi 双向各传 1 MiB，SHA-256 一致。关闭热点并重新启用手机 WLAN 后，两端恢复原网通信。此前无热点测试报 GATT 关闭时传输了 0 字节，未进入 P2P 入组。该错误的分段定位见上文，验收边界见[模块 13](13_macbook_identity.md#安装发布版分身份复验)。

## 电脑兼容模式及历史记录

> 文档状态：已跑通验证（生产可用）
> 核心协议服务：`com.xiaomi.mirror:CrossFileShare` / `miShareBasic` GATT
> 涉及关键源码：
> - `src/services/file_transfer/protocol.rs`：`MiShareFileSendProtocol` 信封、`MiShareFileSendRequest`、Express TLV 帧编解码与 SHA-256 校验
> - `src/services/file_transfer/engine/`：双向传输引擎（`mod.rs` 状态与分块、`inbound_tcp.rs` 入站监听、`outbound_express.rs` Express 通道、`outbound_kcp.rs` Continuity KCP 通道）
> - `src/runtime/sync/mishare.rs` 与 `mishare/ble.rs` 负责出站选路和 GATT 协商。Wi-Fi Direct 通过 GATT 协商后使用 KCP 传输正文。
> - `src/services/file_transfer/ble_gatt.rs`：BLE GATT 流式分块传输与 ATT WriteRequest 硬件确认流控
> - `src/platform/wifi_p2p/` 与 `interconnect-sdk/crates/interconnect-driver-{linux,windows,macos}/src/wifi_p2p/`：NetworkManager / Windows WLAN / macOS `CoreWLAN` 临时网络关联、能力探测及恢复守卫（平台桥接位于 `src/platform/wifi_p2p/mod.rs`，原生实现位于 SDK 驱动 crate）
> - SDK Core 的 `transport/p2p/` 负责介质协商，`session/p2p/` 负责 KCP 会话与通道交接，应用 `src/runtime/p2p_services.rs` 提供准入与保活策略
> - `src/gpui_app/views/mishare.rs`：主工作台设备卡片、拖拽投送与历史列表视图
> - `src/gpui_app/views/mishare_window/`：入站接收确认窗 (`confirm_window.rs`)，支持进程内直接弹出与独立子进程回退

---

## 1. 业务全景与路由拓扑

### 本次使用大文件直连

在「小米互传」点击「大文件直连」，阅读切网提示后点选手机并选择文件，或将文件拖到手机卡片。可一次选择多个文件，不按大小自动切网。已有待发送文件时，先选直连再点设备即可发送。取消选择、离开页面、切换账号或设备身份后，需要重新选择直连。

两端须开启蓝牙和 Wi-Fi。即使同网且已选择局域网优先，本批文件也只走 Wi-Fi Direct。蓝牙用于认证和协商。网卡支持时可用独立接口并发，必要时电脑会暂时断开当前 Wi-Fi，加入手机建立的临时组。完成、失败或取消后，驱动释放临时连接并尝试恢复原网络。实际能否建组、恢复及传输速度取决于手机、网卡和系统。不会自动连接个人热点。

「仅使用局域网」和禁用 P2P 仍然有效。直连不可用时停止发送，不会经普通 WLAN 或蓝牙重发。下一批普通发送、投屏和入站收件仍按原设置处理。

### 普通发送

要在同网时优先尝试无损并发直连，在「设置 → 设备互联 → 网络与直连」选择「智能连接」，在「高级网络设置」关闭「同网始终优先局域网」。此开关按主身份保存，不授予主 Wi-Fi 切换权限；多身份下副身份固定使用局域网，详见[网络策略](16_identity_routing.md#网络策略)。

电脑向手机发送时，先检查 WLAN 认证路由。同网优先直连要求蓝牙端点通过准入、主 Wi-Fi 可监测、驱动允许独立接口并发且未触发熔断。对仅由驱动声明支持、尚未实测通过的能力，应用在主网保护下尝试建链。显式热点和指定 IP 的 Express 路径沿用原有选路。没有并发条件时使用可用的 WLAN，不因文件大小或传输速度中途重发。

电脑及平板身份先协商直连，再请求手机收件。直连不可用且请求尚未发出时，检查原 WLAN 对端证书仍匹配后回退一次，日志显示 `P2P → WLAN`。这次协商不会把文件正文交给蓝牙。MacBook 身份先请求收件，再建立直连。所有身份发生认证失败、取消、账号或运行代次变更、已发出收件请求时均停止改路。

```mermaid
graph TD
    Start[发送文件] --> Mode{本次选择大文件直连?}
    Mode -->|是| Only[蓝牙认证并协商直连]
    Only -->|成功| P2P
    Only -->|不可用| Stop[结束本次发送]
    Mode -->|否| Choice{已认证 WLAN 可用且优先并发直连?}
    Choice -->|是| Direct[蓝牙协商并发直连]
    Direct -->|直连成功| P2P[直连 KCP]
    Direct -->|请求前介质不可用| KCP[已认证 WLAN]
    Choice -->|否| KCP
    KCP -->|成功| Done[continuity_kcp]
    KCP -->|请求前不可用且尚未尝试直连| Express{显式指定 IP 且支持 Express?}
    Express -->|是| TCP[ExpressChannel TCP]
    TCP -->|成功| Done2[express_channel]
    TCP -->|建连失败且允许回退| BLE
    Express -->|否且允许回退| BLE[BLE GATT 代理通道]
    BLE -->|直连成功| P2P
    P2P --> Done3[continuity_p2p_kcp]
    BLE -->|普通 GATT 流| Done4[continuity_ble_gatt]
```

### 通道定义与端口

1. **WLAN KCP**：
   - 入站监听广播端口固定为 UDP **52117**（`discovery::mdns::FIXED_INBOUND_KCP_PORT`），手机缓存该端口并会持续重试；
   - 会话级 KCP 监听器在 `52118..=52160` 内轮转申请物理 UDP 端口租约，区间耗尽时沿用内核动态分配回退，通过 `ResponseOfPeerPort` 通告端口（`interconnect-core::channel_rpc`）；已连接数据会话继续持有租约。原固定区间循环在启用 `SO_REUSEADDR` 时可能使并发监听器共享端口，现已由本地并发协商测试覆盖；手机真机兼容性仍待复验；
   - 出站时遍历对端 mDNS 广播的 `kcp_socket_addresses()`。
2. **ExpressChannel TCP**：
   - 默认端口 `14930`（`file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT`）；
   - 入站 Express 监听器使用 `14931..=14960` 并在末尾回绕（`services::file_transfer::channel_inbound`）；
   - `14929` 是剪贴板兼容 TCP 端口（`host::config::sync_port`），**不是** ExpressChannel。
3. **BLE GATT**：
   - 通过 BlueZ/WinRT 写入手机 `miShareBasic` GATT 服务，采用 ATT `WriteOp::Request` 逐包确认，收发进度 1:1 对齐；
   - 本机建组和独立客户端入组成功后，文件通道均记为 `continuity_p2p_kcp`。只有实际用蓝牙发送正文才记为 `continuity_ble_gatt`。
   - Linux 通过独立虚拟接口建组或并发入组。Windows 通过 WinRT `WiFiDirectAdvertisementPublisher` 在虚拟网卡建组，并通过 IP Helper 排除不可用网关。建组失败会释放虚拟接口，同网并发尝试不会退到物理网卡入组。Windows 真机实测仍待验证，见 [Windows 实施方案](../windows_wifi_direct_implementation_plan.md)。

实际写入传输记录的标签：`continuity_kcp`、`express_channel`、`continuity_p2p_kcp`、`continuity_ble_gatt`。

### 按服务区分的 P2P 升级与局域网策略

逆向 `com.miui.mishare.connectivity`（`p114u1/X.java`、`J1/q.java`、`J1/M.java`）与 `libmicontinuity.so`（`ServerClientSelectorP2P`）确认：手机侧对不同逻辑服务和不同对端 `device_type` 的通道升级策略存在本质差异：

#### 介质、资源策略与设备身份

这里的资源策略和已发出的介质请求是两层字段，不能互换。

| 字段或枚举 | 取值 | 含义 |
| --- | ---: | --- |
| `connectMediumType` | `2` | BLE |
| `connectMediumType` | `32` | Wi-Fi Direct（P2P） |
| `connectMediumType` | `128` | 现有 WLAN |
| `LinkChoice` | `P2P_PREFER` | 优先 P2P，资源不可用时允许通用裁决回到 WLAN |
| `LinkChoice` | `P2P_ONLY` | 只申请 P2P，不能把成功应答当作 WLAN |

手机互传 5.5.1 的电脑相关身份还分为三类。类型 4 是小米电脑，目标包名为 `pcmanager`，电脑模式互传固定先申请 `P2P_ONLY`。类型 21 是其他电脑身份，静态代码路径首次选择 WLAN。类型 14 是 MacBook，系统分享使用 `com.xiaomi.hyperConnect` 线路并直接走 WLAN。类型 21 的其他互联服务兼容性尚未完成真机验收，不能把它当作类型 4 的无损替代。

1. **电脑模式互传（`device_type = 4`，`pcmanager:miLyraShareTransfer`）首次请求 P2P，失败后是否重试取决于手机组件和错误码**：
   - 手机侧 `p114u1/X.java` 在 `device_type == 4` 时设置 `KEY_IS_PC = true`，`J1/q.java` 将目标包名设为 `"pcmanager"`，并无条件调用 `L(dVar)`（`p2pConnect()`，即显式指定 `connectMediumType = 32`）。
   - 旧样本（版本未核实）`J1/q.java` 的 `onChannelCreateFailed` 仅在目标包名为 `com.miui.mishare.connectivity` 时调用 `M(dVar)`（`wlanConnect()`，介质 128），不包含 `pcmanager`。
   - 小米互传 5.5.1 的 `J1/C0265t.java` 中，`P` 发起直连，`onChannelCreateFailed` 调用 `S` 判断是否改由 `U` 请求 WLAN 128。对仍有效、未判为旧服务端的 `pcmanager` 任务，回调错误码仅匹配 `26009`（P2P 占用）、`15035`（其他方已创建 P2P）和 `26013`（本机热点占用）。判断用的是手机回调值，不能仅凭桌面发出的建连应答推断回调值。
   - 对 `32` 请求直接回复 `Response.status=0`、不附带 `ServerQuery` 或 `ServerAvailable` 也不能复用当前 WLAN。2026-12-28 两次同网真机对照均进入 `kMediumUpgradeAsClient`，约 15 秒后报 `15006 timeout`，没有调用 `wlanConnect()`、没有申请 `128`，也没有文件落盘。
   - 若桌面端在物理 KCP 握手阶段因对端处于同一局域网而剥离 `PhysicalDeviceInfo.wifi_capabilities` 中的 P2P 能力位（`0x0060_0C00`），手机侧 `libmicontinuity.so` 的 `ServerClientSelectorP2P::ExecuteByLocal` 会在发送 `Request` 前直接以 **`status = 36018`（`p2p nego wifi capability not supported`）** 终止逻辑通道，连续重试 9 次后由 `M1/a.java` 与 `p021d2/H.java` 映射为 `-3001` 并弹出 **「PC正忙」**（`R.string.error_self_busy`）。
2. **剪贴板同步（`com.milink.service:universalClipboard`）支持同网保持 WLAN**：
   - 已有 WLAN 认证路由可独立开通剪贴板 Stream。P2P 失败后没有跨介质复用的通道服务端。
3. **主动互传的回退边界**。已通过 BLE 获取入组参数后，SDK 建链失败可由互传业务继续 BLE 传输。取消、停止或进入文件业务阶段后失败，均终止本次操作，避免重复请求手机确认。

#### 类型 4 的错误码回退表

以下错误码必须是手机收到的 `onChannelCreateFailed` 回调值。桌面端主动发送同一个数值，不能保证手机把它当作真实失败原因。

| 回调码 | 手机含义 | 是否调用 `wlanConnect()` | 结果 |
| ---: | --- | :---: | --- |
| `26009` | `wifi p2p in used` | 是 | 已真机验证 WLAN 128 收件 |
| `15035` | `logical conn p2p created by other` | 是 | 已真机验证 WLAN 128 收件 |
| `26013` | `wifi local ap in used` | 是 | 已真机验证 WLAN 128 收件 |
| `52020` | `channel not support` | 否 | 四次旧实验未见 WLAN 回退 |
| `36018` | `p2p nego wifi capability not supported` | 否 | 进入 PC 忙错误路径 |
| `36021` | `p2p nego no available roles after filter remote` | 否 | 不在电脑模式重试集合 |
| `26015` | `wifi remote ap in used` | 否 | 不在电脑模式重试集合 |
| `26025` | `wifi remote p2p in used` | 否 | 不在电脑模式重试集合 |

因此，在保留类型 4 的前提下，目前已确认的 WLAN 回退只有 `26009`、`15035` 和 `26013` 三条错误码路径。能力位剥离、直接成功应答、改成 `P2P_PREFER` 或发送 `52020` 都不能替代这三条路径。

```mermaid
graph TD
    Req[BLE 收到手机业务请求] --> Q{服务已启用且可升级?}
    Q -->|否| Skip[不启动 P2P]
    Q -->|是| Pending[回复并在当前 GATT 连接保存请求]
    Pending -->|过期、换钥或断开| Drop[丢弃请求]
    Pending -->|匹配的 ServerAvailable| Join[消费请求并入组]
    Join -->|失败| End[释放本次资源]
    Join -->|成功| KCP[SDK 建立控制连接并按逻辑地址分派]
    KCP -->|最后一个共享业务退出| End
```

- **设备级能力宣告（`p2p_advertise_medium` / `wifi_capabilities`）**：只要平台 P2P 后端可用（`p2p_supported()`）且 `MISHARE_P2P != never`，物理同步帧始终宣告完整能力值 `0x0078_BCEF`（`WIFI_CAPABILITIES_BASE | WIFI_CAPABILITIES_P2P_BITS`）与 medium `32`，确保手机在电脑模式下发起互传时通过 `36018` 校验。macOS 通过 `interconnect-driver-macos::wifi_p2p::MacosWifiP2pDriver`（`CoreWLAN` 关联与 `AF_LINK` MAC 探测）接入同一契约。
- **路由级升级判定**由 `P2pPolicy` 与 `WlanChannelProfile` 结合平台能力、偏好和当前路由的同网证据决定。已认证 WLAN 上的 `com.miui.mishare.connectivity:miLyraShareTransfer` 同网 32 请求符合策略时仍回复 `52020`。`pcmanager:miLyraShareTransfer` 默认按电脑模式策略处理，允许作为客户端入组时应答 `ServerQuery`，收到加密 `ServerAvailable` 后移交 `session::p2p::run_wlan_upgrade` 入组。独立的 BLE 被动升级没有已认证 WLAN 父路由，不能承诺失败后自动恢复 WLAN 业务。
- **电脑模式同网试探（默认 `26009`）**。小米电脑身份、`MISHARE_P2P=auto` 下，未设置 `MISHARE_PCMANAGER_LAN_PROBE` 时使用 `26009`。设置为 `15035` 或 `26013` 可切换两个实验码，显式设置 `26009` 也保持同一行为。`1` 和 `52020` 继续兼容原试探状态 `52020`，设置为 `0`、空值或未知值可关闭试探。每次换码后重启后台。仅在已认证 WLAN 子路由的 `SyncInfo` 完整服务名为 `pcmanager:miLyraShareTransfer`、请求介质为 32 且通过[同网判定](../xiaomi_continuity_wire_invariants.md#11-已认证的系统分享优先使用现有局域网)时，才用所选状态回复加密建连应答。保留 P2P 能力声明、父会话和原接收确认策略。直接业务根、BLE 和其他服务不参与此实验。移除环境变量后重启即可恢复默认策略。
- **真机判据**。启用「仅并发」，用手机系统分享小文件。核对后台试探日志及应答的 `metrics.status`，对照手机同一任务的 `p2pConnect()/onChannelCreateFailed()`、`wlanConnect()` 与建连结果。仅当本次互传改用 WLAN、文件落盘且内容校验一致时，才判为接收成功。其他服务的 128、重复申请 32、未命中同网判定和手机未发出请求应分别记录。
- **端口协商与退出恢复**。手机可以在 `LogiConnRequestFrame.private_data` 中仅携带 `NfcShareClientInfo` JSON，完成引入后再通过逻辑载荷发送 `RequestOfPeerPort` 或 `RequestOfCreateProxyChannel`。SDK 在识别到请求后创建通道。断开时撤销对应逻辑路由，若同一对端仍在共享网络投屏则继续保活。会话结束后入组守卫负责恢复原网络。
- **NFC 一碰传与角色协商（`pcmanager:miNfcShare`）**：手机触发 NFC 一碰传文件时通过 `pcmanager:miNfcShare` 请求 P2P 升级，且手机侧无同网 `52020` WLAN 回退；该线路在主身份（小米电脑 / MacBook）登记为 `p2p_required_wire_services`，不影响普通系统分享继续走局域网，副接收端（类型 21）与「其他电脑」身份不受理该线路。`interconnect-core` 统一按本机驱动能力与当前网络模式对 `role_pair_type = 1 (gc:go)` 与 `4 (sta:soft-ap)` 求角色交集并在收到 `ServerAvailable` 时强校验；角色 4 强制走传统 STA 入组（Linux 通过 `nmcli` DHCP 按对端 KCP 网段取址），在 `LanOnly` 或不具备并发能力的 `ConcurrentOnly` 下立即丢弃子路由，MacBook 与单网卡需切至 `AllowSwitch` 才可接通。
- **Linux 临时连接生命周期**：Linux P2P 原生驱动（原 `platform/wifi_p2p/linux.rs`，现迁入 `interconnect-sdk/crates/interconnect-driver-linux/src/wifi_p2p/native.rs`）为每次协商使用独立 profile，直接对已知 SSID 定向探测，并在配置提供有效单播 BSSID 和 2.4/5 GHz 频道时限定目标与频段。一次配置只激活一次，`nmcli` 等待 18 秒，子进程另有 20 秒上限，给首次扫描和随后认证保留余量。失败时主动停止该 profile 的激活并删除它，再恢复原连接；如果 NetworkManager 已自动恢复则不重复切网。网卡独占令牌在清理结束后释放，不修改原 Wi-Fi profile 或 Windows 后端。

#### 小米电脑身份的同网接收实测

2026-12-28，Xiaomi 17 / HyperOS 4（Android 17，小米互传 5.5.1，互联通信服务 6.0.510）与 macOS 27.3 同网。桌面使用小米电脑身份（类型 4）、仅并发、`MISHARE_P2P=auto`，保持原 P2P 能力声明。每个状态码单独重启试验后台，从手机系统文件管理器分享一个不同的小文件。下表的间隔取自桌面同一时钟，从记录拒绝应答到收到该线路下一次已认证请求，不含文件传输耗时。

| 桌面建连应答 | 手机失败回调 | 手机再次申请 | 间隔 | 落盘字节数 | SHA-256 |
| --- | --- | --- | ---: | ---: | --- |
| `26009` | `26009` | WLAN 128 | 54 ms | 91,545 | 一致 |
| `15035` | `15035` | WLAN 128 | 53 ms | 80,571 | 一致 |
| `26013` | `26013` | WLAN 128 | 54 ms | 91,549 | 一致 |

三轮手机均先记录 `P2P_ONLY` 和 `pcmanager:miLyraShareTransfer` 的 `mediumType=32`，随后 `onChannelCreateFailed` 收到对应错误码、`oldServer=false`，同一任务调用 `wlanConnect()`，仍向类型 4 的 `pcmanager` 请求 128。桌面三次收件均完成，原始样本、手机文件和实际收件文件的 SHA-256 逐一相同。三轮桌面 P2P 入组计数均为 0，测试期间对 Wi-Fi 连接标识、链路状态、接口地址及默认路由接口的 1,544 次采样未见变化。

2026-12-29（本地时间）按默认配置再次复测 `26009`。桌面保持小米电脑身份和 `MISHARE_P2P=auto`，未设置 `MISHARE_PCMANAGER_LAN_PROBE`。日志确认手机先请求 `medium=32`，桌面回复 `26009`，随后手机重新请求 `medium=128`；文件接收以 `SUCCESS` 完成并落盘 `31,667,053` 字节。复测前后 Wi-Fi 接口均保持 active，接口地址未变化，测试后默认路由仍指向原 Wi-Fi 接口。该轮未发生 P2P 入组或 Wi-Fi 断开。

这里验证的是首次申请 P2P 失败后，手机互传业务重新申请 WLAN。未观察到初次请求改为 `P2P_PREFER`。每个码只覆盖该版本、该场景的一次完整收件，不能据此比较可靠性或推断跨网、旧版本、大文件的表现。

#### 电脑回复成功但不升级 P2P 的对照实测

2026-12-28，在同一 Xiaomi 17 / HyperOS 4 与 macOS 27.3 环境再次保持小米电脑身份（类型 4）、仅并发和原 WLAN。对 `pcmanager:miLyraShareTransfer` 的 `request_conn_type=32` 直接回复 `Response.status=0`，不附带 `ServerQuery`、`ServerAvailable` 或其它升级帧。两次有效系统分享均得到相同结果：手机收到成功应答后仍进入 `kMediumUpgradeAsClient`，约 15 秒后以 `15006 timeout` 失败；手机没有调用 `wlanConnect()`，没有重新申请 WLAN 128，电脑没有生成接收文件。

这排除了“回复成功即可把 32 当作现有 WLAN 数据通道复用”的方案。对类型 4，想从 P2P 请求转为 WLAN，仍须让手机进入它认可的错误码回退分支。该对照期间原 Wi-Fi 连接标识、链路状态、接口地址和默认路由接口共采样 782 次，均未变化。

2026-12-24，macOS 27.3 同网实测，保留电脑身份（`device_type = 4`），开启 `52020` 试探后从手机系统分享向电脑发送文件。桌面端在已认证 WLAN 子路由上共收到 4 个 `pcmanager:miLyraShareTransfer` 请求，介质均为 32，每次均回复加密 `52020`。最后一条应答后继续观察超过 30 秒，未见互传改用 128 或进入文件接收阶段。恢复默认策略后，下一条请求完成 `ServerQuery` / `ServerAvailable` 协商，随后约 10 秒内未扫描到手机热点。手机系统及互传组件版本未核实，仅凭桌面记录不能区分自动重试和用户重复分享，也不能将结论推广到其他版本。

#### 直连与其他互传线路实测

2026-11-10，REDMI K90 Pro Max / HyperOS 4 的 Linux 现场诊断：电脑模式已完成认证并收到 `ServerAvailable`，多次关联被手机以 `ASSOC-REJECT status_code=1` 拒绝；旧流程在同一 SSID 上连续重试，使后续请求遭遇会话占用。首轮修复试用中首次激活在刚结束扫描时被 8 秒上限中断，第二次约 8.6 秒成功入组并完整接收图片。

同日，在 Ubuntu 24.04 / NetworkManager 1.46 环境验证最终版本：退出并重新运行客户端，通过手机系统分享连续发送 3 次图片，每次等待传输和 Wi-Fi 恢复后再开始下一次，用户确认全部成功，包括第一次。日志分别确认完整接收和恢复原 Wi-Fi，入组耗时约 8.5–8.7 秒。最终版本按手机下发频道限定频段，单次等待放宽到 18 秒，未再出现首轮测试中的过早取消；该结果仅覆盖上述环境和步骤。

NetworkManager 选项语义参考 [1.46.2 nmcli 手册](https://www.networkmanager.dev/docs/api/1.46.2/nmcli.html)及[连接属性手册](https://www.networkmanager.dev/docs/api/1.46.2/nm-settings-nmcli.html)：`--wait` 限制客户端等待，定向探测使用 `wifi.hidden`，`wifi.bssid` 限定接入点。

2026-11-09，REDMI K90 Pro Max / HyperOS 4（互传组件 5.4.4_20261023_1950），电脑网线、Wi-Fi、蓝牙同时开启：手机通过系统分享图片，原生互传服务快速回退后，确认弹窗约 3 秒出现，接受后传输完成；诊断中下一条 WLAN 请求间隔 23 ms，接收确认进程启动请求耗时 308 ms。以上为合并前版本的实测；当前远程版本已调整同账号接收界面，合并后的界面表现和 Windows P2P 入组仍需真机验证。协议字段和回退约束见[线路不变量第 8–11 节](../xiaomi_continuity_wire_invariants.md#8-mishare-入站-p2p-角色与-wlan-配置)。

#### 能力位常量定义

| 常量 | 取值 | 含义 |
|---|---|---|
| `WIFI_CAPABILITIES_BASE` | `0x0018_B0EF` | 原生抓包值 `0x0078_BCEF` 去掉 P2P 四位后的基数 |
| `WIFI_CAPABILITIES_P2P_BITS` | `0x0060_0C00` | `bit10` / `bit11` 使能门 + `bit21` / `bit22` 能力标志 |

### 单网卡并发直连策略、闭环限速与物理链路共享

完整规范见[《单网卡并发直连适配实施方案》](../single_nic_concurrent_direct_plan.md)。当前分支已完成以下策略与传输机制落地及离线单元测试覆盖（多品牌真机并发表现仍待阶段 10 实测）：

1. **`WifiDirectMode` 三档单源网络策略**（替代旧版分散的切网布尔值镜像；业务服务层严禁直接读取切网偏好静态截断 `WlanChannelProfile`，由 `scripts/check_arch.sh` 静态门禁强制约束）：
   - **`LanOnly`（仅使用局域网）**：严格只允许局域网路径（复用已认证链路与同网 WLAN / Express TCP），**零 P2P 建组/入组、零 BLE GATT 文件传输回退**；无可用局域网路由时立即快速失败并提示接入同一局域网，剪贴板/通知/响铃等轻量蓝牙业务不受影响。
   - **`ConcurrentOnly`（智能连接 · 默认不断网）** 普通任务仅尝试不打断主 Wi-Fi 的并发直连（`STA + GO` / `STA + 独立 P2P GC`）。同网默认优先局域网，可在高级设置中调整顺序。「大文件直连」仅允许本次选中的出站互传任务临时加入手机直连组，不改变本模式或其他任务的权限。
   - **`AllowSwitch`（允许切换网络）**：在局域网与无损并发均不可用时，允许经显式授权临时切入手机 GO 并在传输结束后于安全前提下恢复原 Wi-Fi。
2. **动作级切网门控与虚拟 GO 失败零 15 秒黑洞**：
   - `WifiP2pDriver::switches_primary_wifi_for(P2pAction)` 按具体动作（`HostAutonomousGo`、`JoinConcurrentGc`、`JoinLegacySwitchSta`）精确判定是否打断主 Wi-Fi，避免驱动静态布尔把虚拟 GO 失败后的物理入组误判为「免切网」。
   - `RouteStage::PreparingLocalP2pGo` 建组失败或超时准备回退时，先调用 `allow_client_join_for_service` 校验该业务是否允许入组。没有获准的入组动作时，不向手机回发 `can_be_client = true`，避免诱发手机建组后空等。
   - 小米电脑可启用[类型 21 副身份](#小米电脑双身份局域网接收)。副身份固定使用 `LanOnly`，主身份的三档网络模式和单次大文件直连授权均不会改变副身份的策略。
3. **闭环限速与入站窗口反压**：
   - `TransferRateCoordinator` 复用 `BulkStreamController` 的双桶 `min_rtt_us`、`srtt_us` 与重传信号实施低优先级退让（类 LEDBAT 策略），在主网拥塞或妙享投屏处于 `Streaming` 时自动下调文件互传带宽配额并在恢复空闲后平滑回升。
   - 出站（桌面 → 手机）由统一令牌桶同时覆盖 KCP 文件流（`EncryptedChannelStream::send_from_reader`）与 Express TCP（`outbound_express.rs`）；入站（手机 → 桌面）**严禁**写盘前简单 `sleep` 阻塞，而是通过动态收敛 KCP 接收通告窗口与 Express TCP 套接字读取节拍实施平滑反压，避免触发手机端 KCP 重传风暴。
4. **同对端物理直连共享**：
   - `P2pPolicy` 与 `src/runtime/p2p_services.rs` 按已认证对端维护活跃物理直连的引用计数租约：同一手机已通过虚拟 GO 或并发直连建立物理链路时，互传与投屏直接复用同一物理地址并各自保持独立加密逻辑通道；仅当该对端全部关联业务均结束后，才按空闲宽限期回收虚拟网卡与 P2P 租约。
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

应答消息 `MiShareFileSendRequestResponse {request_id, task_id, reject_reason}`，`reject_reason = 0` 表示接受；单任务专享加密通道上，HyperOS 可能省略 `task_id`/`request_id` 或填写接收端自行分配的 `task_id`，`FileSendCompleteResponse` 同样遵循该语义（若已确立非空对端 `task_id`，完成确认仍会拒绝互相冲突的非空任务 ID）。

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

- **Continuity KCP 文件流（`Packet::FromFile`）**保留 `miShareBasic` 物理与逻辑握手和文件线协议。标准业务块为 `CHANNEL_FILE_DATA_CHUNK_LEN = 64_592` 字节，对应 48 个 KCP PUSH 分段，加密分片明文上限为 `CHANNEL_FRAGMENT_PLAINTEXT_LEN = 65_244` 字节。
  - 对端接受文件流后，发送端启用 `enable_bulk_stream_mode()`，通过 `wait_for_bulk_send_slot()` 控制入队。`BulkStreamController` 的初始水位为 24 段，最高 1280 段，并受对端 `rmt_wnd` 和共享配额约束。ACK 额度随有效水位变化。分块节拍最短为 250 微秒，减少连续突发对小接收缓冲的压力。
  - 发送端从 `CMD_ACK` 时间戳提取批次最小 RTT，通过两个 5 秒桶更新近期最低 RTT，并观测 ACK 间隔。低延迟慢启动按最新窗口探测带宽，稳态按相邻窗口的总交付量和总耗时估速。突发重传触发退让后，至少等待一个平滑 RTT 且不少于 15 毫秒再扩窗。
  - 快速重传阈值保持 `fast_resend = 5`。本地重传超时下限默认为 60 毫秒。待发和未确认的分段合计达到 192 段，且过去 60 毫秒没有单次 1～4 段的零星重传时，下限提高至 100 毫秒，降低短暂积压引发的整批重传风险。下限用于后续 ACK 更新，不改写已发分段的截止时间。
  - 发送槽与 ACK 排空的 30 秒超时随待发分段数下降而顺延。UDP 套接字配置 4 MiB 收发缓冲，对 `WouldBlock`、macOS `ENOBUFS` 和 Windows `WSAENOBUFS` 做有界重试，使用 `poll`（Unix）、`WSAPoll`（Windows）及亚毫秒等待驱动唤醒。
  - 流式发送和排空期间收到 `FileSendCancel`、`FileSendError` 或 `state=4` 立即中止。`HashingReader` 校验实际发送字节的 SHA-256，提交前发现文件被替换时发送 `state=4` 中止。发送 `state=3` 后留出 60 秒终态确认窗口。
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

- KCP 文件流在最后一个数据块的全部分片入队后，保留本次流的首个有效 `state=3` 确认。即使确认先于本地提交到达，发送端仍要校验 SHA-256、发送提交帧并等待 KCP 确认全部分段。排空期间的取消、错误或 `state=4` 仍会中止发送。只有缺少流确认时才继续等待，最长 60 秒。相关时序由[回环测试](../../interconnect-sdk/crates/interconnect-core/src/channel_rpc/stream/confirmation_tests.rs)覆盖。
- 进度通过 `mishare.transfers` 的 `TransferProgress` 暴露（`total_bytes`/`transferred_bytes`/
  `total_chunks`/`received_chunks`/`is_complete`/`phase`/`transport_channel`）。同一个任务 ID 贯穿 WLAN、Express 或 BLE 介质选择，`phase` 区分连接、等待许可、传输、等待完成确认、完成、失败、取消和结果未知。出站完成必须基于对端明确的流级接收确认（`Packet::FromFile state=3` / `STREAM_RCV_END(status=0)`）并在发送且刷出 `FileSendComplete` 后收到匹配的 `FileSendCompleteResponse`（10 秒超时），或明确观测到对端主动关闭连接/路由（`CloseReason::PeerClosed` 或底层传输 EOF/Reset）；通道仍打开但超时未回、或本地取消/运行时停止/账号切换/路由撤销均不得宣布成功，进入 `AwaitingConfirmation` → `OutcomeUnknown` 或失败态。
- 手机明确拒绝接收时，任务保持 `phase=failed` 并携带 `rejected=true`。旧记录缺少该字段时按普通失败处理。桌面通过 [Application API](12_application_api.md) 订阅任务变更，按任务 ID 合并进度，拒收对应 `AppError::TransferRejected`。
- **介质回退白名单**：WLAN 建连阶段仅 `NotFound`、`NotSupported`、`ServiceUnavailable`、`Timeout`、`Transport` 允许尝试备用介质。认证失败、取消、非法参数/状态、代次断开、背压、内部错误和未来未识别分类均终止本任务；缺少认证对端或结构化失败原因也不能回退。等待期限到达时必须成功撤销未就绪任务，若终态并发到达则读取真实失败。Express 仅明确的 TCP 建连不可用错误允许回退，协议握手、文件 IO、权限及已进入业务阶段的失败均不允许。
- 发送侧桌面通知只覆盖**开始**（`mishare_sending`）与**结束**（`mishare_sent`）两个时刻，另有接收侧 `mishare_receiving` / `mishare_received`；没有逐百分比、逐速率的通知推送。这些弹窗统一受「系统桌面通知」与「小米互传」分项开关控制，关闭后不影响文件传输与界面任务进度。
- 取消进行中/等待中的传输：行内 ✕ 调 `mishare.cancel_transfer`，id 写进本
  `FileTransferEngine` 的**实例级**取消集合（`request_cancel`），记录保留为已取消终态。
  直连、已注册 Stream 及 Express 数据线程共享所属实例的取消状态，在分块/读取边界
  停止落盘并关闭数据连接；不同宿主的同名任务互不影响。
- 取消后的迟到上报会被 `report_mishare_progress` / `report_external_progress` 丢弃——否则一次
  `is_complete=true` 会把刚移除的记录重新插回列表、显示成「传输完成」（曾经的真实 bug）。
- 删除记录走 `mishare.remove_transfer`（行尾 🗑）；先撤销任务、再删除记录，保留实例内取消标记，避免延迟确认把已经删除的记录重新插回。新的出站任务使用新 ID。
- `mishare.cancel` 与界面取消都按本地任务编号停止传输。工作线程将它映射到本次线路任务号，按所在通道封装 `MISHARE_TAG_FILE_SEND_CANCEL`。接口返回的参考包长度不能证明对端已确认。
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

- 「小米互传」收起时一排展示两台设备。用鼠标左右拖动卡片、触控板横划或按住 Shift 滚动滚轮可切换设备，单击卡片选择文件。
- 下拉传输面板顶部的拉手展开全部设备，上推收回横向设备栏，也可点击标题旁的设备数量切换。展开后，设备较多时可在设备区内滚动。
- 拖入文件时自动展开全部可投送设备，横划后可见的两台仍在首排。在目标卡片上松手即可发送。拖到正文上、下边缘可自动滚动。取消拖拽会恢复原来的展开状态、横向位置和记录位置。
- macOS 安装包内置访达右键扩展 `XiaomiInterconnectFinderSync.appex`（`com.apple.FinderSync`）：右键选中文件或目录时在一级菜单展示「使用小米互传发送」；点击后写入沙盒缓存清单并通过 `xiaomi-interconnect://mishare-send?manifest=...` 唤起主应用，校验并删除清单后切至「小米互传」页暂存待发文件、展开设备列表等待点击目标发送。
- Windows 绿色单文件版在「设置 → 通用 → 资源管理器菜单」提供两项免管理员、免签名的独立开关（由 `src/host/windows_context_menu.rs` 单源维护，不写入 `config.json` 镜像）：
  - **文件右键互传菜单**：写入 `HKCU\Software\Classes\*\shell\XiaomiInterconnectMiShare`（`MultiSelectModel = Document`），执行 `"<exe>" --mishare-send -- "%1"`。Windows 10 在一级右键直接显示，Windows 11 位于「显示更多选项」（Shift + 右键）。多选文件并发拉起的多个短进程经 `IpcServer` 200ms 滑动防抖 / 800ms 上限窗口去重合并后单次推给主界面（冷启动同样支持 10 秒重试转发与 `pending_mishare_send` 合并）。
  - **「发送到」菜单**：在 `FOLDERID_SendTo` 目录创建当前语言对应的 `小米互传.lnk` / `Xiaomi MiShare.lnk`（参数 `--mishare-send --`），支持多选文件单进程一次传入。
  - 后台启动加载语言偏好后及切换界面语言时自动调用 `windows_context_menu::sync_if_enabled()`，已启用项会在绿色版挪动目录或切换语言后自动校正可执行路径、图标与菜单文案（同时清理旧语言 `.lnk`）。
- Linux 安装包不注册文件管理器右键菜单，也不安装 Nautilus 脚本；安装脚本会主动删除历史版本遗留的
  `com.xiaomi.interconnect.mishare.desktop` 与 `~/.local/share/nautilus/scripts/发送到小米设备 (MiShare)`。

### 4.2 入站确认与通知

- **入站弹窗策略 (`MiShareConfirmWindow`)**：
  - **同账号认证通道**：仅当上游实际验证的账号主体与当前宿主账号一致、宿主明确安装同账号自动接收策略且接收处理器存在时，才返回免确认接收（`reject_reason = 0`），并展示接收浮窗；发现哈希、IP、本机持有证书不构成对端身份凭据。
  - **未满足自动接收授权**（包含旧直连局域网与未取得完整证书证明的 BLE/P2P 兼容路径）：仅允许用户对本次请求人工确认。
  - 未注册处理器、用户拒绝、连接断开、代次失效、超时均拒绝；28 秒确认窗口内继续推进控制连接，迟到应答不能复活请求。无桌面环境或环境变量本身不授予自动接收许可。
  - 已认证 MiShare 与 CrossFileShare Socket 由 SDK Stream 注册表按明确服务别名准入。控制循环仍属于业务；KCP 文件流使用 `EncryptedChannelStream`，ExpressDataSocket 保留同次协商的传输密钥、独立 TCP 端口及一次性接收闸门，仅在确认且发出 `STREAM_RCV_BEGIN` 后创建或写入数据文件。
  - 2026-12-06 Linux 本地 KCP 回环测试：通过已注册 MiShare Handler 发送控制请求，缺少确认处理器时收到拒绝，迟到文件元数据也收到流拒绝；测试历史兼容 fallback 未被调用，下载目录没有数据文件。该测试与模拟的确认断开/超时、双实例取消隔离测试不等同于真机互传验证。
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

- `MiShare background transfer completed` 中，`transport=continuity_kcp` 对应 WLAN，`transport=continuity_p2p_kcp` 对应直连。
- 直连在请求收件前不可用且原 WLAN 仍有效时，可在本次传输的回退记录中看到 `P2P → WLAN`。
- 全部失败：`MiShare background transfer failed`，同时 `last_error` 记录「隔空互传发送失败」。

## 多通道 MiExpress 发送与发起前摘要（2026-12-31）

- **协商通道默认启用**：`channel_adapter.rs` 的出站流对所有主身份（含 XiaomiPc）都先等待手机在加密控制通道给出的 MiExpress TCP 数据连接邀请（`TlvHandshake { port, lanes, key }`，lane 上限 16）；900 ms 内未收到邀请才回退原生 KCP 单流。此前以 `!express_enabled()` 限定只对 MacBook/OtherPc 开放，XiaomiPc 固定走 KCP 单流，实测约 13 MB/s。
- **多 lane 并行**：`outbound_negotiated.rs` 并发建立全部数据连接（`TCP_NODELAY` + 4 MiB 收发缓冲）；`StreamRcvBegin.status = 1` 走有序单 lane（lane 0），`status = 2` 按 256 KiB 分块轮询分发到各 lane。每条 lane 独立写线程 + 深度 4 的队列，主线程在队列满时继续推进 KCP 控制并检查取消。全部 lane 以 `Flush` 屏障确认写完后，再在 lane 0 发送空分片 EOF。该路径不再经过 60 MiB/s 令牌桶。
- **发起前摘要**：`runtime/ui_commands/mishare.rs` 的 `VERIFY_OUTBOUND_DIGEST` 目前为 `false`：发送请求只做文件属性登记并立即返回，`FileSendRequest` 的摘要字段留空；`outbound_native` / `outbound_express` / `outbound_negotiated` 对空摘要跳过本地 SHA-256 断言。恢复为 `true` 时由后台发送线程补算摘要（任务进入 `Preparing`「正在校验文件」阶段，可取消），算完再发起传输。
- 验证：`engine/mod.rs` 单测覆盖轻量登记与后台摘要（取消、大小变化）；`outbound_negotiated/tests.rs` 覆盖有序与并行两种流模式的多 lane 分发及 lane 0 EOF。
