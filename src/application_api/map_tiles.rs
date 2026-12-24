//! 地图瓦片异步下载、亮暗主题色调转换、卫星路网预合成与原子磁盘缓存。
//!
//! 职责边界：
//! - 仅负责高德标准街道瓦片与卫星混合瓦片的网络拉取、图像后处理及本地缓存管理；
//! - 所有网络请求均通过 `crate::tls::client_builder()` 复用全局 `rustls` ring 后端，
//!   并通过 `tokio::sync::Semaphore` 限制并发数；
//! - 写盘严格采用“同目录临时文件写入 -> `fs::rename` 原子替换”，避免 GPUI 读到半写入图片。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use tokio::sync::{oneshot, Semaphore};

/// 地图底图图层模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MapLayerMode {
    /// 标准街道地图（自动随界面浅色/深色主题切换底图色调）。
    #[default]
    Standard,
    /// 卫星影像叠加中文路网标注。
    Satellite,
}

impl MapLayerMode {
    /// 将当前图层模式与界面明暗主题映射为具体的瓦片缓存变体。
    pub(crate) fn tile_variant(self, is_dark: bool) -> TileVariant {
        match (self, is_dark) {
            (Self::Standard, false) => TileVariant::RoadLight,
            (Self::Standard, true) => TileVariant::RoadDark,
            (Self::Satellite, _) => TileVariant::SatelliteHybrid,
        }
    }
}

/// 瓦片缓存变体（决定网络源、图像处理管线及本地磁盘子目录）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TileVariant {
    /// 高德标准街道浅色瓦片（原始 PNG）。
    RoadLight,
    /// 基于高德街道瓦片反转明度并偏置冷深灰生成的深色主题瓦片（PNG）。
    RoadDark,
    /// 高德卫星底图（`style=6`）叠加透明路网标注层（`style=8`）预合成瓦片（PNG）。
    SatelliteHybrid,
}

impl TileVariant {
    const fn dir_name(self) -> &'static str {
        match self {
            Self::RoadLight => "amap_road_light",
            Self::RoadDark => "amap_road_dark",
            Self::SatelliteHybrid => "amap_satellite_hybrid",
        }
    }
}

/// 唯一标识一张瓦片的缓存键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TileKey {
    pub(crate) variant: TileVariant,
    /// Web Mercator 整数缩放层级（范围 `3..=18`）。
    pub(crate) z: u8,
    /// 瓦片列号（`0..2^z`）。
    pub(crate) x: u32,
    /// 瓦片行号（`0..2^z`）。
    pub(crate) y: u32,
}

impl TileKey {
    /// 构建指定变体下的另一个变体键（例如深色模式复用已落盘的浅色原始瓦片）。
    const fn with_variant(self, variant: TileVariant) -> Self {
        Self { variant, ..self }
    }
}

/// 内存索引上限（仅限制内存映射条数，磁盘缓存文件保留供跨会话复用）。
const MAX_MEMORY_ENTRIES: usize = 2048;

/// 并发下载上限，避免拖垮后台网络或触发服务端限流。
pub(crate) const MAX_CONCURRENT_DOWNLOADS: usize = 6;

/// 单张瓦片下载失败后的退避冷却时间，防止渲染刷新循环重复刷请求。
pub(crate) const FAILED_TILE_COOLDOWN: Duration = Duration::from_secs(8);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static TILE_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static TILE_DOWNLOAD_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

fn tile_http_client() -> Result<&'static reqwest::Client> {
    if let Some(client) = TILE_HTTP_CLIENT.get() {
        return Ok(client);
    }
    let built = crate::tls::client_builder()
        .timeout(Duration::from_secs(8))
        .user_agent("Mozilla/5.0 XiaomiInterconnect/0.1")
        .build()
        .context("创建地图瓦片 HTTP 客户端失败")?;
    let _ = TILE_HTTP_CLIENT.set(built);
    Ok(TILE_HTTP_CLIENT
        .get()
        .expect("tile http client initialized"))
}

fn download_semaphore() -> &'static Semaphore {
    TILE_DOWNLOAD_SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_DOWNLOADS))
}

#[derive(Default)]
struct TileRequests {
    in_flight: HashSet<TileKey>,
    failed_until: HashMap<TileKey, Instant>,
}

/// 视口放弃瓦片时丢弃取消句柄。后台释放租约后关闭完成通道，取消不计入失败冷却。
pub(crate) struct TileRequest {
    pub(crate) cancel: oneshot::Sender<()>,
    /// `true` 表示已落盘，`false` 表示加载失败。
    pub(crate) result: oneshot::Receiver<bool>,
}

/// 每个地图实例持有一份路径索引和请求租约，磁盘缓存和下载并发限制跨实例共享。
pub(crate) struct TileCache {
    root_dir: PathBuf,
    ready: Mutex<HashMap<TileKey, PathBuf>>,
    requests: Mutex<TileRequests>,
}

impl TileCache {
    /// 后台查盘并按需下载。若上次解码失败，跳过损坏的缓存，成功后再原子替换。
    /// 已在加载或冷却中时返回 `None`。
    pub(crate) fn request(self: &Arc<Self>, key: TileKey, reload: bool) -> Option<TileRequest> {
        if !self.begin_fetch(key) {
            return None;
        }
        let cache = Arc::clone(self);
        let (tx, result) = oneshot::channel();
        let (cancel, stop) = oneshot::channel();
        crate::host::async_rt::spawn(async move {
            if let Some(ok) = cache.fetch_until_cancelled(key, reload, stop).await {
                let _ = tx.send(ok);
            }
        });
        Some(TileRequest { cancel, result })
    }

    /// 创建指向指定缓存根目录的瓦片缓存管理器。
    pub(crate) fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            ready: Mutex::new(HashMap::new()),
            requests: Mutex::new(TileRequests::default()),
        }
    }

    fn tile_disk_path(&self, key: TileKey) -> PathBuf {
        self.root_dir
            .join(key.variant.dir_name())
            .join(key.z.to_string())
            .join(format!("{}_{}.png", key.x, key.y))
    }

    /// 绘制路径只查内存。文件在索引建立后仍可能被清理，解码失败时由调用者请求重载。
    pub(crate) fn get_ready_path(&self, key: TileKey) -> Option<PathBuf> {
        crate::host::lock_policy::reset_cache(&self.ready, "地图瓦片索引")
            .get(&key)
            .cloned()
    }

    /// 用户主动重试时仅解除可见失败瓦片的冷却，不影响正在运行的请求。
    pub(crate) fn allow_retry(&self, keys: &HashSet<TileKey>) {
        if let Ok(mut requests) =
            crate::host::lock_policy::lock_required(&self.requests, "地图瓦片调度")
        {
            requests.failed_until.retain(|key, _| !keys.contains(key));
        }
    }

    /// 尝试登记后台加载任务。
    ///
    /// 返回 `true` 表示当前调用方获得了该瓦片的加载权；若已在下载或处于失败冷却期则返回 `false`。
    fn begin_fetch(&self, key: TileKey) -> bool {
        let now = Instant::now();
        // 请求去重是活跃任务租约，不能重置后让迟到的旧下载撤销新的请求。
        let Ok(mut guard) = crate::host::lock_policy::lock_required(&self.requests, "地图瓦片调度") else {
            return false;
        };
        if guard.in_flight.contains(&key) {
            return false;
        }
        if let Some(until) = guard.failed_until.get(&key) {
            if *until > now {
                return false;
            }
            guard.failed_until.remove(&key);
        }
        guard.in_flight.insert(key);
        true
    }

    fn finish_fetch_success(&self, key: TileKey, path: PathBuf) {
        if let Ok(mut guard) = crate::host::lock_policy::lock_required(&self.requests, "地图瓦片调度") {
            guard.in_flight.remove(&key);
            guard.failed_until.remove(&key);
        }
        Self::insert_ready_locked(
            &mut crate::host::lock_policy::reset_cache(&self.ready, "地图瓦片索引"), key, path,
        );
    }

    fn finish_fetch_failure(&self, key: TileKey) {
        let Ok(mut guard) = crate::host::lock_policy::lock_required(&self.requests, "地图瓦片调度") else {
            return;
        };
        guard.in_flight.remove(&key);
        let now = Instant::now();
        guard.failed_until.retain(|_, until| *until > now);
        guard.failed_until.insert(key, now + FAILED_TILE_COOLDOWN);
    }

    fn insert_ready_locked(ready: &mut HashMap<TileKey, PathBuf>, key: TileKey, path: PathBuf) {
        if ready.len() >= MAX_MEMORY_ENTRIES && !ready.contains_key(&key) {
            // 批量剔除一半索引，磁盘文件保留，后续访问时由后台回填。
            let drop_keys: Vec<TileKey> = ready
                .keys()
                .take(MAX_MEMORY_ENTRIES / 2)
                .copied()
                .collect();
            for old in drop_keys {
                ready.remove(&old);
            }
        }
        ready.insert(key, path);
    }

    /// 等待信号量和网络时均可取消，返回 `None` 表示已撤销本次加载。
    async fn fetch_until_cancelled(
        &self,
        key: TileKey,
        reload: bool,
        stop: oneshot::Receiver<()>,
    ) -> Option<bool> {
        tokio::select! {
            biased;
            _ = stop => {
                if let Ok(mut requests) =
                    crate::host::lock_policy::lock_required(&self.requests, "地图瓦片调度")
                {
                    requests.in_flight.remove(&key);
                }
                None
            }
            result = self.fetch_and_store_inner(key, reload) => {
                match result {
                    Ok(path) => {
                        self.finish_fetch_success(key, path);
                        Some(true)
                    }
                    Err(_) => {
                        self.finish_fetch_failure(key);
                        Some(false)
                    }
                }
            }
        }
    }

    async fn fetch_and_store_inner(&self, key: TileKey, reload: bool) -> Result<PathBuf> {
        let target_path = self.tile_disk_path(key);
        if !reload && is_non_empty_file(&target_path) {
            return Ok(target_path);
        }

        let _permit = download_semaphore()
            .acquire()
            .await
            .context("瓦片下载信号量已关闭")?;

        if !reload && is_non_empty_file(&target_path) {
            return Ok(target_path);
        }

        let client = tile_http_client()?;
        match key.variant {
            TileVariant::RoadLight => {
                let bytes = download_tile_bytes(client, road_tile_url(key.z, key.x, key.y)).await?;
                validate_decodable_image(&bytes)?;
                write_file_atomic(&target_path, &bytes)?;
                Ok(target_path)
            }
            TileVariant::RoadDark => {
                let light_key = key.with_variant(TileVariant::RoadLight);
                let light_path = self.tile_disk_path(light_key);
                // 本地浅色图可能已损坏。直接尝试转换，失败后再下载，避免正常路径重复解码。
                let source = light_path.clone();
                let cached = tokio::task::spawn_blocking(move || {
                    transform_road_to_dark(&fs::read(source)?)
                })
                .await
                .context("深色瓦片转换任务中止")?;
                let dark_png = match cached {
                    Ok(png) => png,
                    Err(_) => {
                        let bytes =
                            download_tile_bytes(client, road_tile_url(key.z, key.x, key.y)).await?;
                        let (png, bytes) = tokio::task::spawn_blocking(move || {
                            transform_road_to_dark(&bytes).map(|png| (png, bytes))
                        })
                        .await
                        .context("深色瓦片转换任务中止")??;
                        if write_file_atomic(&light_path, &bytes).is_ok() {
                            self.insert_aux_ready(light_key, light_path);
                        }
                        png
                    }
                };
                write_file_atomic(&target_path, &dark_png)?;
                Ok(target_path)
            }
            TileVariant::SatelliteHybrid => {
                let sat_fut = download_tile_bytes(client, satellite_base_url(key.z, key.x, key.y));
                let ann_fut = download_tile_bytes(client, satellite_label_url(key.z, key.x, key.y));
                let (sat_res, ann_res) = tokio::join!(sat_fut, ann_fut);
                let sat_bytes = sat_res?;
                let ann_bytes = ann_res.ok();
                let merged_png = tokio::task::spawn_blocking(move || {
                    compose_satellite_hybrid(&sat_bytes, ann_bytes.as_deref())
                })
                .await
                .context("卫星混合瓦片合成任务中止")??;
                write_file_atomic(&target_path, &merged_png)?;
                Ok(target_path)
            }
        }
    }

    fn insert_aux_ready(&self, key: TileKey, path: PathBuf) {
        if is_non_empty_file(&path) {
            let mut guard = crate::host::lock_policy::reset_cache(&self.ready, "地图瓦片索引");
            Self::insert_ready_locked(&mut guard, key, path);
        }
    }
}

#[cfg(test)]
mod poison_tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn poisoned_ready_cache_recovery_preserves_an_existing_fetch_lease() {
        let cache = TileCache::new(std::env::temp_dir().join(format!("fixture-{}", uuid::Uuid::new_v4())));
        let key = TileKey { variant: TileVariant::RoadLight, z: 3, x: 0, y: 0 };
        assert!(cache.begin_fetch(key));
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut ready = cache.ready.lock().unwrap();
            ready.insert(key, PathBuf::from("fixture-incomplete-tile"));
            panic!("模拟瓦片索引更新中断");
        })).is_err());
        assert!(cache.get_ready_path(key).is_none());
        assert!(!cache.ready.is_poisoned());
        assert!(!cache.begin_fetch(key));
        cache.finish_fetch_success(key, PathBuf::from("fixture-tile"));
        assert!(cache.begin_fetch(key));
    }

    #[test]
    fn poisoned_fetch_lease_rejects_new_downloads_without_poisoning_ready_index() {
        let cache = TileCache::new(PathBuf::from("fixture-no-download-directory"));
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _guard = cache.requests.lock().unwrap();
            panic!("模拟瓦片任务登记中断");
        })).is_err());
        let key = TileKey { variant: TileVariant::RoadLight, z: 3, x: 0, y: 0 };
        assert!(!cache.begin_fetch(key));
        let path = PathBuf::from("fixture-completed-tile");
        cache.finish_fetch_success(key, path.clone());
        assert_eq!(cache.ready.lock().unwrap().get(&key), Some(&path));
        assert!(cache.requests.is_poisoned());
    }
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

fn shard_server(x: u32, y: u32) -> u32 {
    ((x.wrapping_add(y)) & 3) + 1
}

fn road_tile_url(z: u8, x: u32, y: u32) -> String {
    let s = shard_server(x, y);
    format!(
        "https://webrd0{s}.is.autonavi.com/appmaptile?lang=zh_cn&size=1&scale=1&style=8&x={x}&y={y}&z={z}"
    )
}

fn satellite_base_url(z: u8, x: u32, y: u32) -> String {
    let s = shard_server(x, y);
    format!("https://webst0{s}.is.autonavi.com/appmaptile?style=6&x={x}&y={y}&z={z}")
}

fn satellite_label_url(z: u8, x: u32, y: u32) -> String {
    let s = shard_server(x, y);
    format!("https://webst0{s}.is.autonavi.com/appmaptile?style=8&x={x}&y={y}&z={z}")
}

async fn download_tile_bytes(client: &reqwest::Client, url: String) -> Result<Vec<u8>> {
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("请求地图瓦片失败: {url}"))?;
    if !resp.status().is_success() {
        bail!("地图瓦片 HTTP 状态异常: {} ({url})", resp.status());
    }
    let bytes = resp.bytes().await.context("读取瓦片响应体失败")?;
    if bytes.is_empty() {
        bail!("地图瓦片响应为空: {url}");
    }
    Ok(bytes.to_vec())
}

fn validate_decodable_image(bytes: &[u8]) -> Result<DynamicImage> {
    image::load_from_memory(bytes).context("地图瓦片图像解码失败")
}

/// 将浅色街道瓦片转换为深蓝灰冷调暗色瓦片，适配暗黑模式且保持道路与注记清晰可读。
fn transform_road_to_dark(raw_bytes: &[u8]) -> Result<Vec<u8>> {
    let img = validate_decodable_image(raw_bytes)?;
    let (w, h) = img.dimensions();
    let rgba = img.to_rgba8();
    let mut out = RgbaImage::new(w, h);

    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let (hue, sat, lit) = rgb_to_hsl(r, g, b);

        // 反转明度：原图亮色陆地 (lit ~ 0.95) 映射到深蓝灰底色 (~ 0.12)，
        // 原图深色文字/路标 (lit ~ 0.15) 映射到清晰浅银灰 (~ 0.84)。
        let mut new_lit = 0.11 + (1.0 - lit).powf(1.08) * 0.78;

        if sat < 0.08 {
            // 中性背景与灰阶路网微调：略压低纯白文字过曝并给予轻微蓝灰倾向。
            new_lit = new_lit.clamp(0.11, 0.85);
            let (nr, ng, nb) = hsl_to_rgb(218.0, 0.14, new_lit);
            // 对极浅暗背景做微弱蓝灰融合
            let mix_r = ((nr as u16 * 9 + 25) / 10).min(255) as u8;
            let mix_g = ((ng as u16 * 9 + 29) / 10).min(255) as u8;
            let mix_b = ((nb as u16 * 9 + 38) / 10).min(255) as u8;
            out.put_pixel(x, y, Rgba([mix_r, mix_g, mix_b, a]));
            continue;
        }

        // 彩色要素保留原始色相（水系蓝、绿地绿、主干道暖橙），适度收敛饱和度避免暗底刺眼。
        let new_sat = if lit > 0.72 {
            // 浅色绿地 / 浅蓝水系 / 浅黄干道在暗底上适当压暗明度以融入夜间底图
            new_lit = (new_lit * 1.15).clamp(0.15, 0.44);
            (sat * 0.72).clamp(0.18, 0.70)
        } else {
            (sat * 0.88).clamp(0.15, 0.82)
        };
        let (nr, ng, nb) = hsl_to_rgb(hue, new_sat, new_lit);
        out.put_pixel(x, y, Rgba([nr, ng, nb, a]));
    }

    encode_png(&DynamicImage::ImageRgba8(out))
}

/// 将卫星底图 JPEG 与透明路网标注 PNG 合成为单张 PNG 瓦片。
fn compose_satellite_hybrid(sat_bytes: &[u8], ann_bytes: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut base = validate_decodable_image(sat_bytes)?.to_rgba8();
    if let Some(label_bytes) = ann_bytes {
        if let Ok(overlay_img) = image::load_from_memory(label_bytes) {
            let overlay_rgba = overlay_img.to_rgba8();
            if overlay_rgba.dimensions() == base.dimensions() {
                image::imageops::overlay(&mut base, &overlay_rgba, 0, 0);
            } else {
                let resized = image::imageops::resize(
                    &overlay_rgba,
                    base.width(),
                    base.height(),
                    image::imageops::FilterType::Triangle,
                );
                image::imageops::overlay(&mut base, &resized, 0, 0);
            }
        }
    }
    encode_png(&DynamicImage::ImageRgba8(base))
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png)
        .context("编码 PNG 瓦片失败")?;
    Ok(cursor.into_inner())
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().context("瓦片目标路径缺少父目录")?;
    fs::create_dir_all(parent).context("创建瓦片缓存目录失败")?;

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tile.png");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{seq}"));
    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("写入临时瓦片文件失败");
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("原子重命名瓦片文件失败");
    }
    Ok(())
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let lit = (max + min) * 0.5;
    let delta = max - min;
    if delta < 1e-5 {
        return (0.0, 0.0, lit);
    }
    let sat = if lit > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let mut hue = if (max - rf).abs() < 1e-5 {
        (gf - bf) / delta + if gf < bf { 6.0 } else { 0.0 }
    } else if (max - gf).abs() < 1e-5 {
        (bf - rf) / delta + 2.0
    } else {
        (rf - gf) / delta + 4.0
    };
    hue *= 60.0;
    (hue, sat, lit)
}

fn hsl_to_rgb(hue_deg: f32, sat: f32, lit: f32) -> (u8, u8, u8) {
    if sat <= 1e-5 {
        let v = (lit.clamp(0.0, 1.0) * 255.0).round() as u8;
        return (v, v, v);
    }
    let h = hue_deg.rem_euclid(360.0) / 360.0;
    let q = if lit < 0.5 {
        lit * (1.0 + sat)
    } else {
        lit + sat - lit * sat
    };
    let p = 2.0 * lit - q;
    let r = hue_to_channel(p, q, h + 1.0 / 3.0);
    let g = hue_to_channel(p, q, h);
    let b = hue_to_channel(p, q, h - 1.0 / 3.0);
    (
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn hue_to_channel(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[tokio::test]
    async fn cancelled_tile_releases_lease_without_entering_failure_cooldown() {
        let cache = TileCache::new("fixture-no-download".into());
        let key = TileKey {
            variant: TileVariant::RoadLight,
            z: 3,
            x: 0,
            y: 0,
        };
        assert!(cache.begin_fetch(key));
        let (cancel, stop) = oneshot::channel();
        drop(cancel);
        assert_eq!(cache.fetch_until_cancelled(key, false, stop).await, None);
        assert!(cache.begin_fetch(key));
        cache.finish_fetch_failure(key);
        assert!(!cache.begin_fetch(key));
        cache.allow_retry(&HashSet::from([key]));
        assert!(cache.begin_fetch(key));
    }

    #[test]
    fn test_tile_url_shard_and_dark_transform() {
        let url = road_tile_url(12, 3373, 1552);
        assert!(url.starts_with("https://webrd0"));
        assert!(url.contains("x=3373&y=1552&z=12"));

        let src: RgbaImage = ImageBuffer::from_fn(8, 8, |x, _| {
            if x < 4 {
                Rgba([245, 245, 245, 255])
            } else {
                Rgba([30, 30, 30, 255])
            }
        });
        let raw_png = encode_png(&DynamicImage::ImageRgba8(src)).expect("encode src png");
        let dark_png = transform_road_to_dark(&raw_png).expect("transform dark");
        let dark_img = image::load_from_memory(&dark_png)
            .expect("decode dark")
            .to_rgba8();
        let bg_px = dark_img.get_pixel(1, 1);
        let fg_px = dark_img.get_pixel(6, 1);
        assert!(bg_px[0] < 70 && bg_px[1] < 70 && bg_px[2] < 85);
        assert!(fg_px[0] > 160 && fg_px[1] > 160 && fg_px[2] > 160);
    }

    #[test]
    fn test_compose_satellite_hybrid_png() {
        let base: RgbaImage = ImageBuffer::from_pixel(4, 4, Rgba([20, 60, 30, 255]));
        let ann: RgbaImage = ImageBuffer::from_fn(4, 4, |x, _| {
            if x == 2 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let sat_bytes = encode_png(&DynamicImage::ImageRgba8(base)).unwrap();
        let ann_bytes = encode_png(&DynamicImage::ImageRgba8(ann)).unwrap();
        let merged = compose_satellite_hybrid(&sat_bytes, Some(&ann_bytes)).unwrap();
        let decoded = image::load_from_memory(&merged).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [20, 60, 30, 255]);
        assert_eq!(decoded.get_pixel(2, 0).0, [255, 255, 255, 255]);
    }
}
