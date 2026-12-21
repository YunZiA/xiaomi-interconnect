use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use gpui::{AssetSource, SharedString, Styled, StyledImage, img, px};

use super::backend::{ClipboardItemView, ContentKind, SyncDeviceView};

/// All runtime images are embedded at compile time. Paths are relative to
/// `assets/images`, matching the `AssetSource` paths passed to `img(...)`.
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

pub(crate) fn resolve_clipboard_item_icon(item: &ClipboardItemView) -> SharedString {
    static EXT_ICON_CACHE: Mutex<BTreeMap<String, SharedString>> = Mutex::new(BTreeMap::new());

    let kind = item.kind();
    if kind == ContentKind::Text {
        if item.mime_type.to_ascii_lowercase().contains("html") {
            return file_type_icon("html.png");
        }
        return file_type_icon("txt.png");
    }

    let ext = Path::new(&item.content)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if !ext.is_empty() {
        if let Ok(guard) = EXT_ICON_CACHE.lock() {
            if let Some(cached) = guard.get(&ext) {
                return cached.clone();
            }
        }
        let direct = format!("{ext}.png");
        let resolved = if has_file_type_icon(&direct) {
            Some(file_type_icon(&direct))
        } else {
            let mapped = match ext.as_str() {
                "doc" | "docx" | "rtf" => Some("word.png"),
                "xls" | "xlsx" => Some("excel.png"),
                "ppt" | "pptx" => Some("ppt.png"),
                "zip" | "rar" | "xz" | "bz2" | "zst" | "deb" | "rpm" | "iso" => {
                    Some("archive.png")
                }
                "png" | "jpg" | "jpeg" | "gif" | "bmp" | "ico" | "heic" | "avif" => {
                    Some("image.png")
                }
                "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv" | "m4v" | "ts" => {
                    Some("video.png")
                }
                "json" | "yaml" | "yml" | "toml" | "ini" | "rs" | "c" | "cpp" | "h" | "java"
                | "go" => Some("txt.png"),
                _ => None,
            };
            mapped.map(file_type_icon)
        };
        if let Some(path) = resolved {
            if let Ok(mut guard) = EXT_ICON_CACHE.lock() {
                guard.insert(ext, path.clone());
            }
            return path;
        }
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
    let fallback = if dev.device_type.to_ascii_lowercase().contains("pc")
        || dev.device_type.to_ascii_lowercase().contains("mac")
    {
        "device_pc.png"
    } else {
        "device_phone.png"
    };
    img(sidebar_icon(fallback))
        .w(px(width_dp))
        .h(px(height_dp))
        .flex_shrink_0()
        .object_fit(gpui::ObjectFit::Contain)
}

pub(crate) fn device_model_image_element(dev: &SyncDeviceView, scale_factor: f32) -> gpui::Img {
    device_model_image_sized(dev, 38.0, 57.0, scale_factor)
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
