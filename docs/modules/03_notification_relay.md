# 模块 03：跨端通知流转 (`notifi_trans`)

> 文档状态：已跑通验证（生产可用，在 K90 Pro Max / HyperOS 4 实测验证）
> 核心协议服务：`com.xiaomi.dist.notification.trans` / MessageCenter 动态 topic `notifi_trans`
> 涉及关键源码：
> - `src/services/notify_trans/mod.rs`：`MessageEntity` 封装、方法常量、默认订阅列表、加解密数据结构定义
> - `src/services/notify_trans/client.rs`：握手状态机、阶段流转（`exc_key → key_callback → ack_key → sub → ready`）与重试退避
> - `src/services/notify_trans/delivery.rs`：局域网与云端解密后的共同接收入口、通知指纹去重与一次性入库
> - `src/runtime/notifications.rs` 管理桌面提醒设置，展示已入库的手机通知，不再次回报接收 API。
> - `src/host/notification_preferences.rs` 定义通知分类、持久化字段和弹窗判定规则。
> - `src/host/app_icon_cache.rs`：小米应用商店图标解析、异步抓取、磁盘缓存与失败冷却
> - `src/host/notify.rs`：系统桌面通知推送（`notify-rust`）、验证码提取与操作按钮
> - `src/host/notify/phone.rs`：来源应用名称映射、手机通知标题与应用图片
> - `src/host/notify/freedesktop.rs`：Linux 通知的持久 D-Bus 发送连接、标准通知参数和动作信号
> - `src/host/notify/win_toast.rs`：Windows 手机通知的原生 WinRT Toast 投递（`appLogoOverride` 小方图标与显式静音）
> - `src/gpui_app/views/notifications_view.rs`：主工作台「通知流转」历史记录列表、快捷复制与清空操作

---

## 1. 业务全景与端到端交互

跨端通知流转允许将手机端收到的即时通讯应用通知（如微信、QQ）、验证码短信以及系统日程等无缝同步至桌面，并在桌面弹出高优先级横幅提醒。

```mermaid
sequenceDiagram
    autonumber
    participant PC as 桌面客户端 (Interconnect)
    participant Phone as 小米手机 (HyperOS)
    participant Store as 小米应用商店 CDN
    participant Desktop as 桌面通知系统 (notify-rust)

    Note over PC,Phone: 1. 密钥协商阶段
    PC->>Phone: noti_trans.exc_key (请求流转动态密钥)
    Phone-->>PC: key_callback.success (下发 encryptionKey + encryptionNumber)
    PC->>Phone: noti_trans.ack_key (确认生效 enc_number)

    Note over PC,Phone: 2. 应用订阅阶段
    PC->>Phone: noti_trans.sub (提交订阅应用列表: {packageName, firstInstallTime})
    Phone-->>PC: sub_callback.result (逐应用结果 + resultCode，状态转为 Ready)

    Note over Phone,Desktop: 3. 实时消息接收与展示
    Phone->>Phone: 收到手机短信/QQ消息 (AES-256-GCM 加密正文)
    Phone->>PC: noti_post.post (推送加密通知包)
    PC->>PC: 解密正文，提取包名 (com.tencent.mobileqq)
    opt 本地无图标缓存
        PC->>Store: 后台线程查询应用高清图标并写入磁盘缓存
    end
    PC->>Desktop: 弹出桌面通知 (带来源应用真实图标 + 复制验证码操作)
    PC->>PC: 入库通知流转历史列表
```

动态 topic 在 MessageCenter 中的记录形态为 `topic_id = 0xFE`，topic 名 `notifi_trans` 随 `baseData` 下发；这与剪贴板的静态 `topic_id = 2` 不同。

---

## 2. 协议状态机与握手流程规范

所有通信均通过 MessageCenter 的动态 topic `notifi_trans` 传输。载荷为 JSON 序列化的 `MessageEntity`：

```rust
pub struct MessageEntity {
    #[serde(rename = "className")]  pub class_name: String,
    #[serde(rename = "methodName")] pub method_name: String,
    #[serde(rename = "data", skip_serializing_if = "Option::is_none")]
    pub data: Option<HashMap<String, serde_json::Value>>,
}
```

`data` 是 `Option<HashMap<String, serde_json::Value>>`：字段顺序不稳定，因此用 map 而非结构体；`None` 时该字段不序列化。

### 2.1 握手阶段与重试边界

```text
       ┌───────────┐
       │   Init    │
       └─────┬─────┘
             │ 发起 exc_key
             ▼
      ┌─────────────┐   手机返回 -2 (待授权)
      │ExchangingKey├───(超时即转 TimedOut)
      └──────┬──────┘
             │ 收到 key_callback(success)
             ▼
      ┌─────────────┐
      │ Subscribing │── 发送 sub 列表
      └──────┬──────┘
             │ 收到 sub_callback(result)
             ▼
      ┌─────────────┐
      │    Ready    │◄── 握手完成，实时监听 noti_post 推送
      └─────────────┘
```

- `ExchangingKey`：`MAX_ATTEMPTS = 5`，每次间隔 `RETRY_DELAY = 3 s`；5 次后状态转 `TimedOut`。
- `PermissionDenied`（手机正在弹授权窗，`code = -2`）：`PERMISSION_ATTEMPTS = 20`，同样 3 秒间隔继续重试，**不会**因次数耗尽而转 `TimedOut`——20 是这条路径的上限，而不是全局 20 次。
- 其他阶段共用 `MAX_ATTEMPTS = 5`。
- `key_resets` 达到 `MAX_ATTEMPTS` 后回到 `ExchangingKey` 并清零尝试计数。

#### Step 1: 密钥交换请求 (`exc_key`)

```json
{"className":"noti_trans","methodName":"exc_key","data":{}}
```

#### Step 2: 手机密钥回调 (`key_callback`)

```json
{
  "className": "key_callback",
  "methodName": "success",
  "data": {
    "result": {
      "encryptionKey": "<Base64_Encoded_AES_Key>",
      "encryptionNumber": 10024
    }
  }
}
```

错误码：

- `CODE_SWITCH_OFF (-1)`：手机端通知流转开关未开启（`switch_off`）。
- `CODE_NO_PERMISSION (-2)`：手机正在弹出授权确认窗，进入 `PermissionDenied` 并持续退避重试。
- `CODE_NO_ENCRYPTION_KEY (-3)`：密钥失效，重新触发 `exc_key`。

#### Step 3: 密钥确认 (`ack_key`)

```json
{"className":"noti_trans","methodName":"ack_key","data":{"enc_number":10024}}
```

#### Step 4: 应用订阅 (`sub`)

`app_list` 的元素是 `SubscriptionAppInfo{packageName, firstInstallTime}` 对象。默认列表由
`default_subscription_app_list()` 提供（12 个包名，`firstInstallTime` 填 `0`）：

```
com.android.incallui, com.android.mms, com.miui.mms,
com.tencent.mm, com.tencent.mobileqq, com.tencent.wework,
com.alibaba.android.rimet, com.ss.android.lark, com.coolapk.market,
com.xingin.xhs, com.eg.android.AlipayGphone, tv.danmaku.bili
```

```json
{
  "className": "noti_trans",
  "methodName": "sub",
  "data": {
    "app_list": [
      {"packageName": "com.tencent.mm", "firstInstallTime": 0},
      {"packageName": "com.tencent.mobileqq", "firstInstallTime": 0}
    ]
  }
}
```

旧版本手机若下发裸字符串数组，`app_list()` 仍按字符串解析以保持兼容，但桌面端发出的一律是对象形式。

#### Step 5: 订阅完成确认 (`sub_callback`)

```json
{
  "className": "sub_callback",
  "methodName": "result",
  "data": {
    "code": 0,
    "result": [
      {"appInfo": {"packageName": "com.tencent.mm", "firstInstallTime": 0}, "resultCode": 0},
      {"appInfo": {"packageName": "com.android.mms", "firstInstallTime": 0}, "resultCode": 0}
    ]
  }
}
```

- `data.result` 是**逐应用结果数组**，元素为 `SubscriptionResult{appInfo, resultCode, reason?}`；
  未安装的应用可能返回 `-20001`，而同一响应中的其他应用仍可为 `0`。
- `resultCode = 0`（`Ready`）表示该应用订阅生效；整机状态只在收到 `sub_callback` 后进入 `Ready`。
- `code`（外层）保留兼容用途，判定就绪以逐应用 `resultCode` 与 `methodName == "result"` 为准。

---

## 3. AES-256-GCM 数据加解密规范

流转通知的敏感字段（标题、正文、大文本摘要）在手机侧经过 AES-256-GCM 加密：

- **加密算法**：`AES-256-GCM`（对称密钥 32 字节，源自 `encryptionKey`）。
- **密文字节排列**：
  ```text
  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
  |    12 字节随机 IV 向量      |  任意长度 CipherText 密文正文   |
  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
  |               16 字节 GCM Auth Tag 校验标签                    |
  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
  ```
- **封装形式**：上述整段字节经标准 Base64 编码后存放在 `NotificationMessage` 的对应字段。
- **解密防篡改**：先校验 16 字节 Tag，认证失败则静默丢弃该字段。
- **明文直通**：不是 AES-GCM 信封形状的字段（普通字符串、数字、URL 等）按明文透传，不做解密尝试。
  外层 D2D 通道已完成认证，因此明文透传不构成信任缺口；这条通道就是本模块的认证边界。
- 密钥按**已认证设备 ID**索引，并在该设备最后一条路由关闭时丢弃。

---

## 4. 来源应用高清图标解析与缓存

1. **包名提取**：从通知的 `packageName` 字段取得 Android 包名。
2. **磁盘缓存 (`host/app_icon_cache.rs`)**：
   - 路径：`<data_dir>/Cache/app-icons/<sha256(package)>.png`（文件名是包名 SHA-256 的 hex 摘要，不是包名本身）；
   - 历史列表在图片上直接裁圆角。系统弹窗按需生成同目录的 `<sha256(package)>.rounded.png`，半径为短边的四分之一。副本与原图修改时间一致时复用，生成失败时沿用原图；
   - 只有磁盘缓存层，没有内存图标字节缓存；
   - 命中且未超过 `CACHE_TTL`（30 天）时直接返回路径，不做任何网络请求。
3. **后台抓取**：
   - 未命中时由 `notification-app-icon` 后台线程查询小米应用商店公开接口并写入缓存；
   - **绝不阻塞通知流转**：下载完成前界面使用应用名首字占位气泡；
   - 单个包名失败后进入 `FAILURE_COOLDOWN`（10 分钟）冷却，冷却期内不再重试。
4. **隐私边界**：图标查询只发送包名字符串，不携带用户 ID、设备信息或通知正文。
5. **系统弹窗**只展示标题和正文预览，不附加设备名或应用来源行。缺少标题时用应用名，未知应用的包名以「手机通知」代替。预览与标题相同时省略预览。只有标题和截断后的预览都未显示验证码时，才补上验证码。
6. **图标和分组**仍归属「小米互联」。有缓存时使用来源应用图标，Linux 同时发送 `app_icon` 和 `image-path`，后者供 GNOME 46 显示通知内容图片；Windows 通过原生 WinRT Toast 的 `appLogoOverride` 将图标显示在标题左侧（方形小图标），不发送正文大图，避免 `notify-rust` 的 `image-path` 在 Windows 上触发通栏大图布局。无缓存时使用小米互联图标，不等待下载、不补发重复通知。
7. **历史列表**只在缺少图标且标题与应用名不同的情况下补充应用标签，未知应用保留完整包名。仅当查看全部设备且历史中有多个通知来源设备时，卡片才显示设备名。


---

## 4.5 小米云端 MiPush 双通道兜底 (`services/notify_trans/mipush_cloud.rs`)

除局域网 `notifi_trans` Topic 通道外，桌面端同时实现小米云端 MiPush 长连接通道：

1. **Slim XMPP 通道绑定**：连接小米推送服务器并完成 `chid=5` 绑定与 `regId` 注册。
2. **云端互联订阅**：调用小米云端互联 API 注册本机 `regId` 并按 `peer_id` 订阅同账号手机通知推送。
3. **跨网段兜底与去重**：当手机与电脑不在同一局域网或局域网 Topic 尚未建链时，通知经 MiPush 云端加密下发。两条通道解密后均进入 `NotifyTransService::publish_notification`，先过滤和去重，再写入一次历史，最后调用展示钩子；桌面展示不再次调用 `notify_trans.report`。
4. **消息身份**：使用设备身份、应用、消息序号、通知 ID/Key、通知时间、类别、标题、正文和验证码判断重放，忽略设备名称、发送目标和点击路由参数的通道差异。最近 60 秒保留最多 128 条指纹；并发通道也只允许一条入库和展示。相同文字的新序号、新通知时间或更新正文继续接收，不能仅按标题和正文去重。
5. **历史边界**：修复后的接收逻辑不修改已保存的历史。旧版本因服务入库后又经展示回调二次回报而产生的重复行仍保留；验证时检查新通知的新增条数。

## 4.6 桌面通知业务级开关

「设置 → 通用 → 桌面提醒」提供剪贴板、小米互传、通知流转、设备查找四个分类开关。关闭「系统桌面通知」会隐藏分项，重新开启时恢复原有选择。单独关闭弹窗不影响剪贴板同步与历史、互传收发、手机通知入库、设备响铃或托盘闪烁。

- `NotificationPreferences` 同时保存总开关和各分类原值。`config.json`、设置 IPC 快照和只读 `ui.full_snapshot` 沿用顶层的 `notifications_enabled` 与四个 `*_notification_enabled` 字段。旧配置缺字段时默认开启。某个字段出现非布尔值时仅关闭该项，保留设备身份与其他设置。
- `SettingsApi::set_notifications` 和 `set_notification_category` 支持进程内调用及 `SettingsRpc::SetBool`。分项通过 `BoolSettingKey::NotificationCategory` 携带分类。运行时串行保存单项变更并发布 `Domain::Settings`，不重配互联服务或重新广播。JSON v1 仅提供只读诊断。
- `bootstrap.rs` 向宿主注入读取当前偏好的回调。各入口在 `host::notify::deliver` 中通过 `NotificationPreferences::allows` 同时检查总开关和分项。策略尚未安装、运行时已释放或配置锁不可读时跳过弹窗。

---

## 5. 调试排查与真机联调指引

### Linux 系统通知的连接生命周期

Linux 的手机通知、剪贴板与互传提示共用一条进程持有的会话 D-Bus 连接，每条通知仍创建独立 ID。通知发送返回后释放临时句柄，不会关闭发送连接；互传通知的点击及关闭信号按通知 ID 分发，避免其他通知触发错误的打开动作。由于 GNOME Shell 会忽略 `Notify` 请求的 `expire_timeout` 参数且在键鼠空闲超过 1 秒时不会自动隐藏横幅，客户端会在 `Notify` 返回 ID 后按 `Timeout::Milliseconds`（如 3500 ms / 8000 ms）在共享异步运行时上定时调用 `CloseNotification(id)` 自动关闭通知（同时收起横幅、移除通知中心条目并结束未点击的 `wait_for_action` 监听）。Windows 手机通知通过 `tauri-winrt-notification` 直接构造原生 WinRT Toast（`appLogoOverride` 小图标与显式静音），剪贴板与互传等其余 Windows 通知继续沿用 `notify-rust` 后端。

本机 GNOME 46 的 `FdoNotificationDaemonSource._onNameVanished` 会在识别到应用的通知发送者离线时销毁来源。因此，通知方法返回成功不等于用户看到了横幅：若每次发送后立即关闭连接，横幅和通知中心记录仍可能立即消失。该行为已与本机安装的 Shell 代码核对，来源见 [GNOME 46 通知守护实现](https://gitlab.gnome.org/GNOME/gnome-shell/-/blob/gnome-46/js/ui/notificationDaemon.js)。发送格式遵守 [freedesktop 通知规范](https://specifications.freedesktop.org/notification/latest-single/)，不改变系统免打扰或用户通知开关。

投递诊断只记录是否调用展示、系统是否接受或返回错误，不记录标题和正文。收到成功回执仍须用桌面横幅和通知中心作实测确认。

2026-11-10，Ubuntu 24.04 / GNOME 46、REDMI K90 Pro Max / HyperOS 4 联调：原始记录显示每条消息被两次入库。统一接收入口后，用户确认新消息只新增一条历史，连续发送相同文字的新消息仍能收到。补充持久通知连接后，再接收两条新消息，用户确认系统横幅出现且通知中心保留记录；日志与新增历史均未出现重复。验证同时包含 8 项接收去重回归及 2 项通知参数/动作回归；此实测不涵盖 Windows 桌面通知。

同日、同一环境补测来源展示：测试版重新启动并连接手机后，接收新的即时通讯消息。补充标题中的应用名称与 `image-path` 后，用户确认弹窗名称、对应图标与历史新增条数均正常。相关检查共 13 项通过，覆盖接收去重、通知参数及动作、缓存图片与无图标回退；Windows 展示效果尚未实测。

### 5.1 状态查看

「通知流转」视图只展示聚合状态，不是逐设备阶段与应用列表：

- 有设备处于 `ready` 时显示「N 台手机通知流转已就绪」；
- 否则显示首个非 `disconnected` 状态的中文描述（例如「正在与手机协商通知密钥」「等待手机授予通知流转权限」）。

完整逐设备状态可通过 `notify_trans.status` 读取：`{peer_id, phase, attempts, error_code, apps, channel_ready, subscription_delivery}`。通道就绪由实际租约决定；订阅请求自有交付凭据，密钥安装或请求提交不代表手机接受订阅。

典型阶段解读：

- `ready`：已有密钥且真实订阅回调确认至少一个已请求应用；单纯的密钥回调、已保存密钥、任意 JSON-RPC `onResult` 均不能宣布就绪。
- `permission_denied`：手机端正等待用户在系统弹窗中点击「允许流转」（最多重试 20 次 × 3 秒）。
- `switch_off`：手机设置中「跨设备通知流转」总开关处于关闭状态。
- `timed_out`：`ExchangingKey` 阶段 5 次 × 3 秒后仍未拿到密钥。

### 5.2 服务重载与重试

若需强制手机重新协商密钥与订阅：在「设置 → 设备互联」中关闭再开启「跨设备通知流转」，或在托盘菜单退出后重新登录。终止并重建握手不会复用旧密钥。

### 5.3 验证方式

当前仓库只有一个 bin target，没有 `tests/`、`[lib]` 与 `[[test]]`，不存在可运行的
`cargo test --test notification_forwarding`。

```bash
RUST_LOG=info,xiaomi_interconnect::services::notify_trans=debug ./target/release/xiaomi_interconnect
```

1. 在手机上打开「跨设备通知流转」，确认桌面日志出现 `exc_key` → `key_callback` → `ack_key` → `sub`。
2. 手机端允许授权后，观察 `notify_trans.status` 的 `phase` 变为 `ready`。
3. 给手机发一条短信/微信，确认桌面弹出通知且历史列表新增条目，图标为应用真实图标或首字占位。
