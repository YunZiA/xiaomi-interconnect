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

### 规范 1：主视图路由与模态浮层严格正交

- **底座视图 (Base View)** 由显示优先级决定：`self.subpage`（`DeviceDetail` / `ItemDetail` / `Login`）
  优先渲染；没有子页面时才按 `self.effective_view_mode()` 渲染业务视图。
- **模态弹窗 (Modal Overlay)** 属于浮动层，渲染于主视图之上（`absolute().inset_0()`），
  遮罩色为 `rgba(0x00000038)`（约 22% 不透明度）。
- 当模态弹窗处于激活状态（`view_mode == MainViewMode::Settings`）时，底座区域必须通过
  `resolve_effective_view_mode(view_mode, sidebar_nav)` 把 `Settings` 解析回
  `sidebar_nav.main_view_mode()`，严禁用模态态覆盖底座内容。
- 设备状态诊断不是独立视图：它是设置弹窗内的 `ControlTab::Diagnostics`（诊断）标签页，
  只读展示本机两块无线电的能力与运行时状态（数据来自 `service.snapshot` 的 `ble` / `ble_adapter_info`
  与 `p2p`）。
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
    A[Window Root] --> B[Sidebar Pane]
    A --> C[Main Pane Header Bar]
    A --> D[Main Pane Body: active_body]
    A --> E[Modal Overlay: render_control_center_overlay]

    B -.->|sidebar_nav| F[选中的导航项: Notifications]
    C -.->|sidebar_nav.label| G[页面标题: 通知流转]
    D -.->|effective_view_mode| H[底座视图: render_notifications_view]
    E -.->|when control_open| I[居中弹窗卡片 + rgba(0x00000038) 遮罩]
```

### 规范 2：严禁非穷举视图通配符

- 视图分发匹配时，必须显式列出所有业务模式分支（`Clipboard`、`MiShare`、`FindDevice`、`Notifications`、`RemoteFiles`、`CloudNotes`、`CloudTodos`、`CloudGallery`、`CloudFind`），避免使用带有隐藏业务假设的通用 `_` 回退。
- 确保新增视图模式时，Rust 编译器能强制提醒开发者补齐各处的分发逻辑。

### 规范 3：模态弹窗生命周期保留导航栈

- 呼出非全屏二级模态弹窗（如设置/关于）时，**禁止**无故清空内联子页面状态（`self.subpage = None`）。
- 弹窗的渲染守卫应精确识别替代弹窗的全屏流程：

  ```rust
  // 正确：排除真正顶替弹窗的登录全屏子视图，保留其他子页面在弹窗下方可见
  control_open && !matches!(self.subpage, Some(InlineSubpage::Login))
  ```

- 弹窗关闭后，用户应当完整回到呼出弹窗前的具体上下文（包括设备详情等二级子页面）。

### 规范 4：严格的 LIFO 键盘退栈顺序

桌面全局快捷键（特别是 `Escape` 对应的 `CancelOrBack`）必须严格遵循视觉 Z 轴从上到下的 LIFO 退栈原则：

1. **顶层瞬态流程**：`self.subpage == Some(InlineSubpage::Login)` 时，优先退出登录流程并回退到原弹窗；
2. **二级模态弹窗**：`self.view_mode == MainViewMode::Settings` 时，若内部下拉菜单（`theme_dropdown_open` / `ttl_dropdown_open`）打开则优先收起下拉菜单，否则调用 `close_control_modal(cx)`（只把 `view_mode` 复位为 `sidebar_nav.main_view_mode()`，**不**移动焦点）；
3. **全屏灯箱与局部浮层菜单**：依次关闭灯箱信息弹窗（`lightbox_info_open`）、相册大图灯箱（`lightbox_media_id`）及顶部分类/设备切换浮层菜单（`note_scope_menu_open` / `gallery_scope_menu_open` / `remote_file_device_menu_open`）；
4. **主视图子页面**：`self.subpage.is_some()` 时，返回主视图列表；
5. **待确认危险操作与页面级交互态**：清除二次确认令牌（`confirm_token`），并在当前激活页面的搜索框非空或展开时清空搜索并让窗口根节点重新获得焦点。

全局快捷键分发同样遵循当前激活视图上下文：

- `Ctrl+F`：按当前视图聚焦对应搜索框（剪贴板搜索、通知检索、云笔记搜索、云待办搜索）。
- `Ctrl+R`：按当前视图刷新对应数据源（设备发现、剪贴板快照、设备文件目录、云服务同步）。
- `Ctrl+S`：在云笔记页面保存当前编辑中的笔记并清除未保存标记（`note_dirty`）。
- `Ctrl+1` .. `Ctrl+8`：按左侧导航栏顺序直达 8 个一级模块；`Ctrl+9` 直达「云待办」；`Ctrl+,` 切换设置模态窗；`Ctrl+Shift+D` 直达状态与诊断页；`Ctrl+W` 隐藏主窗口至托盘。
- `Left` / `Right`：仅在 `GalleryLightbox` key context 激活（大图灯箱打开）时切换上/下一张媒体，不干扰 `TextInput` 光标移动。

### 规范 6：局部浮层菜单（Popover）的遮挡与点击外部关闭契约

- **浮层遮挡 (`occlude`)**：所有浮动菜单卡片（如笔记/待办的 `note-scope-popover`、相册的 `gallery-scope-popover`、文件管理的 `rf-device-scope-popover`）必须显式声明 `.occlude()` 并拦截左右键 `on_mouse_down` 与 `on_scroll` 冒泡，防止鼠标悬停、滚轮或点击事件穿透到底层列表、搜索框或按钮。
- **全窗口透明遮罩拦截**：浮层菜单展开期间，主视图根节点（通过 `deferred` 延后绘制的 `*-scope-backdrop`）与左侧导航栏（`sidebar-scope-backdrop`）必须挂载 `.occlude().absolute().inset_0()` 透明遮罩层；点击任意外部区域时拦截该次点击事件（`cx.stop_propagation()`）并立即关闭浮层菜单，避免误触底层控件。

### 规范 5：界面文案与视觉极简原则（No Redundant Copy）

- **禁止堆砌无操作价值的描述性文案**：主视图卡片（如「设备互联」列表）严禁拼接冗余的功能罗列文本（如 `"跨端剪贴板 · 小米互传 · 通知流转 · 响铃查找"`）或底层网络参数（如 IP 地址、SSID、内部机型代号）。
- **单行紧凑与高频直达**：列表卡片保持单行紧凑布局，左侧仅展示设备缩略图、设备名称与核心状态徽章（通道类型、屏幕点亮状态），右侧直接并列高频动作按钮（`镜像投屏`、`发送文件`、`响铃查找`、`详情`），将低频技术信息全部下沉至二级详情页或诊断页。
---

## 3. 回归测试约束

`src/gpui_app/workspace.rs` 的 `#[cfg(test)]` 模块已实现以下三条路由不变量单元测试：

1. `test_sidebar_nav_item_main_view_mode_mapping`：测试每个导航项到基础模式的映射单调一致。
2. `test_resolve_effective_view_mode_in_settings_modal`：验证在 `Settings` 弹窗开启时，所有导航项下的底座页面模式解析均正确。
3. `test_resolve_effective_view_mode_when_not_in_modal`：验证无弹窗状态下视图解析保持原样无回归。
