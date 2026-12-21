use std::env;
use std::path::{Path, PathBuf};

use gpui::{Styled, StyledImage, img, px};

use super::backend::{ClipboardItemView, ContentKind, SyncDeviceView};

static ASSETS_BASE_DIR: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| {
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            for rel in [
                "data/assets/images",
                "assets/images",
                "data/images",
                "data/flutter_assets/assets/images",
            ] {
                let p = parent.join(rel);
                if p.is_dir() {
                    return p;
                }
            }
            if let Some(grand) = parent.parent() {
                for rel in [
                    "data/assets/images",
                    "assets/images",
                    "data/images",
                    "data/flutter_assets/assets/images",
                ] {
                    let p = grand.join(rel);
                    if p.is_dir() {
                        return p;
                    }
                }
                if let Some(great) = grand.parent() {
                    let p = great.join("assets/images");
                    if p.is_dir() {
                        return p;
                    }
                }
            }
        }
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        for rel in [
            ".local/opt/xiaomi-interconnect/data/assets/images",
            ".local/opt/xiaomi-interconnect/assets/images",
            ".local/opt/xiaomi-interconnect/data/flutter_assets/assets/images",
        ] {
            let p = home.join(rel);
            if p.is_dir() {
                return p;
            }
        }
    }
    PathBuf::from("assets/images")
});

fn assets_base_dir() -> &'static PathBuf {
    &ASSETS_BASE_DIR
}

pub(crate) fn bundled_app_icon_path() -> PathBuf {
    assets_base_dir().join("app_icon.png")
}

pub(crate) fn sidebar_icon_path(filename: &str) -> PathBuf {
    assets_base_dir().join("sidebar").join(filename)
}

pub(crate) fn file_type_icon_path(filename: &str) -> PathBuf {
    assets_base_dir().join("file_types").join(filename)
}

pub(crate) fn resolve_clipboard_item_icon(item: &ClipboardItemView) -> PathBuf {
    static EXT_ICON_CACHE: std::sync::Mutex<std::collections::BTreeMap<String, PathBuf>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());

    let kind = item.kind();
    if kind == ContentKind::Text {
        if item.mime_type.to_ascii_lowercase().contains("html") {
            return file_type_icon_path("html.png");
        }
        return file_type_icon_path("txt.png");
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
        let direct = file_type_icon_path(&format!("{ext}.png"));
        let resolved = if direct.is_file() {
            Some(direct)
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
            mapped.map(file_type_icon_path)
        };
        if let Some(path) = resolved {
            if let Ok(mut guard) = EXT_ICON_CACHE.lock() {
                guard.insert(ext, path.clone());
            }
            return path;
        }
    }

    if kind == ContentKind::Image || item.mime_type.starts_with("image/") {
        return file_type_icon_path("image.png");
    }
    if item.mime_type.starts_with("video/") {
        return file_type_icon_path("video.png");
    }
    if item.mime_type.starts_with("audio/") {
        return file_type_icon_path("audio.png");
    }
    file_type_icon_path("default.png")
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
    img(sidebar_icon_path(fallback))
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
