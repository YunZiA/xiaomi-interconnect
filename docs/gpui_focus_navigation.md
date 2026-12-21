# GPUI 表单焦点与 Tab 导航

> 适用范围：主工作窗口（`workspace/window.rs` 根节点、`LoginView` 登录表单及 `ControlCenterModal` 设置弹窗）及 MiShare 接收确认窗（`views/mishare_window/confirm_window.rs`）。
> 实现位置：`src/gpui_app/components/focus.rs`、`src/gpui_app/components/text_input.rs`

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
| MiShare 确认窗口 | 30 | 已接入（配合 `MiShareConfirm` key context 支持 `Enter` 接受/打开文件、`Esc`/`Ctrl+W` 关闭） |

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
- `focus_scope` 不是焦点陷阱。弹窗要求 Tab 不跑到背后的页面时，需要单独的 `FocusTrap` 设计，不能只依赖 `tab_group`。
- 按钮、复选框、开关目前没有焦点句柄；如果后续要让它们参与 Tab，需要：
  1. 设置 `track_focus` / `tab_stop(true)` / `tab_index(n)`
  2. 添加焦点视觉态
  3. 为 `Enter` / `Space` 绑定与点击等价的动作

---

## 5. 验证清单

1. 鼠标点击输入框，焦点边框出现。
2. `Tab` 依次切换输入框，末尾回绕。
3. `Shift+Tab` 反向切换。
4. 登录阶段切换后，隐藏的输入框不再被 Tab 命中。
5. `cargo check` 与 `cargo build --release --bin xiaomi_interconnect` 通过。
