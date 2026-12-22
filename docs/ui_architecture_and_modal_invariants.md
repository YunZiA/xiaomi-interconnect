# GPUI 桌面端 UI 架构与模态弹窗设计规范

> 文档状态：现行规范
> 适用范围：`src/gpui_app/` (主工作台 `workspace.rs`、视图模块 `views/`、组件库 `components/`)
> 核心目标：保证桌面端界面多层级状态机、导航栈、模态弹窗与键盘交互的一致性与健壮性。
> 相关文档：[《GPUI 表单焦点与 Tab 导航》](gpui_focus_navigation.md)

---

## 1. 背景与问题复盘

### 1.1 缺陷现象

在小米互联桌面客户端处于「通知流转」、「小米互传」或「设备互联」页面时，点击左下角账号信息呼出设置模态弹窗，弹窗半透明遮罩下的底座页面被错误固定为「剪贴板」页面，与左侧高亮选中的导航项及顶部标题严重不一致。

### 1.2 根因定位与反模式剖析

该缺陷由以下四项 UI 状态建模反模式叠加导致：

1. **状态耦合与正交性破坏**：
   `MainViewMode` 枚举混入了本属于浮层模态态的 `Settings`。当用户呼出设置时，`self.view_mode` 被直接覆盖为 `MainViewMode::Settings`，导致底层原有的业务路由信息被遮蔽。
2. **通配符兜底滥用（Wildcard Fallback Bug）**：
   在渲染底座主视图容器 `active_body` 时使用了模式匹配通配符：

   ```rust
   // 反模式：通配符掩盖了状态未处理问题
   match self.effective_view_mode() {
       MainViewMode::MiShare => self.render_mishare_view(...),
       MainViewMode::FindDevice => self.render_find_device_view(...),
       MainViewMode::Notifications => self.render_notifications_view(...),
       MainViewMode::Clipboard | _ => self.render_clipboard_view(...), // 命中通配符，强制渲染剪贴板
   }
   ```

   当有效视图模式为 `Settings` 时，没有命中任何具体分支，直接落入 `_` 分支强制渲染剪贴板页面。
3. **破坏性状态擦除（Destructive Navigation Reset）**：
   呼出设置弹窗时执行了 `this.subpage = None`，导致用户原本处于的子页面上下文（如设备详情 `DeviceDetail` 或记录详情 `ItemDetail`）被强行重置。
4. **交互退栈失序（LIFO Priority Inversion）**：
   Esc 键（`CancelOrBack`）优先检查了 `if self.subpage.is_some()`，导致在弹窗开启且存在子页面时，按 Esc 键关闭了底座子页面而模态弹窗依然停留在屏幕上。

---

## 2. UI 状态与弹窗架构规范 (Invariants)

### 分层与所有权

- `workspace.rs` 只持有路由、页面 Entity 句柄和全局焦点；`workspace/route.rs`、`shortcuts.rs`、`window.rs` 分别描述路由、键盘分发与窗口绘制。
- `store/RuntimeStore` 组合各业务的展示状态。每个 `DomainStore` 独立订阅、合并更新并管理命令租约。页面通过 `observe_domains` 声明依赖，常规刷新仅查询对应业务，详见[应用接口与业务订阅](modules/12_application_api.md)。
- `CloudStore` 管理按账号隔离的云快照、会话校验与全量同步。`FeedbackBus` 负责提示、按 Entity 区分的忙碌状态以及登录和服务设置的恢复请求。
- 九个业务页面、登录与设置分别实现 `Render`；输入框、选择、编辑基准、加载状态和二次确认器均由所属页面私有持有。页面通过 `PageEvent` 请求跨页操作，不访问其他页面字段；数据读写通过 Store。
- `WorkspacePage` 提供进入/离开、Esc、浮层关闭、搜索和刷新钩子。离开钩子不阻塞导航；本地页面变更只通知所属 Entity，工作台仅在路由、共享快照、反馈或侧栏遮罩状态变化时重绘。页面在自身绘制时获取窗口尺寸、缩放率和主题。

### 规范 1：主视图路由与模态浮层严格正交

- **底座视图 (Base View)** 由 `WorkspaceRoute::page()` 决定：一级导航 `nav` 与内联详情标记 `detail` 正交，设备/记录详情数据由对应页面 Entity 持有。
- **模态弹窗 (Modal Overlay)** 属于浮动层，渲染于主视图之上（`absolute().inset_0()`），遮罩色为 `rgba(0x00000038)`（约 22% 不透明度）。
- `control_open` 与 `login_open` 是独立于底座的路由标记，设置不改写 `nav` 或 `detail`；登录暂时取代主内容且隐藏设置覆盖层，不擦除其下方的路由。
- 设备状态诊断不是独立视图：它是设置弹窗内的 `ControlTab::Diagnostics`（诊断）标签页，
  只读展示本机两块无线电的能力与运行时状态（数据来自 `service.snapshot` 的 `ble` / `ble_adapter_info`
  与 `p2p`）。设置弹窗包含 `Account`、`General`（含系统桌面通知与托盘闪烁开关）、`Interconnect`、`Diagnostics`、`About` 五个分页。
- 诊断页按**无线电**分组，不按数据来源分组：`蓝牙 (BLE)` 段落依次是「运行状态」「协议能力」
  「已发现的设备」三张卡片；`局域网与 Wi-Fi Direct` 段落是 P2P 一张卡片。禁止把 Wi-Fi 条目
  插在蓝牙卡片中间。
- 复制入口必须成套出现：页面顶部「复制全部」（版本/平台 + 两段），外加每个段落标题右侧的
  「复制」（蓝牙段附已发现设备清单，Wi-Fi 段只含 `p2p.*`）。新增段落要同时加复制按钮，
  不允许只有部分卡片可复制。
- 「协议能力」与 P2P 卡片都带一行说明副标题（能力来源 / 建组角色），便于区分只读含义。
- 蓝牙「运行状态」含一行「长文本拉取」，显示 `WLAN 成功 N 次 / BLE 未返回正文 M 次`
  （`wlan_clipboard_deliveries` / `ble_long_text_refusals`）。

```mermaid
graph TD
    A["主窗口（默认 900×560，最小 820×560）"] --> B["主导航（174px，浅色模式白底）"]
    A --> C["可拖动顶栏（设备互联首页 68px，常规页及右上角窗口控制区 44px）"]
    A --> D[Main Pane Body: active_body]
    A --> E[Modal Overlay: ControlCenterModal]

    B -.->|nav| F[选中的导航项: Notifications]
    C -.->|view_header / subpage_header| G[单层集成工具栏或子页面返回标题]
    D -.->|WorkspaceRoute::page| H[底座视图: NotificationsView]
    E -.->|when control_open| I[居中弹窗卡片 + rgba(0x00000038) 遮罩]
```

### 规范 2：严禁非穷举视图通配符

- 视图及生命周期分发以 `SidebarNavItem` 为准，必须穷举全部九个业务页面（`Clipboard`、`MiShare`、`FindDevice`、`Notifications`、`RemoteFiles`、`CloudNotes`、`CloudTodos`、`CloudGallery`、`CloudFind`），禁止带有隐藏业务假设的通用 `_` 回退。
- 确保新增视图模式时，Rust 编译器能强制提醒开发者补齐各处的分发逻辑。

### 规范 3：模态弹窗生命周期保留导航栈

- 呼出设置弹窗时保持当前 `WorkspaceRoute.detail`，不调用导航或详情关闭接口。
- 设置弹窗渲染守卫为 `control_open && !login_open`。退出登录仅复位 `login_open`；退出设置仅复位 `control_open` 并清理设置内部菜单、确认令牌，不改变底座导航或详情。
- 弹窗关闭后，用户完整回到开启弹窗前的具体上下文。

### 规范 4：严格的 LIFO 键盘退栈顺序

桌面全局快捷键（特别是 `Escape` 对应的 `CancelOrBack`）必须严格遵循视觉 Z 轴从上到下的 LIFO 退栈原则：

1. **二次确认**：只允许当前视觉最上层 Entity 的 `ConfirmGuard` 消耗 Esc；隐藏页面的确认令牌不得劫持退栈。
2. **顶层瞬态流程**：`login_open` 时退出登录并恢复其下方设置或业务页面。
3. **二级模态弹窗**：`control_open` 时由 `ControlCenterModal::handle_escape` 优先收起内部主题或 TTL 下拉菜单，否则关闭设置，不强制移动焦点。
4. **业务页面局部交互**：当前页面的 `handle_escape` 依次处理其灯箱信息、灯箱、局部浮层、新建框及非空搜索框；清空搜索后恢复窗口根焦点。
5. **内联详情**：以上状态都未消耗 Esc 时关闭当前设备/记录详情，回到导航对应列表。

全局快捷键分发同样遵循当前激活视图上下文：

- `Ctrl+F`：由当前页面的 `focus_search` 聚焦搜索框（剪贴板、通知、文件管理、笔记、待办）；设备互联和互传沿用跳转剪贴板的快捷行为，设置或登录中不切换底座。
- `Ctrl+R`：按当前视图刷新对应数据源（设备发现、剪贴板快照、设备文件目录、云服务同步）。
- `Ctrl+S`：在云笔记页面保存当前编辑中的笔记。脏状态通过 `CloudNotesView::is_dirty` 对输入框与编辑基准实时派生，不存在手动维护的标记。
- `Ctrl+1` .. `Ctrl+8`：按左侧导航栏顺序直达 8 个一级模块；`Ctrl+9` 直达「云待办」；`Ctrl+,` 切换设置模态窗；`Ctrl+Shift+D` 直达状态与诊断页；`Ctrl+W` 隐藏主窗口至托盘。
- `Left` / `Right`：仅在 `GalleryLightbox` key context 激活（大图灯箱打开）时切换上/下一张媒体，不干扰 `TextInput` 光标移动。Esc 关闭图片信息面板后，由页面的 `focus_after_escape` 保持灯箱焦点；退出灯箱后才恢复窗口根焦点。

### 规范 6：局部浮层菜单（Popover）的遮挡与点击外部关闭契约

- **浮层遮挡 (`occlude`)**：所有浮动菜单卡片（如笔记/待办的 `note-scope-popover`、相册的 `gallery-scope-popover`、文件管理的 `rf-device-scope-popover`）必须显式声明 `.occlude()` 并拦截左右键 `on_mouse_down` 与 `on_scroll` 冒泡，防止鼠标悬停、滚轮或点击事件穿透到底层列表、搜索框或按钮。
- **全窗口透明遮罩拦截**：浮层菜单展开期间，主视图根节点（通过 `deferred` 延后绘制的 `*-scope-backdrop`）与左侧导航栏（`sidebar-scope-backdrop`）必须挂载 `.occlude().absolute().inset_0()` 透明遮罩层；点击任意外部区域时拦截该次点击事件（`cx.stop_propagation()`）并立即关闭浮层菜单，避免误触底层控件。

### 规范 5：界面文案与视觉极简原则（No Redundant Copy）

- **禁止堆砌无操作价值的描述性文案**：主视图卡片（如「设备互联」列表）严禁拼接冗余的功能罗列文本（如 `"跨端剪贴板 · 小米互传 · 通知流转 · 响铃查找"`）或底层网络参数（如 IP 地址、SSID、内部机型代号）。
- **设备互联首页**每台设备占一张 96px 高的卡片。缩略图等比居中，名称下方用一句话说明当前连接方式。仅在线且屏幕状态已知时，在名称后显示蓝色实心点和「亮屏」或灰色空心点和「息屏」。名称过长时截断名称，保留状态和操作。
- 卡片右侧保留「投屏」「传文件」「响铃」和详情箭头。会话期间提供对应的停止操作。点击卡片进入详情，点击操作按钮只执行对应动作。
---

## 3. 回归测试约束

- `workspace/device_tests.rs` 覆盖默认和最小窗口下的状态位置、长名称截断、离线或未知屏幕状态隐藏，以及传文件与打开详情的点击分发。
- `workspace/route.rs`：九个导航项的穷举映射、设置覆盖下的底座保持、内联详情路由、登录与设置的 LIFO 顺序。
- `workspace.rs`：GPUI Entity 环境下调用实际 CancelOrBack 分发，验证登录退出、设置内部确认、设置退出、详情返回逐层生效；模拟灯箱 Esc 和左右方向键，验证信息退栈后仍可切图。
- `views/micloud/notes/actions.rs`：GPUI 实体内用真实 TextInput 修改与恢复文本，验证脏状态随基准实时变化。
- `store/feedback.rs`：不同确认器互不影响；`store/cloud_store.rs`：全量同步不得覆盖同步开始后的已完成业务写入。

编译与单测不能替代真机验证。涉及手机服务、系统文件选择器、窗口焦点及遮罩交互的手工验证仍需按本规范执行。
