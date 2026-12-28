//! 面向表单与模态对话框子树的可复用 `Tab` / `Shift+Tab` 键盘焦点导航。
//!
//! GPUI 每帧会基于已绘制元素重建窗口级 `TabStopMap`，本模块仅补充缺少的胶水层：
//! * `FocusScope` 为子树绑定 `FocusScope` 键上下文、响应 Tab 切换动作并建立局部 `tab_index` 命名空间；
//! * `focus_trap_scope` 在模态浮层内捕获 `FocusNext` / `FocusPrev`，防止焦点泄漏到底层页面；
//! * `FocusableControlExt` 为非输入框交互控件补齐 tab stop、聚焦态描边与 `Enter` / `Space` 激活；
//! * 控件通过 `FocusHandle::tab_stop(true).tab_index(n)` 接入（如 `TextInput::with_tab_index`）。
//!
//! 刻意不在本模块额外维护 `Vec<FocusHandle>`，避免与 GPUI 焦点表重复并在视图切换隐藏输入框时失效。

use gpui::{
    actions, prelude::*, transparent_black, App, Context, Div, FocusHandle, Hsla, KeyBinding,
    Stateful, Window,
};

actions!(focus_navigation, [FocusNext, FocusPrev]);

/// 模态焦点陷阱在窗口 `TabStopMap` 中步进回绕的最大步数上限，防止无子 tab stop 时死循环。
const MAX_FOCUS_TRAP_STEPS: usize = 64;

/// 在应用启动时注册一次全局焦点导航快捷键。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, Some("FocusScope")),
        KeyBinding::new("shift-tab", FocusPrev, Some("FocusScope")),
    ]);
}

/// 在模态焦点陷阱内推进焦点，确保步进后焦点仍停留在 `trap_handle` 子树内。
fn step_focus_in_trap(
    trap_handle: &FocusHandle,
    forward: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let step = |window: &mut Window, cx: &mut App| {
        if forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
    };

    step(window, cx);
    if trap_handle.contains_focused(window, cx) {
        return;
    }

    let first_outside = window.focused(cx);
    for _ in 0..MAX_FOCUS_TRAP_STEPS {
        step(window, cx);
        if trap_handle.contains_focused(window, cx) {
            return;
        }
        // 已绕窗口焦点表一整圈仍未落回模态子树（说明子树内没有可用的子 tab stop）。
        if window.focused(cx) == first_outside {
            break;
        }
    }

    window.focus(trap_handle, cx);
}

/// 为已有状态容器附加键盘焦点作用域或模态焦点陷阱。
///
/// `group_index` 在同一窗口同时渲染的多个焦点作用域之间必须稳定且唯一；
/// 子元素 `tab_index` 仅在组内有效，各表单无需协调全局编号。
pub trait FocusScopeExt: Sized {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self;
    fn focus_scope_with_context<T: 'static>(
        self,
        group_index: isize,
        context: &str,
        cx: &mut Context<T>,
    ) -> Self;

    /// 模态焦点陷阱：阻止 `Tab` / `Shift+Tab` 冒泡并把焦点约束在 `trap_handle` 子树内。
    fn focus_trap_scope<T: 'static>(
        self,
        group_index: isize,
        trap_handle: &FocusHandle,
        cx: &mut Context<T>,
    ) -> Self;

    /// 带附加键上下文的模态焦点陷阱。
    fn focus_trap_scope_with_context<T: 'static>(
        self,
        group_index: isize,
        context: &str,
        trap_handle: &FocusHandle,
        cx: &mut Context<T>,
    ) -> Self;
}

impl FocusScopeExt for Stateful<Div> {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self {
        self.focus_scope_with_context(group_index, "", cx)
    }

    fn focus_scope_with_context<T: 'static>(
        self,
        group_index: isize,
        context: &str,
        cx: &mut Context<T>,
    ) -> Self {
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

    fn focus_trap_scope<T: 'static>(
        self,
        group_index: isize,
        trap_handle: &FocusHandle,
        cx: &mut Context<T>,
    ) -> Self {
        self.focus_trap_scope_with_context(group_index, "", trap_handle, cx)
    }

    fn focus_trap_scope_with_context<T: 'static>(
        self,
        group_index: isize,
        context: &str,
        trap_handle: &FocusHandle,
        cx: &mut Context<T>,
    ) -> Self {
        let next_handle = trap_handle.clone();
        let prev_handle = trap_handle.clone();
        let next = cx.listener(
            move |_: &mut T, _: &FocusNext, window: &mut Window, cx: &mut Context<T>| {
                cx.stop_propagation();
                step_focus_in_trap(&next_handle, true, window, cx);
                cx.notify();
            },
        );
        let prev = cx.listener(
            move |_: &mut T, _: &FocusPrev, window: &mut Window, cx: &mut Context<T>| {
                cx.stop_propagation();
                step_focus_in_trap(&prev_handle, false, window, cx);
                cx.notify();
            },
        );

        let container_handle = trap_handle.clone().tab_stop(false);
        self.track_focus(&container_handle)
            .key_context(format!("FocusScope {context}").as_str())
            .tab_index(group_index)
            .tab_group()
            .tab_stop(false)
            .on_action(next)
            .on_action(prev)
    }
}

/// 为按钮等非文本交互控件接入键盘焦点导航、聚焦描边与 `Enter` / `Space` 激活。
pub trait FocusableControlExt: Sized {
    fn focusable_control(
        self,
        handle: &FocusHandle,
        tab_index: isize,
        focused_ring_color: Hsla,
        window: &Window,
        on_activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self;
}

impl FocusableControlExt for Stateful<Div> {
    fn focusable_control(
        self,
        handle: &FocusHandle,
        tab_index: isize,
        focused_ring_color: Hsla,
        window: &Window,
        on_activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        let tracked = handle.clone().tab_stop(true).tab_index(tab_index);
        let focused = handle.is_focused(window);
        // 固定预留 2px 边框宽度，避免控件在失焦与聚焦态切换时产生文字跳动。
        self.track_focus(&tracked)
            .border_2()
            .border_color(if focused {
                focused_ring_color
            } else {
                transparent_black()
            })
            .on_key_down(move |ev, window, cx| {
                if !ev.keystroke.modifiers.modified()
                    && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                {
                    cx.stop_propagation();
                    on_activate(window, cx);
                }
            })
    }
}
