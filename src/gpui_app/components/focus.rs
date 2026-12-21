//! Reusable Tab / Shift+Tab navigation for form-like subtrees.
//!
//! GPUI keeps a per-window `TabStopMap` that is rebuilt from what was painted
//! in the current frame. This module only supplies the missing glue:
//!
//! * `FocusScope` puts a subtree into the `FocusScope` key context, handles
//!   the Tab actions, and gives its descendants a local tab-index namespace.
//! * Controls opt in with `FocusHandle::tab_stop(true).tab_index(n)`; the
//!   `TextInput::with_tab_index` builder is the first such control.
//!
//! We intentionally do not keep a `Vec<FocusHandle>` here. Doing so would
//! duplicate GPUI's focus map and go stale whenever a stage hides an input.

use gpui::{actions, prelude::*, App, Context, Div, KeyBinding, Stateful, Window};

actions!(focus_navigation, [FocusNext, FocusPrev]);

/// Installs the key bindings once at application startup.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, Some("FocusScope")),
        KeyBinding::new("shift-tab", FocusPrev, Some("FocusScope")),
    ]);
}

/// Adds keyboard focus navigation to an existing stateful container.
///
/// The `group_index` must be stable and unique among the focus scopes that can
/// be painted in the same window at the same time. Descendant tab indices are
/// local to the group, so forms do not have to coordinate a global numbering.
pub trait FocusScopeExt: Sized {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self;
}

impl FocusScopeExt for Stateful<Div> {
    fn focus_scope<T: 'static>(self, group_index: isize, cx: &mut Context<T>) -> Self {
        // Notify the owning view after moving focus so conditional focus
        // styling (for example the login field border) is re-rendered. GPUI
        // repaints on focus changes, but it does not re-run `render`.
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

        self.key_context("FocusScope")
            .tab_index(group_index)
            .tab_group()
            .tab_stop(false)
            .on_action(next)
            .on_action(prev)
    }
}
