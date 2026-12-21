use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use gpui::{AssetSource, SharedString, Styled, StyledImage, img, px};

use super::backend::{ClipboardItemView, ContentKind, SyncDeviceView};

/// 所有运行时内置图片均在编译期嵌入，路径相对于 `assets/images`，与传给 `img(...)` 的 `AssetSource` 路径一致。
#[derive(rust_embed::Embed)]
#[folder = "assets/images"]
pub(crate) struct EmbeddedImages;

impl AssetSource for EmbeddedImages {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(EmbeddedImages::get(path).map(|file| file.data))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut names = std::collections::BTreeSet::new();
        for entry in EmbeddedImages::iter() {
            if let Some(rest) = entry.as_ref().strip_prefix(&prefix) {
                if let Some(name) = rest.split('/').next() {
                    names.insert(SharedString::from(name.to_owned()));
                }
            }
        }
        Ok(names.into_iter().collect())
    }
}

pub(crate) fn embedded_bytes(path: &str) -> Option<Cow<'static, [u8]>> {
    EmbeddedImages::get(path).map(|file| file.data)
}

pub(crate) fn app_icon() -> SharedString {
    "app_icon.png".into()
}

pub(crate) fn sidebar_icon(filename: &str) -> SharedString {
    format!("sidebar/{filename}").into()
}

pub(crate) fn file_type_icon(filename: &str) -> SharedString {
    format!("file_types/{filename}").into()
}

pub(crate) fn has_file_type_icon(filename: &str) -> bool {
    EmbeddedImages::get(&format!("file_types/{filename}")).is_some()
}

/// 按文件名/路径扩展名解析内嵌文件类型图标；未知扩展名返回 `None`。
pub(crate) fn resolve_file_name_icon_opt(file_name: &str) -> Option<SharedString> {
    static EXT_ICON_CACHE: Mutex<BTreeMap<String, SharedString>> = Mutex::new(BTreeMap::new());

    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext.is_empty() {
        return None;
    }

    {
        let guard = crate::host::lock_policy::reset_cache(&EXT_ICON_CACHE, "文件扩展名图标");
        if let Some(cached) = guard.get(&ext) {
            return Some(cached.clone());
        }
    }

    let direct = format!("{ext}.png");
    let resolved = if has_file_type_icon(&direct) {
        Some(file_type_icon(&direct))
    } else {
        let mapped = match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "svg" | "ico" | "heic"
            | "avif" => Some("image.png"),
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv" | "m4v" => Some("video.png"),
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "opus" => Some("audio.png"),
            "pdf" => Some("pdf.png"),
            "apk" => Some("apk.png"),
            "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "zst" | "deb" | "rpm"
            | "iso" => Some("archive.png"),
            "doc" | "docx" | "rtf" => Some("word.png"),
            "xls" | "xlsx" | "csv" => Some("excel.png"),
            "ppt" | "pptx" => Some("ppt.png"),
            "rdp" | "ini" | "conf" | "cfg" | "toml" | "yaml" | "yml" | "json" => {
                Some("cfg.png")
            }
            "sh" | "bash" | "zsh" => Some("sh.png"),
            "txt" | "md" | "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "java" | "go" => {
                Some("txt.png")
            }
            _ => None,
        };
        mapped.map(file_type_icon)
    };

    if let Some(path) = resolved.as_ref() {
        crate::host::lock_policy::reset_cache(&EXT_ICON_CACHE, "文件扩展名图标")
            .insert(ext, path.clone());
    }
    resolved
}

/// 按文件名/路径解析内嵌文件类型图标（未知扩展名回退为 `default.png`）。
pub(crate) fn resolve_file_name_icon(file_name: &str) -> SharedString {
    resolve_file_name_icon_opt(file_name).unwrap_or_else(|| file_type_icon("default.png"))
}

pub(crate) fn resolve_clipboard_item_icon(item: &ClipboardItemView) -> SharedString {
    let kind = item.kind();
    if kind == ContentKind::Text {
        if item.mime_type.to_ascii_lowercase().contains("html") {
            return file_type_icon("html.png");
        }
        return file_type_icon("txt.png");
    }

    if let Some(path) = resolve_file_name_icon_opt(&item.content) {
        return path;
    }

    if kind == ContentKind::Image || item.mime_type.starts_with("image/") {
        return file_type_icon("image.png");
    }
    if item.mime_type.starts_with("video/") {
        return file_type_icon("video.png");
    }
    if item.mime_type.starts_with("audio/") {
        return file_type_icon("audio.png");
    }
    file_type_icon("default.png")
}

pub(crate) fn device_model_image_sized(
    dev: &SyncDeviceView,
    width_dp: f32,
    height_dp: f32,
    scale_factor: f32,
) -> gpui::Img {
    if let Some(path) = &dev.image_path {
        if path.is_file() {
            let scale = if scale_factor.is_finite() && scale_factor >= 1.0 {
                scale_factor
            } else {
                1.3333334
            };
            let canvas_w = (width_dp * scale).round().max(width_dp) as u32;
            let canvas_h = (height_dp * scale).round().max(height_dp) as u32;
            let exact_path =
                crate::host::device_image_cache::ensure_exact_canvas_png(path, canvas_w, canvas_h);
            return img(exact_path)
                .w(px(width_dp))
                .h(px(height_dp))
                .flex_shrink_0()
                .object_fit(gpui::ObjectFit::Fill);
        }
    }
    let kind = dev.device_type.to_ascii_lowercase();
    let fallback = if dev.is_tablet() {
        "device_tablet.svg"
    } else if kind.contains("pc") || kind.contains("mac") {
        "device_pc.png"
    } else {
        "device_phone.svg"
    };
    img(sidebar_icon(fallback))
        .w(px(width_dp))
        .h(px(height_dp))
        .flex_shrink_0()
        .object_fit(gpui::ObjectFit::Contain)
}

pub(crate) fn avatar_image_sized(path: &Path, size_dp: f32, scale_factor: f32) -> gpui::Img {
    let scale = if scale_factor.is_finite() && scale_factor >= 1.0 {
        scale_factor
    } else {
        2.0
    };
    let diameter_px = (size_dp * scale).round().max(size_dp) as u32;
    let exact_circle_path =
        crate::host::device_image_cache::ensure_circular_avatar_png(path, diameter_px);
    img(exact_circle_path)
        .w(px(size_dp))
        .h(px(size_dp))
        .flex_shrink_0()
        .object_fit(gpui::ObjectFit::Fill)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_file_name_icon_handles_common_extensions_and_fallback() {
        assert_eq!(resolve_file_name_icon("archive.zip").as_ref(), "file_types/archive.png");
        assert_eq!(resolve_file_name_icon("photo.JPG").as_ref(), "file_types/image.png");
        assert_eq!(resolve_file_name_icon("notes.docx").as_ref(), "file_types/word.png");
        assert_eq!(resolve_file_name_icon("config.toml").as_ref(), "file_types/cfg.png");
        assert_eq!(resolve_file_name_icon("unknown_blob").as_ref(), "file_types/default.png");
    }
}
