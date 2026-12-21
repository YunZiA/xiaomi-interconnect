//! 面向表单子树的可复用 `Tab` / `Shift+Tab` 键盘焦点导航。
//!
//! GPUI 每帧会基于已绘制元素重建窗口级 `TabStopMap`，本模块仅补充缺少的胶水层：
//! * `FocusScope` 为子树绑定 `FocusScope` 键上下文、响应 Tab 切换动作并建立局部 `tab_index` 命名空间；
//! * 控件通过 `FocusHandle::tab_stop(true).tab_index(n)` 接入（如 `TextInput::with_tab_index`）。
//!
//! 刻意不在本模块额外维护 `Vec<FocusHandle>`，避免与 GPUI 焦点表重复并在视图切换隐藏输入框时失效。

use gpui::{actions, prelude::*, App, Context, Div, KeyBinding, Stateful, Window};

actions!(focus_navigation, [FocusNext, FocusPrev]);

/// 在应用启动时注册一次全局焦点导航快捷键。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, Some("FocusScope")),
        KeyBinding::new("shift-tab", FocusPrev, Some("FocusScope")),
    ]);
}

/// 为已有状态容器附加键盘焦点作用域。
///
/// `group_index` 在同一窗口同时渲染的多个焦点作用域之间必须稳定且唯一；
/// 子元素 `tab_index` 仅在组内有效，各表单无需协调全局编号。
pub trait FocusScopeExt: Sized {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self;
    fn focus_scope_with_context<T: 'static>(self, group_index: isize, context: &str, cx: &mut Context<T>) -> Self;
}

impl FocusScopeExt for Stateful<Div> {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self {
        self.focus_scope_with_context(group_index, "", cx)
    }

    fn focus_scope_with_context<T: 'static>(self, group_index: isize, context: &str, cx: &mut Context<T>) -> Self {
        // 移动焦点后主动通知所属视图刷新，以便条件焦点样式（如登录框边框）同步重绘；
        // GPUI 虽会在焦点变化时重绘，但不会自动重新执行 `render`。
        let next = cx.listener(
            |_: &mut T, _: &FocusNext, window: &mut Window, cx: &mut Context<T>| {
                window.focus_next(cx);
                cx.notify();
            },
        );
        let prev = cx.listener(
            |_: &mut T, _: &FocusPrev, window: &mut Window, cx: &mut Context<T>| {
                window.focus_prev(cx);
                cx.notify();
            },
        );

        // GPUI 同一元素的 key_context 会互相覆盖，因而必须一次设置完整上下文。
        self.key_context(format!("FocusScope {context}").as_str())
            .tab_index(group_index)
            .tab_group()
            .tab_stop(false)
            .on_action(next)
            .on_action(prev)
    }
}
