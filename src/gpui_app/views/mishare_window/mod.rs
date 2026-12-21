pub mod confirm_window;

pub use self::confirm_window::MiShareConfirmWindow;

use std::path::PathBuf;

use gpui::{App, KeyBinding, SharedString, actions};

use crate::gpui_app::assets::resolve_file_name_icon;


actions!(mishare_send_window, [CloseMiShareWindow, AcceptOrOpenMiShare]);

pub fn bind_mishare_window_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseMiShareWindow, Some("MiShareConfirm")),
        KeyBinding::new("ctrl-q", CloseMiShareWindow, Some("MiShareConfirm")),
        KeyBinding::new("ctrl-w", CloseMiShareWindow, Some("MiShareConfirm")),
        KeyBinding::new("enter", AcceptOrOpenMiShare, Some("MiShareConfirm")),
    ]);
}

pub(super) fn file_type_icon_path(files: &[PathBuf]) -> SharedString {
    files
        .first()
        .and_then(|p| p.to_str())
        .map(resolve_file_name_icon)
        .unwrap_or_else(|| resolve_file_name_icon(""))
}

