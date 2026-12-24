//! 设备图与头像共用 GPUI 的异步资源缓存。路径和物理像素尺寸相同的请求只调度一次。

use gpui::{
    div, img, px, App, Asset, IntoElement, ObjectFit, RenderImage, RenderOnce, SharedString,
    Styled, StyledImage, Window,
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Hash)]
pub(super) enum Transform {
    Device(u32, u32),
    Avatar(u32),
}

#[derive(Clone)]
struct PreparedAsset {
    #[cfg(test)]
    path: PathBuf,
    image: Arc<RenderImage>,
}

struct PreparedImage;

impl Asset for PreparedImage {
    type Source = (PathBuf, Transform);
    type Output = Result<PreparedAsset, Instant>;

    fn load(
        (path, transform): Self::Source,
        _: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        // GPUI 在前台创建 future，首次轮询及后续生成、读盘与解码均由后台执行器单次完成。
        async move {
            if !path.is_file() {
                return Err(Instant::now());
            }
            let derived = match transform {
                Transform::Device(w, h) => {
                    crate::host::device_image_cache::ensure_exact_canvas_png(&path, w, h)
                }
                Transform::Avatar(d) => {
                    crate::host::device_image_cache::ensure_circular_avatar_png(&path, d)
                }
            };
            let bytes = std::fs::read(&derived).map_err(|_| Instant::now())?;
            let image = super::decode_raster_render_image(&bytes).ok_or_else(Instant::now)?;
            Ok(PreparedAsset {
                #[cfg(test)]
                path: derived,
                image,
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
        let Some(path) = self.source else {
            return img(super::embedded_image_source(&self.fallback, cx))
                .object_fit(ObjectFit::Contain)
                .w(px(self.width_dp))
                .h(px(self.height_dp))
                .flex_shrink_0()
                .into_any_element();
        };

        let key = (path, self.transform);
        let mut result = window.use_asset::<PreparedImage>(&key, cx);
        if matches!(result, Some(Err(at)) if at.elapsed() >= Duration::from_secs(10)) {
            cx.remove_asset::<PreparedImage>(&key);
            result = window.use_asset::<PreparedImage>(&key, cx);
        }

        match result {
            Some(Ok(prepared)) => img(prepared.image)
                .object_fit(ObjectFit::Fill)
                .w(px(self.width_dp))
                .h(px(self.height_dp))
                .flex_shrink_0()
                .into_any_element(),
            // 已有本地图片时等待后台单次解码完成，避免先闪现默认蓝色设备图再跳变。
            None => div()
                .w(px(self.width_dp))
                .h(px(self.height_dp))
                .flex_shrink_0()
                .into_any_element(),
            Some(Err(_)) => img(super::embedded_image_source(&self.fallback, cx))
                .object_fit(ObjectFit::Contain)
                .w(px(self.width_dp))
                .h(px(self.height_dp))
                .flex_shrink_0()
                .into_any_element(),
        }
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
                let prepared = cx.fetch_asset::<PreparedImage>(key).unwrap().unwrap();
                assert_eq!(image::image_dimensions(&prepared.path).unwrap(), size);
                let img_size = prepared.image.size(0);
                assert_eq!((img_size.width.0 as u32, img_size.height.0 as u32), size);
            }
        });
        std::fs::remove_dir_all(dir).unwrap();
    }
}
