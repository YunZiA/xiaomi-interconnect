//! macOS 剪贴板变更监听适配（基于 `NSPasteboard::generalPasteboard().changeCount()` 轻量轮询）。
//!
//! 仅在 `changeCount()` 变化时先嗅探 `pasteboard.types()`，按 UTI/旧版类型分类后构造
//! `SelectionHint` 并通知上层；仅当存在文件类型时读取 `NSURL` 本地文件列表，绝不盲拉大图。

use super::{ClipboardWatchSignal, SelectionHint};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::ClassType;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardReadingOptionKey, NSPasteboardURLReadingFileURLsOnlyKey,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSURL};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// `NSPasteboard::changeCount()` 轮询间隔（仅一次轻量的本地内存整数读取）。
const PASTEBOARD_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// 启动 macOS 剪贴板后台监听线程。
pub(super) fn spawn_platform_clipboard_watcher(signal: Arc<ClipboardWatchSignal>) {
    let signal_for_thread = Arc::clone(&signal);
    let spawn_result = std::thread::Builder::new()
        .name("macos-clipboard-watcher".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            run_macos_pasteboard_watcher(&signal_for_thread);
        });
    if let Err(err) = spawn_result {
        tracing::warn!(?err, "无法启动 macOS 剪贴板监听线程，退回定时轮询");
        signal.watcher_active.store(false, Ordering::Release);
    }
}

fn run_macos_pasteboard_watcher(signal: &Arc<ClipboardWatchSignal>) {
    let mut last_change_count = autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount());
    signal.watcher_active.store(true, Ordering::Release);
    tracing::info!(
        initial_change_count = last_change_count,
        "Clipboard watcher attached to macOS NSPasteboard (changeCount + UTI sniff)"
    );

    loop {
        std::thread::sleep(PASTEBOARD_POLL_INTERVAL);
        let changed_hint = autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let count = pb.changeCount();
            if count == last_change_count {
                return None;
            }
            last_change_count = count;

            let type_names = collect_pasteboard_types(&pb);
            let mut hint = classify_pasteboard_types(type_names.iter().map(String::as_str));
            if hint.has_files {
                let files = read_pasteboard_local_files(&pb);
                if files.is_empty() {
                    hint.has_files = false;
                } else {
                    hint.files = files;
                }
            }
            Some(hint)
        });

        if let Some(hint) = changed_hint {
            signal.notify_change(hint);
        }
    }
}

/// 读取当前剪贴板声明的类型标识符列表，不触发实际内容渲染。
fn collect_pasteboard_types(pb: &NSPasteboard) -> Vec<String> {
    let Some(types) = pb.types() else {
        return Vec::new();
    };
    let count = types.count();
    let mut names = Vec::with_capacity(count);
    for idx in 0..count {
        let item = types.objectAtIndex(idx);
        names.push(item.to_string());
    }
    names
}

/// 读取剪贴板中的 `NSURL` 文件列表，仅保留本机已存在的常规文件。
fn read_pasteboard_local_files(pb: &NSPasteboard) -> Vec<PathBuf> {
    let classes = NSArray::from_slice(&[NSURL::class()]);
    let yes = NSNumber::new_bool(true);
    // SAFETY: `NSPasteboardURLReadingFileURLsOnlyKey` 为 AppKit 静态全局常量。
    let key: &NSPasteboardReadingOptionKey = unsafe { NSPasteboardURLReadingFileURLsOnlyKey };
    let options = NSDictionary::from_slices(&[key], &[&*yes as &AnyObject]);
    // SAFETY: `classes` 为 `[NSURL class]`，`options` 符合 `NSPasteboardReadingOptionKey -> NSNumber` 契约。
    let Some(objects) = (unsafe { pb.readObjectsForClasses_options(&classes, Some(&options)) })
    else {
        return Vec::new();
    };
    let count = objects.count();
    let mut files = Vec::new();
    for idx in 0..count {
        let obj = objects.objectAtIndex(idx);
        if let Ok(url) = obj.downcast::<NSURL>() {
            if url.isFileURL() {
                if let Some(path_ns) = url.path() {
                    let path = PathBuf::from(path_ns.to_string());
                    if path.is_file() {
                        files.push(path);
                    }
                }
            }
        }
    }
    files
}

/// 将 `NSPasteboard` 声明的 UTI / 历史剪贴板类型分类为 `SelectionHint`。
pub(super) fn classify_pasteboard_types<'a>(
    types: impl IntoIterator<Item = &'a str>,
) -> SelectionHint {
    let mut has_files = false;
    let mut has_image = false;
    let mut has_text = false;
    let mut any_type = false;

    for raw in types {
        any_type = true;
        let kind = raw.trim();
        let lower = kind.to_ascii_lowercase();
        if lower == "public.file-url" || kind == "NSFilenamesPboardType" {
            has_files = true;
        } else if matches!(
            lower.as_str(),
            "public.png"
                | "public.tiff"
                | "public.jpeg"
                | "public.heic"
                | "public.webp"
                | "com.compuserve.gif"
                | "next tiff v4.0 pasteboard type"
        ) {
            has_image = true;
        } else if matches!(
            lower.as_str(),
            "public.utf8-plain-text"
                | "public.utf16-plain-text"
                | "public.utf16-external-plain-text"
                | "public.plain-text"
        ) || kind == "NSStringPboardType"
        {
            has_text = true;
        }
    }

    if !any_type {
        return SelectionHint::default();
    }

    SelectionHint {
        has_image,
        has_text,
        has_files,
        files: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_pasteboard_types_identifies_files_images_and_text() {
        let file_hint = classify_pasteboard_types(["public.file-url", "public.utf8-plain-text"]);
        assert!(file_hint.has_files);
        assert!(file_hint.has_text);
        assert!(!file_hint.has_image);

        let legacy_file_hint = classify_pasteboard_types(["NSFilenamesPboardType"]);
        assert!(legacy_file_hint.has_files);
        assert!(!legacy_file_hint.has_image);
        assert!(!legacy_file_hint.has_text);

        let image_hint = classify_pasteboard_types(["public.png", "public.tiff"]);
        assert!(image_hint.has_image);
        assert!(!image_hint.has_text);
        assert!(!image_hint.has_files);

        let jpeg_hint = classify_pasteboard_types(["public.jpeg"]);
        assert!(jpeg_hint.has_image);

        let text_hint =
            classify_pasteboard_types(["public.utf16-plain-text", "NSStringPboardType"]);
        assert!(text_hint.has_text);
        assert!(!text_hint.has_image);
        assert!(!text_hint.has_files);
    }

    #[test]
    fn classify_pasteboard_types_falls_back_to_default_on_empty_list() {
        let empty = classify_pasteboard_types(std::iter::empty::<&str>());
        assert!(empty.has_text);
        assert!(empty.has_image);
        assert!(empty.has_files);
    }
}
