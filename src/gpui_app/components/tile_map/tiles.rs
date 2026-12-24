//! 仅调度当前视口内的瓦片。原图交给 GPUI 后台解码，缩放过渡只借用已经解码的同图层图像。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::{
    canvas, point, prelude::*, px, AnyElement, App, Bounds, Context, ImageCacheItem, Pixels,
    RenderImage, Task, Window,
};
use tokio::sync::oneshot;

use super::{projection::TILE_SIZE, ThemePalette, TileCache, TileMap};
use crate::application_api::map_tiles::{
    TileKey, TileVariant, FAILED_TILE_COOLDOWN, MAX_CONCURRENT_DOWNLOADS,
};

const IMAGE_LIMIT: usize = 128;
const RETAIN_AFTER_EVICTION: usize = 96;

/// 世界坐标和视口尺寸均使用当前连续缩放级别下的逻辑像素。
pub(super) struct Viewport {
    pub origin: (f64, f64),
    pub size: (f64, f64),
    /// 避开浮层后的聚焦点，坐标相对于视口左上角。
    pub focus: (f64, f64),
    pub zoom: f64,
    pub variant: TileVariant,
}

struct Tile {
    key: TileKey,
    bounds: Bounds<Pixels>,
}

impl Viewport {
    fn bounds(&self, col: i64, row: i64, span: f64) -> Bounds<Pixels> {
        // 先在双精度世界坐标中减去视口原点，再让 GPUI 按物理像素对齐相邻边。
        let corner = |x: i64, y: i64| {
            point(
                px((x as f64 * span - self.origin.0) as f32),
                px((y as f64 * span - self.origin.1) as f32),
            )
        };
        Bounds::from_corners(corner(col, row), corner(col + 1, row + 1))
    }

    fn visible_tiles(&self) -> Vec<Tile> {
        let z = self.zoom.round() as u8;
        let span = TILE_SIZE * (self.zoom - f64::from(z)).exp2();
        let count = 1_i64 << z;
        let (x, y) = self.origin;
        let (w, h) = self.size;
        let columns = (x / span).floor() as i64..((x + w) / span).ceil() as i64;
        let rows = ((y / span).floor() as i64).max(0)..(((y + h) / span).ceil() as i64).min(count);
        let mut tiles = Vec::new();
        for row in rows {
            for col in columns.clone() {
                tiles.push(Tile {
                    key: TileKey {
                        variant: self.variant,
                        z,
                        x: col.rem_euclid(count) as u32,
                        y: row as u32,
                    },
                    bounds: self.bounds(col, row, span),
                });
            }
        }
        let distance = |tile: &Tile| {
            let center = tile.bounds.center();
            let dx = f32::from(center.x) - self.focus.0 as f32;
            let dy = f32::from(center.y) - self.focus.1 as f32;
            dx * dx + dy * dy
        };
        tiles.sort_unstable_by(|a, b| distance(a).total_cmp(&distance(b)));
        tiles
    }

    /// 只投影已有图片，避免快速缩小时枚举所有高层级子瓦片。
    fn cached_bounds(&self, key: TileKey) -> impl Iterator<Item = Bounds<Pixels>> + '_ {
        let span = TILE_SIZE * (self.zoom - f64::from(key.z)).exp2();
        let count = 1_i64 << key.z;
        let start = (self.origin.0 / span).floor() as i64;
        let end = ((self.origin.0 + self.size.0) / span).ceil() as i64;
        let first = start + (i64::from(key.x) - start).rem_euclid(count);
        (first..end)
            .step_by(count as usize)
            .map(move |col| self.bounds(col, i64::from(key.y), span))
    }
}

struct CachedImage {
    item: ImageCacheItem,
    last_frame: u64,
}

pub(super) struct TileLayer {
    cache: Arc<TileCache>,
    images: HashMap<TileKey, CachedImage>,
    frame: u64,
    /// 取消后保留空槽，直到后台确认释放同一键的请求租约。
    pending: HashMap<TileKey, Option<oneshot::Sender<()>>>,
    failed: HashSet<TileKey>,
    /// 同一次失败只自动重试一次，连续离线时不反复唤醒界面。
    retry_task: Option<Task<()>>,
}

impl TileLayer {
    pub(super) fn new(cache: Arc<TileCache>) -> Self {
        Self {
            cache,
            images: HashMap::new(),
            frame: 0,
            pending: HashMap::new(),
            failed: HashSet::new(),
            retry_task: None,
        }
    }

    pub(super) fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }

    pub(super) fn retry(&mut self) {
        self.retry_task = None;
        self.cache.allow_retry(&self.failed);
        self.failed.clear();
    }

    fn request(&mut self, key: TileKey, reload: bool, cx: &mut Context<TileMap>) {
        // 布局测试保留真实视口与控件，不访问外部瓦片服务。
        if cfg!(test) || self.pending.len() >= MAX_CONCURRENT_DOWNLOADS {
            return;
        }
        let Some(request) = self.cache.request(key, reload) else {
            self.failed.insert(key);
            return;
        };
        self.pending.insert(key, Some(request.cancel));
        cx.spawn(async move |map, cx| {
            let result = request.result.await;
            let _ = map.update(cx, |map, cx| {
                let layer = &mut map.tiles;
                layer.pending.remove(&key);
                match result {
                    Ok(true) => {
                        layer.images.remove(&key);
                    }
                    Ok(false) => {
                        layer.failed.insert(key);
                    }
                    Err(_) => {}
                }
                // 每次释放名额后重新按最新视口取图，不维护会在连续拖动后过时的队列。
                cx.notify();
            });
        })
        .detach();
    }

    fn load(
        &mut self,
        key: TileKey,
        window: &Window,
        cx: &mut Context<TileMap>,
    ) -> Option<Arc<RenderImage>> {
        if self.pending.contains_key(&key) || self.failed.contains(&key) {
            return None;
        }
        if !self.images.contains_key(&key) {
            let Some(path) = self.cache.get_ready_path(key) else {
                self.request(key, false, cx);
                return None;
            };
            self.images.insert(
                key,
                CachedImage {
                    item: ImageCacheItem::new(&path.into(), cx),
                    last_frame: self.frame,
                },
            );
        }
        let cached = self.images.get_mut(&key)?;
        cached.last_frame = self.frame;
        match cached.item.use_image(window)? {
            Ok(image) => Some(image),
            Err(_) => {
                self.request(key, true, cx);
                None
            }
        }
    }

    fn fallback(
        &mut self,
        viewport: &Viewport,
        missing: &[Bounds<Pixels>],
    ) -> Vec<(u8, Bounds<Pixels>, Arc<RenderImage>)> {
        let mut images = Vec::new();
        if missing.is_empty() {
            return images;
        }
        for (&key, cached) in &mut self.images {
            let distance = key.z.abs_diff(viewport.zoom.round() as u8);
            if key.variant != viewport.variant || !(1..=5).contains(&distance) {
                continue;
            }
            for bounds in viewport.cached_bounds(key) {
                if missing.iter().any(|area| area.intersects(&bounds)) {
                    if let Some(Ok(image)) = cached.item.get() {
                        cached.last_frame = self.frame;
                        images.push((distance, bounds, image));
                    }
                }
            }
        }
        // 最近的层级最后覆盖，其上再绘制已经解码完毕的目标层。
        images.sort_unstable_by_key(|(distance, _, _)| std::cmp::Reverse(*distance));
        images
    }

    pub(super) fn render(
        &mut self,
        viewport: Viewport,
        palette: ThemePalette,
        window: &mut Window,
        cx: &mut Context<TileMap>,
    ) -> AnyElement {
        self.frame += 1;
        let visible = viewport.visible_tiles();
        let needed = |key: &TileKey| visible.iter().any(|tile| tile.key == *key);
        self.failed.retain(needed);
        for (key, cancel) in &mut self.pending {
            if !needed(key) {
                cancel.take();
            }
        }
        let mut ready = Vec::with_capacity(visible.len());
        let mut missing = Vec::new();
        for tile in visible {
            match self.load(tile.key, window, cx) {
                Some(image) => ready.push((tile.bounds, image)),
                None => missing.push(tile.bounds),
            }
        }
        let fallback = self.fallback(&viewport, &missing);
        if !self.has_failures() && self.pending.is_empty() {
            self.retry_task = None;
        } else if self.pending.is_empty() && self.retry_task.is_none() {
            self.retry_task = Some(cx.spawn(async |map, cx| {
                cx.background_executor().timer(FAILED_TILE_COOLDOWN).await;
                let _ = map.update(cx, |map, cx| {
                    map.tiles.failed.clear();
                    cx.notify();
                });
            }));
        }
        // 常规窗口最多保留约 32 MiB 的 256×256 解码图。大窗口总是保留本帧使用的图像。
        if self.images.len() > IMAGE_LIMIT {
            let mut ages: Vec<_> = self.images.values().map(|img| img.last_frame).collect();
            ages.sort_unstable();
            let cutoff = ages[ages.len() - RETAIN_AFTER_EVICTION - 1];
            self.images.retain(|_, cached| {
                if cached.last_frame == self.frame || cached.last_frame > cutoff {
                    return true;
                }
                if let Some(Ok(image)) = cached.item.get() {
                    cx.drop_image(image, Some(window));
                }
                false
            });
        }
        // 一张画布承载整个底图，拖动时不为每张瓦片重复构建布局节点和命中区域。
        canvas(
            |_, _, _| (),
            move |viewport, _, window, _| {
                for mut area in missing {
                    area.origin += viewport.origin;
                    window.paint_quad(gpui::outline(
                        area,
                        palette.map_grid_line,
                        Default::default(),
                    ));
                }
                let background = fallback.into_iter().map(|(_, area, image)| (area, image));
                for (mut area, image) in background.chain(ready) {
                    area.origin += viewport.origin;
                    if let Err(err) =
                        window.paint_image(area, area, Default::default(), image, 0, false)
                    {
                        tracing::debug!("地图瓦片绘制失败：{err}");
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    pub(super) fn release(&mut self, cx: &mut App) {
        for (_, cached) in self.images.drain() {
            if let Some(Ok(image)) = cached.item.get() {
                cx.drop_image(image, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{size, TestAppContext};

    #[test]
    fn zoom_out_keeps_high_resolution_tiles_in_place_across_the_date_line() {
        let view = Viewport {
            origin: (-100.0, 900.0),
            size: (500.0, 300.0),
            focus: (250.0, 150.0),
            zoom: 3.0,
            variant: TileVariant::RoadLight,
        };
        let key = TileKey {
            variant: view.variant,
            z: 6,
            x: 63,
            y: 32,
        };
        let mut bounds = view.cached_bounds(key);
        let tile = bounds.next().unwrap();
        assert_eq!(tile.origin, point(px(68.0), px(124.0)));
        assert_eq!(tile.size, size(px(32.0), px(32.0)));
        assert!(bounds.next().is_none());
    }

    #[test]
    fn tiles_are_center_first_wrap_horizontally_and_share_edges() {
        let view = Viewport {
            origin: (-300.0, -20.0),
            size: (900.0, 500.0),
            focus: (540.0, 220.0),
            zoom: 4.75,
            variant: TileVariant::RoadLight,
        };
        let tiles = view.visible_tiles();
        assert_eq!(tiles[0].key.x, 1);
        assert_eq!(tiles[0].key.y, 0);
        let mut row: Vec<_> = tiles.iter().filter(|tile| tile.key.y == 0).collect();
        row.sort_by_key(|tile| tile.bounds.left());
        assert_eq!(row[0].key.x, 30);
        assert!(row
            .windows(2)
            .all(|pair| pair[0].bounds.right() == pair[1].bounds.left()));
        let aligned = Viewport {
            origin: (0.0, 0.0),
            size: (256.0, 256.0),
            zoom: 3.0,
            ..view
        };
        assert_eq!(aligned.visible_tiles().len(), 1);
    }

    #[gpui::test]
    fn disk_hit_is_decoded_and_available_during_zoom(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join(format!("fixture-map-{}", uuid::Uuid::new_v4()));
        let cache = Arc::new(TileCache::new(root.clone()));
        let key = TileKey {
            variant: TileVariant::RoadLight,
            z: 6,
            x: 32,
            y: 32,
        };
        let folder = root.join("amap_road_light").join("6");
        std::fs::create_dir_all(&folder).unwrap();
        image::RgbaImage::new(8, 8)
            .save(folder.join("32_32.png"))
            .unwrap();
        assert!(cache.get_ready_path(key).is_none());
        let request = cache.request(key, false).unwrap();
        assert!(request.result.blocking_recv().unwrap());
        let (map, cx) = cx.add_window_view(|_, cx| {
            let mut map = TileMap::new(cache, cx);
            map.zoom = 6.0;
            map.center_lat = 0.0;
            map.center_lng = 0.0;
            map
        });
        cx.simulate_resize(size(px(500.0), px(300.0)));
        cx.run_until_parked();
        map.update(cx, |map, cx| {
            assert!(matches!(map.tiles.images[&key].item.get(), Some(Ok(_))));
            map.zoom_by(3.0, None, cx);
        });
        cx.run_until_parked();
        map.update(cx, |map, cx| {
            assert_eq!(map.tiles.images[&key].last_frame, map.tiles.frame);
            map.zoom_by(-6.0, None, cx);
        });
        cx.run_until_parked();
        map.update(cx, |map, cx| {
            assert_eq!(map.tiles.images[&key].last_frame, map.tiles.frame);
            map.set_layer_mode(super::super::MapLayerMode::Satellite, cx);
        });
        cx.run_until_parked();
        map.update(cx, |map, _| {
            assert!(map.tiles.images[&key].last_frame < map.tiles.frame);
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[gpui::test]
    fn viewport_change_cancels_stale_requests_and_retry_only_affects_visible_tiles(
        cx: &mut TestAppContext,
    ) {
        let cache = Arc::new(TileCache::new("fixture-no-download".into()));
        let (map, cx) = cx.add_window_view(|_, cx| TileMap::new(cache, cx));
        cx.simulate_resize(size(px(500.0), px(300.0)));
        cx.run_until_parked();
        let (cancel, mut stop) = oneshot::channel();
        map.update(cx, |map, cx| {
            let key = TileKey {
                variant: TileVariant::RoadLight,
                z: 3,
                x: 4,
                y: 4,
            };
            map.zoom = 3.0;
            map.center_lat = 0.0;
            map.center_lng = 0.0;
            map.tiles.failed.insert(key);
            map.tiles.failed.insert(TileKey { x: 0, ..key });
            map.tiles
                .pending
                .insert(TileKey { z: 5, ..key }, Some(cancel));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(matches!(
            stop.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        map.update(cx, |map, cx| {
            assert_eq!(map.tiles.failed.len(), 1);
            map.tiles.pending.clear();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("tile-map-retry").is_some());
        cx.background_executor.advance_clock(FAILED_TILE_COOLDOWN);
        cx.run_until_parked();
        assert!(cx.debug_bounds("tile-map-retry").is_none());
        map.update(cx, |map, cx| {
            map.tiles.failed.insert(TileKey {
                variant: TileVariant::RoadLight,
                z: 3,
                x: 4,
                y: 4,
            });
            cx.notify();
        });
        cx.run_until_parked();
        let retry = cx.debug_bounds("tile-map-retry").unwrap();
        cx.simulate_click(retry.center(), Default::default());
        assert!(cx.debug_bounds("tile-map-retry").is_none());
    }
}
