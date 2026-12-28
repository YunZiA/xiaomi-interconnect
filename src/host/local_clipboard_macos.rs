//! macOS 剪贴板变更监听适配（基于 `NSPasteboard::generalPasteboard().changeCount()` 轻量轮询）。
//!
//! 仅在 `changeCount()` 变化时先嗅探 `pasteboard.types()`，按 UTI/旧版类型分类后构造
//! `SelectionHint` 并通知上层；仅当存在文件类型时读取 `NSURL` 本地文件列表，绝不盲拉大图。

use super::{ClipboardWatchSignal, SelectionHint};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::ClassType;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardReadingOptionKey, NSPasteboardTypePNG,
    NSPasteboardURLReadingFileURLsOnlyKey,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSURL};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// `NSPasteboard::changeCount()` 轮询间隔（仅一次轻量的本地内存整数读取）。
const PASTEBOARD_POLL_INTERVAL: Duration = Duration::from_millis(150);
const MAX_FAST_PNG_BYTES: usize = 64 * 1024 * 1024;

/// macOS `public.png` 原始字节直通探测结果。
///
/// 区分“未声明原生 PNG（可回退 `arboard::get_image()`）”与“已声明原生 PNG 但尺寸/体量非法（必须直接拒绝，
/// 防止回退 `arboard::get_image()` 时由 AppKit 展开成超大未压缩 TIFF 触发 OOM）”。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FastPngProbe {
    NoNativePng,
    Accepted(Vec<u8>),
    Rejected,
}

/// 仅解析 PNG 24 字节 IHDR 头部校验像素尺寸与解码后 RGBA 字节上限（`<= 64 MiB`），不触发像素解码。
pub(super) fn validate_fast_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.is_empty() || bytes.len() > MAX_FAST_PNG_BYTES {
        return None;
    }
    let (width, height) =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png)
            .into_dimensions()
            .ok()?;
    let rgba_len = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(4))?;
    if width == 0 || height == 0 || rgba_len == 0 || rgba_len > MAX_FAST_PNG_BYTES {
        return None;
    }
    Some((width, height))
}

/// 读取当前 macOS 通用剪贴板的 `changeCount()`（O(1) 无内容解码）。
pub(super) fn current_pasteboard_change_count() -> isize {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount())
}

/// 当 `NSPasteboard` 原生声明 `public.png` 时直接读取原始 PNG 字节并仅校验 24 字节 IHDR 尺寸，
/// 彻底绕过 `arboard::get_image()` 请求 `NSPasteboardTypeTIFF` 导致的 45~60 MiB 未压缩 TIFF 合成。
pub(super) fn read_pasteboard_png_fast() -> FastPngProbe {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        let types = collect_pasteboard_types(&pb);
        let has_native_png = types
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case("public.png"));
        if !has_native_png {
            return FastPngProbe::NoNativePng;
        }
        // SAFETY: `NSPasteboardTypePNG` 为 AppKit 静态常量。
        let png_type = unsafe { NSPasteboardTypePNG };
        let Some(data) = pb.dataForType(png_type) else {
            return FastPngProbe::Rejected;
        };
        let len = data.len();
        if len == 0 || len > MAX_FAST_PNG_BYTES {
            return FastPngProbe::Rejected;
        }
        let bytes = data.to_vec();
        if validate_fast_png_dimensions(&bytes).is_none() {
            return FastPngProbe::Rejected;
        }
        FastPngProbe::Accepted(bytes)
    })
}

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

    fn synthetic_png_header(width: u32, height: u32) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc: u32 = 0xffff_ffff;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            !crc
        }
        fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(chunk_type);
            out.extend_from_slice(data);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }
        let mut out = Vec::with_capacity(69);
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(&mut out, b"IDAT", &[]);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn validate_fast_png_dimensions_rejects_decompression_bomb_and_accepts_normal_png() {
        // 20000 × 20000 的 PNG 解码后 RGBA 约 1.6 GiB，即使压缩体积极小也必须拒绝。
        let bomb = synthetic_png_header(20_000, 20_000);
        assert_eq!(
            image::ImageReader::with_format(std::io::Cursor::new(&bomb), image::ImageFormat::Png)
                .into_dimensions()
                .unwrap(),
            (20_000, 20_000),
            "测试样本须能被 PNG 头部解析器正常识别出超大尺寸"
        );
        assert!(validate_fast_png_dimensions(&bomb).is_none());

        // 零尺寸非法。
        let zero = synthetic_png_header(0, 100);
        assert!(validate_fast_png_dimensions(&zero).is_none());

        // 正常 320 × 200 与 4K（3840 × 2160，RGBA 约 31.6 MiB <= 64 MiB）均应放行。
        assert_eq!(
            validate_fast_png_dimensions(&synthetic_png_header(320, 200)),
            Some((320, 200))
        );
        assert_eq!(
            validate_fast_png_dimensions(&synthetic_png_header(3840, 2160)),
            Some((3840, 2160))
        );
    }
}
