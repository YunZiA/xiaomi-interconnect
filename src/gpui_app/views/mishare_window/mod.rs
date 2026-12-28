pub mod confirm_window;

pub use self::confirm_window::MiShareConfirmWindow;

use gpui::{actions, px, size, App, KeyBinding, Pixels, Size};

actions!(
    mishare_send_window,
    [CloseMiShareWindow, AcceptOrOpenMiShare]
);

/// 接收弹窗的默认尺寸与最小尺寸（逻辑像素），各阶段共用同一窗口。
pub(crate) fn window_sizes() -> (Size<Pixels>, Size<Pixels>) {
    (size(px(360.0), px(172.0)), size(px(340.0), px(164.0)))
}

pub fn bind_mishare_window_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseMiShareWindow, Some("MiShareConfirm")),
        crate::gpui_app::platform_key_binding(
            "secondary-q",
            CloseMiShareWindow,
            Some("MiShareConfirm"),
            cx,
        ),
        crate::gpui_app::platform_key_binding(
            "secondary-w",
            CloseMiShareWindow,
            Some("MiShareConfirm"),
            cx,
        ),
        KeyBinding::new("enter", AcceptOrOpenMiShare, Some("MiShareConfirm")),
    ]);
}
