use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use gpui::{AssetSource, ImageSource, RenderImage, SharedString};
mod sized_image;
use sized_image::{SizedImage, Transform};

use crate::application_api::{ClipboardItemView, ContentKind, DeviceInfo, DeviceKind};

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

/// 将内存中的位图字节解码为 GPUI 所需的 BGRA `RenderImage`。
pub(super) fn decode_raster_render_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let mut pixels = image::load_from_memory(bytes).ok()?.into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// 同步解码并缓存编译期已嵌入内存且像素尺寸受控的静态插图，避免首帧因异步加载出现空白。
/// 同一路径始终复用同一个 `ImageId`，防止重复占用纹理图集槽位。
pub(crate) fn embedded_render_image(path: &str, cx: &gpui::App) -> Option<Arc<RenderImage>> {
    static EMBEDDED_RENDER_IMAGE_CACHE: Mutex<BTreeMap<String, Arc<RenderImage>>> =
        Mutex::new(BTreeMap::new());

    {
        let guard = crate::host::lock_policy::reset_cache(
            &EMBEDDED_RENDER_IMAGE_CACHE,
            "内嵌静态渲染图",
        );
        if let Some(cached) = guard.get(path) {
            return Some(Arc::clone(cached));
        }
    }

    let bytes = embedded_bytes(path)?;
    let decoded = if path.ends_with(".svg") {
        cx.svg_renderer().render_single_frame(&bytes, 1.0).ok()?
    } else {
        decode_raster_render_image(&bytes)?
    };

    let mut guard =
        crate::host::lock_policy::reset_cache(&EMBEDDED_RENDER_IMAGE_CACHE, "内嵌静态渲染图");
    let entry = guard
        .entry(path.to_owned())
        .or_insert_with(|| Arc::clone(&decoded));
    Some(Arc::clone(entry))
}

/// 优先返回进程内同步缓存的 `ImageSource::Render`，未命中或解码失败时回退到嵌入路径加载。
pub(crate) fn embedded_image_source(path: &str, cx: &gpui::App) -> ImageSource {
    embedded_render_image(path, cx)
        .map(ImageSource::Render)
        .unwrap_or_else(|| ImageSource::from(path.to_owned()))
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

/// 云端设备和本地缺少机型图的设备共用相同的分类插图。
pub(crate) fn device_fallback_icon(kind: DeviceKind) -> SharedString {
    sidebar_icon(match kind {
        DeviceKind::XiaomiPc | DeviceKind::OtherPc | DeviceKind::AppleMac => {
            "interconnect_computer.svg"
        }
        DeviceKind::XiaomiPad | DeviceKind::AppleIpad | DeviceKind::Tv => "device_tablet.svg",
        _ => "device_phone.svg",
    })
}

pub(crate) fn device_model_image_sized(
    dev: &DeviceInfo,
    width_dp: f32,
    height_dp: f32,
    scale_factor: f32,
) -> impl gpui::IntoElement {
    let scale = if scale_factor.is_finite() && scale_factor >= 1.0 {
        scale_factor
    } else {
        1.3333334
    };
    SizedImage {
        source: dev.image_path.clone(),
        transform: Transform::Device(
            (width_dp * scale).round().max(width_dp) as u32,
            (height_dp * scale).round().max(height_dp) as u32,
        ),
        fallback: device_fallback_icon(dev.kind()),
        width_dp,
        height_dp,
    }
}

pub(crate) fn avatar_image_sized(path: &Path, size_dp: f32, scale_factor: f32) -> impl gpui::IntoElement {
    let scale = if scale_factor.is_finite() && scale_factor >= 1.0 {
        scale_factor
    } else {
        2.0
    };
    let diameter_px = (size_dp * scale).round().max(size_dp) as u32;
    SizedImage {
        source: Some(path.to_path_buf()),
        transform: Transform::Avatar(diameter_px),
        fallback: app_icon(),
        width_dp: size_dp,
        height_dp: size_dp,
    }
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

    #[gpui::test]
    fn embedded_hub_artwork_decodes_synchronously_and_fits_default_atlas(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let sky = embedded_render_image("sidebar/interconnect_sky.svg", cx)
                .expect("背景 SVG 应可同步解码");
            let sky_size = sky.size(0);
            assert_eq!((sky_size.width.0, sky_size.height.0), (270, 210));
            assert!(sky.as_bytes(0).unwrap().chunks_exact(4).any(|p| p[3] > 0));
            let sky_again = embedded_render_image("sidebar/interconnect_sky.svg", cx)
                .expect("背景 SVG 应命中缓存");
            assert_eq!(sky.id, sky_again.id);
            assert!(matches!(
                embedded_image_source("sidebar/interconnect_sky.svg", cx),
                ImageSource::Render(_)
            ));

            let computer = embedded_render_image("sidebar/interconnect_computer.svg", cx)
                .expect("电脑 SVG 应可同步解码");
            let computer_size = computer.size(0);
            assert_eq!((computer_size.width.0, computer_size.height.0), (480, 300));
            assert!(computer
                .as_bytes(0)
                .unwrap()
                .chunks_exact(4)
                .any(|p| p[3] > 0));
            let computer_again = embedded_render_image("sidebar/interconnect_computer.svg", cx)
                .expect("电脑 SVG 应命中缓存");
            assert_eq!(computer.id, computer_again.id);
            assert!(matches!(
                embedded_image_source("sidebar/interconnect_computer.svg", cx),
                ImageSource::Render(_)
            ));

            for path in [
                "sidebar/device_phone.svg",
                "sidebar/device_tablet.svg",
                "sidebar/notes.png",
                "sidebar/photos.png",
                "sidebar/find_device.png",
            ] {
                let image = embedded_render_image(path, cx)
                    .unwrap_or_else(|| panic!("静态插图 {path} 应可同步解码"));
                let img_size = image.size(0);
                assert!(
                    img_size.width.0 <= 1024 && img_size.height.0 <= 1024,
                    "静态插图 {path} 尺寸 {}x{} 超出默认 1024x1024 Atlas",
                    img_size.width.0,
                    img_size.height.0
                );
                assert!(
                    image.as_bytes(0).unwrap().chunks_exact(4).any(|p| p[3] > 0),
                    "静态插图 {path} 完全透明"
                );
                assert!(
                    matches!(embedded_image_source(path, cx), ImageSource::Render(_)),
                    "静态插图 {path} 应返回 ImageSource::Render"
                );
            }
        });
    }
}
