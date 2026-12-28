# GPUI 表单焦点与 Tab 导航

> 适用范围：主工作窗口（`workspace/window.rs` 根节点、`LoginView` 登录表单、`ControlCenterModal` 设置弹窗、各类模态对话框）及 MiShare 接收确认窗（`views/mishare_window/confirm_window.rs`）。
> 实现位置：`src/gpui_app/components/focus.rs`、`src/gpui_app/components/modal.rs`、`src/gpui_app/components/text_input.rs`

---

## 1. 设计目标

让表单子树支持标准的键盘导航：

- `Tab`：焦点移动到下一个输入控件
- `Shift+Tab`：焦点移动到上一个输入控件
- 到达末尾后自动回绕到第一个
- 控件被隐藏/移除后自动退出 Tab 顺序
- 不重新实现 GPUI 的焦点系统

---

## 2. 工作机制

GPUI 为每个窗口维护 `TabStopMap`，并在每一帧根据实际渲染出的控件重建。

一个控件要能被 `Tab` 命中，必须同时满足：

1. 实现焦点：有 `FocusHandle`
2. 标记为 tab stop：`tab_stop(true)`
3. 分配序号：`tab_index(n)`
4. 处于一个已处理 Tab 动作的 `FocusScope` 子树中

`TextInput` 默认只做第 1 步；`with_tab_index(n)` 会补上第 2、3 步。

---

## 3. 使用方式

### 3.1 应用启动时绑定按键

`src/gpui_app/mod.rs` 中调用一次：

```rust
text_input::bind_text_input_keys(cx);
components::focus::bind_keys(cx);
workspace::bind_workspace_keys(cx);
```

绑定只在 `FocusScope` 上下文中生效，不会把未来代码编辑器里的 Tab 吞掉：

```rust
KeyBinding::new("tab", FocusNext, Some("FocusScope")),
KeyBinding::new("shift-tab", FocusPrev, Some("FocusScope")),
```

`bind_keys` 是应用级注册，一次调用即对所有窗口生效；能否真正用 Tab 导航取决于该窗口的渲染树里
是否存在 `FocusScope` 子树。

### 3.2 将容器标记为 FocusScope

给任意 `Stateful<Div>` 加上 scope：

```rust
use crate::gpui_app::components::FocusScopeExt;

div()
    .id("login-root")
    .focus_scope(10, cx)
    .child(/* 表单内容 */)
```

`focus_scope` 会完成：

- 设置 `FocusScope` key context
- 创建局部 Tab 分组
- 让容器本身不进入 Tab 顺序
- 处理 `Tab` / `Shift+Tab`
- 切换焦点后调用 `cx.notify()`，保证焦点边框等条件样式立即刷新

`group_index` 必须在同一窗口内稳定且唯一。同一个窗口同时渲染多个 scope 时，应使用不同数值。当前已接入的编号：

| 区域 | group_index | 状态 |
| :--- | ---: | :--- |
| 主工作台根节点 | 0 | 已接入 |
| 登录表单（LoginView） | 10 | 已接入 |
| 设置弹窗（ControlCenterModal） | 20 | 已接入；本机名称输入框使用局部 tab_index(4) |
| MiShare 接收窗口 | 30 | 初始焦点在窗口上，`Enter` 接受或打开文件。`Tab` 按从左到右的顺序选择底部按钮，`Shift+Tab` 反向选择。`Enter` 或空格执行选中操作，`Esc` 或 `Ctrl+W`（macOS 为 `Cmd+W`）关闭窗口。 |
| 云服务可信设备验证弹窗（CloudAuth） | 40 | 已接入 `focus_trap_scope` + `ui_modal_dialog`；6 位验证码输入框自动获焦并支持回车直接校验 |
| 云相册回收站永久删除确认弹窗（GalleryPurge） | 50 | 已接入 `ui_confirm_dialog`（内置 `focus_trap_scope` + `ui_modal_dialog` + `ui_a11y_inert` 底层隔离） |

### 3.2.1 模态焦点陷阱与底层无障碍隔离（`focus_trap_scope` + `ui_a11y_inert`）

模态弹窗打开时，除了视觉遮罩外，还必须满足两项键盘与无障碍约束：

1. **焦点陷阱（`focus_trap_scope` / `focus_trap_scope_with_context`）**：
   - 在模态容器上调用 `.focus_trap_scope(group_index, &trap_handle, cx)`。
   - 内部自动挂载 `.track_focus(&trap_handle.clone().tab_stop(false))` 并拦截 `FocusNext` / `FocusPrev`（阻止冒泡）。
   - 每次 `Tab` / `Shift+Tab` 步进后若越出 `trap_handle` 子树，会在最多 64 步内回绕回子树内；若子树内无可用子 tab stop，则回退聚焦 `trap_handle`。
2. **底层辅助功能惰性化（`ui_a11y_inert`）与对话框语义（`ui_modal_dialog` / `ui_confirm_dialog`）**：
   - 使用 `ui_a11y_inert(id, modal_open, base_view)` 包裹底层主工作区：`modal_open == false` 时零布局包装透传；`modal_open == true` 时写入 `Role::GenericContainer` 与 `accesskit::Node::set_hidden()`，保留视觉绘制的同时阻止屏幕阅读器穿透浏览底层控件。
   - 模态弹窗外层使用 `ui_modal_dialog(id, label, surface)` 写入 `Role::Dialog`、无障碍名称与 `set_modal()`；外层与内部 `ui_popover_surface` 必须使用不同 `ElementId`，且内部表面不再重复设置 `.role(Role::Dialog)`。
   - 高危二次确认（如回收站永久删除）直接使用单源原语 `ui_confirm_dialog(ConfirmDialogProps { .. }, window, cx, on_cancel, on_confirm)`，自动组合遮罩、`focus_trap_scope`、`ui_modal_dialog` 与可键盘激活的取消/确认按钮。
3. **非文本控件接入焦点（`FocusableControlExt::focusable_control`）**：
   - 对 `Stateful<Div>`（如弹窗按钮）调用 `.focusable_control(&handle, tab_index, focused_ring_color, window, on_activate)`，自动设置 `tab_stop(true)`、`tab_index`、2px 聚焦描边（失焦态预留透明 2px 边框防止文字跳动）以及无修饰键 `Enter` / `Space` 激活。

子控件的 `tab_index` 是相对于该 scope 的局部序号，不需要全局统一编号。

### 3.3 让 TextInput 参与 Tab 顺序

```rust
TextInput::new(cx, "手机号 / 邮箱 / 小米 ID", false)
    .with_tab_index(1)
```

`with_tab_index` 内部等价于：

```rust
self.focus_handle = self
    .focus_handle
    .clone()
    .tab_stop(true)
    .tab_index(index);
```

注意：`FocusHandle::tab_index()` 本身不会自动设置 `tab_stop`，两者必须同时设置。

此外，`TextInput` 还提供两项扩展模式：

- `.with_multiline(true)`：启用多行正文编辑（`Enter` 换行、软折行二维上下光标导航、多行拖拽选区），用于小米云笔记正文编辑器。
- `.with_read_only(true)` / `.set_read_only(bool, cx)`：只读可选中复制模式（允许鼠标拖选、`Ctrl+A`/`Ctrl+C`，拦截一切写入与删除），用于剪贴板记录详情页正文检视与回收站只读笔记预览。

### 3.4 登录页示例

```rust
let account_input = cx.new(|cx| {
    TextInput::new(cx, "手机号 / 邮箱 / 小米 ID", false)
        .with_tab_index(1)
});

let password_input = cx.new(|cx| {
    TextInput::new(cx, "请输入小米账号密码", true)
        .with_tab_index(2)
});

let code_input = cx.new(|cx| {
    TextInput::new(cx, "请输入 6 位验证码", false)
        .with_tab_index(3)
});
```

登录页根节点：

```rust
div()
    .id("compact-login-root")
    .focus_scope(10, cx)
```

实际顺序：

- 初始焦点在窗口根节点，`Tab` → 账号
- 账号 `Tab` → 密码
- 密码 `Tab` → 账号
- `Shift+Tab` 反向
- 验证码阶段只有验证码框参与，`Tab` 停留在验证码框

登录输入框的焦点边框通过 `focus_handle.is_focused(window)` 判断，并由 `focus_scope` 的 `cx.notify()` 驱动刷新。

---

## 4. 约束与注意事项

- 只有**当前帧实际渲染**的控件会进入 Tab 顺序；切换登录阶段后无需手动清理焦点列表。
- 不要把容器设为 tab stop；`FocusScope` 已通过 `tab_stop(false)` 排除容器自身。
- `Tab` 动作必须在 `FocusScope` 子树内触发；如果焦点在 scope 外，应由外层 scope 或窗口根节点处理。
- `focus_scope` 仅建立局部 Tab 分组，不是焦点陷阱；模态弹窗必须使用 `focus_trap_scope`（并配合 `ui_a11y_inert` 与 `ui_modal_dialog`）防止 `Tab` 与屏幕阅读器泄漏到背后的页面。
- 非文本交互控件（按钮、确认项等）如需参与键盘导航，统一通过 `FocusableControlExt::focusable_control` 接入 `tab_stop`、聚焦描边与 `Enter` / `Space` 激活。

---

## 5. 验证清单

1. 鼠标点击输入框，焦点边框出现。
2. `Tab` 依次切换输入框，末尾回绕。
3. `Shift+Tab` 反向切换。
4. 登录阶段切换后，隐藏的输入框不再被 Tab 命中。
5. `cargo check` 与 `cargo build --release --bin xiaomi_interconnect` 通过。
