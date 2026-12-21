pub mod confirm_window;
pub mod send_window;

use std::fs;
use std::path::PathBuf;

use gpui::{App, KeyBinding, actions};

use crate::gpui_app::backend::MiShareTransferView;
use crate::gpui_app::workspace::sidebar_icon_path;

pub use self::confirm_window::{ConfirmPhase, MiShareConfirmWindow};
pub use self::send_window::{DeviceSendPhase, MiShareSendWindow};

actions!(mishare_send_window, [CloseMiShareWindow]);

pub fn bind_mishare_window_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", CloseMiShareWindow, None),
        KeyBinding::new("ctrl-q", CloseMiShareWindow, None),
        KeyBinding::new("ctrl-w", CloseMiShareWindow, None),
    ]);
}

pub(super) fn file_type_icon_path(files: &[PathBuf]) -> PathBuf {
    let ext = files
        .first()
        .and_then(|p| p.extension())
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !ext.is_empty() {
        let direct = crate::gpui_app::workspace::file_type_icon_path(&format!("{ext}.png"));
        if direct.is_file() {
            return direct;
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
    let candidate = crate::gpui_app::workspace::file_type_icon_path(mapped);
    if candidate.is_file() {
        return candidate;
    }
    sidebar_icon_path("file_type_doc.png")
}

pub(super) fn wrap_filename_lines(name: &str) -> Vec<String> {
    let total_chars = name.chars().count();
    if total_chars <= 13 {
        return vec![name.to_string()];
    }
    let chars: Vec<char> = name.chars().collect();
    let target = (total_chars / 2).clamp(8, 13);
    let mut split_idx = target;
    for offset in 0..=4 {
        for candidate in [target.saturating_add(offset), target.saturating_sub(offset)] {
            if candidate > 4
                && candidate < total_chars - 3
                && matches!(chars[candidate - 1], '_' | '-' | ' ' | '.')
            {
                split_idx = candidate;
                break;
            }
        }
        if split_idx != target {
            break;
        }
    }
    let line1: String = chars[..split_idx].iter().collect();
    let rest: Vec<char> = chars[split_idx..].to_vec();
    let line2 = if rest.len() > 16 {
        let prefix: String = rest[..8].iter().collect();
        let suffix: String = rest[rest.len() - 6..].iter().collect();
        format!("{prefix}…{suffix}")
    } else {
        rest.into_iter().collect()
    };
    vec![line1, line2]
}

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}

pub(super) fn summarize_files(files: &[PathBuf]) -> (String, String) {
    let first_name = files
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "未命名文件".to_string());

    let display_name = if files.len() > 1 {
        format!("{first_name} 等 {} 个文件", files.len())
    } else {
        first_name
    };

    let total_bytes: u64 = files
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();

    (display_name, MiShareTransferView::format_bytes(total_bytes))
}
