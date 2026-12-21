pub mod confirm_window;

pub use self::confirm_window::MiShareConfirmWindow;

use std::path::PathBuf;

use gpui::{App, KeyBinding, SharedString, actions};

use crate::gpui_app::assets::{file_type_icon, has_file_type_icon, sidebar_icon};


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
    let ext = files
        .first()
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !ext.is_empty() {
        let direct = format!("{ext}.png");
        if has_file_type_icon(&direct) {
            return file_type_icon(&direct);
        }
    }
    let mapped = match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" | "heic" | "ico" | "avif" => {
            "image.png"
        }
        "apk" => "apk.png",
        "zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar" | "deb" | "rpm" | "iso" => {
            "archive.png"
        }
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "m4v" => "video.png",
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "opus" => "audio.png",
        "doc" | "docx" | "rtf" => "word.png",
        "xls" | "xlsx" | "csv" => "excel.png",
        "ppt" | "pptx" => "ppt.png",
        "rdp" | "ini" | "conf" | "cfg" | "toml" | "yaml" | "yml" | "json" => "cfg.png",
        "sh" | "bash" | "zsh" => "sh.png",
        "txt" | "md" | "rs" | "py" | "js" | "ts" => "txt.png",
        _ => "default.png",
    };
    if has_file_type_icon(mapped) {
        return file_type_icon(mapped);
    }
    sidebar_icon("file_type_doc.png")
}

