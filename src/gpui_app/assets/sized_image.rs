//! 设备图与头像共用 GPUI 的异步资源缓存。路径和物理像素尺寸相同的请求只调度一次。

use gpui::{
    img, px, App, Asset, IntoElement, ObjectFit, RenderOnce, SharedString, Styled, StyledImage,
    Window,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Hash)]
pub(super) enum Transform {
    Device(u32, u32),
    Avatar(u32),
}

struct PreparedImage;

impl Asset for PreparedImage {
    type Source = (PathBuf, Transform);
    type Output = Result<PathBuf, Instant>;

    fn load(
        (path, transform): Self::Source,
        _: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        // GPUI 在前台创建 future，首次轮询及后续解码、缩放和写盘均由后台执行器负责。
        async move {
            if !path.is_file() {
                return Err(Instant::now());
            }
            Ok(match transform {
                Transform::Device(w, h) => {
                    crate::host::device_image_cache::ensure_exact_canvas_png(&path, w, h)
                }
                Transform::Avatar(d) => {
                    crate::host::device_image_cache::ensure_circular_avatar_png(&path, d)
                }
            })
        }
    }
}

#[derive(IntoElement)]
pub(super) struct SizedImage {
    pub source: Option<PathBuf>,
    pub transform: Transform,
    pub fallback: SharedString,
    pub width_dp: f32,
    pub height_dp: f32,
}

impl RenderOnce for SizedImage {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ready = self.source.and_then(|path| {
            let key = (path, self.transform);
            let mut result = window.use_asset::<PreparedImage>(&key, cx);
            if matches!(result, Some(Err(at)) if at.elapsed() >= Duration::from_secs(10)) {
                cx.remove_asset::<PreparedImage>(&key);
                result = window.use_asset::<PreparedImage>(&key, cx);
            }
            result.and_then(Result::ok)
        });
        let image = match ready {
            Some(path) => img(path).object_fit(ObjectFit::Fill),
            None => img(self.fallback).object_fit(ObjectFit::Contain),
        };
        image
            .w(px(self.width_dp))
            .h(px(self.height_dp))
            .flex_shrink_0()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn derived_images_are_built_after_the_request_and_shared_by_size(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!("image-fixture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("example.png");
        image::RgbaImage::new(24, 32).save(&source).unwrap();
        let canvas = (source.clone(), Transform::Device(48, 52));
        let avatar = (source, Transform::Avatar(32));
        cx.update(|cx| {
            for key in [&canvas, &canvas, &avatar] {
                assert!(cx.fetch_asset::<PreparedImage>(key).is_none());
                assert!(cx.has_asset::<PreparedImage>(key));
            }
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            for (key, size) in [(&canvas, (48, 52)), (&avatar, (32, 32))] {
                let path = cx.fetch_asset::<PreparedImage>(key).unwrap().unwrap();
                assert_eq!(image::image_dimensions(path).unwrap(), size);
            }
        });
        std::fs::remove_dir_all(dir).unwrap();
    }
}
