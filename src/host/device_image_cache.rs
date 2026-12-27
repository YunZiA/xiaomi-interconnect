//! 小米云端设备型号外观图查询与 30 天本地磁盘缓存。
//!
//! 当小米手机/平板连接或出现在同账号设备列表中时，向小米型号元数据接口查询：
//! `https://api.device.xiaomi.net/modelinfos?models=["<model>"]`
//!
//! - URL 映射持久化于 `<data_dir>/interconnect/interconnect-device-image-cache.json`，有效期 30 天（`720 * 60 * 60 * 1000` ms）。
//! - 下载的 PNG 图片存放在 `<data_dir>/Cache/Cache_Data/<16_hex>_0`（并生成 `.png` 副本以兼容对扩展名敏感的解码器），后续启动直接命中本地缓存。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MODELINFOS_API_URL: &str = "https://api.device.xiaomi.net/modelinfos";
/// 30 天缓存有效期（毫秒，`720 * 60 * 60 * 1000`）。
pub const DEVICE_IMAGE_CACHE_TTL_MS: i64 = 720 * 60 * 60 * 1000;
const NEGATIVE_CACHE_COOLDOWN_MS: i64 = 10 * 60 * 1000;
pub const CACHE_JSON_REL_PATH: &str = "interconnect/interconnect-device-image-cache.json";
pub const CACHE_DATA_REL_DIR: &str = "Cache/Cache_Data";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDeviceModelEntry {
    pub model: String,
    #[serde(default)]
    pub model_code: String,
    #[serde(default)]
    pub market_name: String,
    #[serde(default)]
    pub device_type: String,
    pub list_image_url: String,
    #[serde(default)]
    pub list_offline_image_url: String,
    #[serde(default)]
    pub detail_image_url: String,
    #[serde(default)]
    pub detail_offline_image_url: String,
    #[serde(default)]
    pub full_image_url: String,
    pub cache_key: String,
    pub local_image_path: String,
    pub updated_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceImageCacheFile {
    #[serde(default = "default_cache_version")]
    version: u32,
    #[serde(default = "default_ttl_ms")]
    ttl_ms: i64,
    #[serde(default)]
    entries: BTreeMap<String, CachedDeviceModelEntry>,
}

fn default_cache_version() -> u32 {
    1
}

fn default_ttl_ms() -> i64 {
    DEVICE_IMAGE_CACHE_TTL_MS
}

/// 实例独占型号图缓存与有限数量的后台任务，快照只读取内存。
pub(crate) struct DeviceImageCache {
    data_dir: PathBuf,
    disk_lock: Mutex<()>,
    memory: Mutex<BTreeMap<String, CachedDeviceModelEntry>>,
    negative: Mutex<BTreeMap<String, i64>>,
    in_flight: Mutex<BTreeSet<String>>,
    workers: Arc<tokio::sync::Semaphore>,
}

impl DeviceImageCache {
    pub(crate) fn new(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self { data_dir: data_dir.to_path_buf(), disk_lock: Mutex::new(()),
            memory: Mutex::new(BTreeMap::new()), negative: Mutex::new(BTreeMap::new()),
            in_flight: Mutex::new(BTreeSet::new()), workers: Arc::new(tokio::sync::Semaphore::new(2)) })
    }

    pub(crate) fn lookup(&self, model: &str, market: &str, name: &str) -> Option<CachedDeviceModelEntry> {
        self.lookup_candidates(&candidate_models_for_device(model, market, name))
    }

    fn lookup_candidates(&self, candidates: &[String]) -> Option<CachedDeviceModelEntry> {
        let now = now_unix_ms();
        let memory = crate::host::lock_policy::reset_cache(&self.memory, "设备型号图");
        candidates.iter().find_map(|candidate| memory.get(candidate)
            .filter(|entry| entry.expires_at_ms > now && !entry.local_image_path.is_empty()).cloned())
    }
}

use crate::host::clock::unix_ms_i64 as now_unix_ms;

pub fn cache_json_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_JSON_REL_PATH)
}

pub fn cache_data_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_DATA_REL_DIR)
}

/// 为 CDN 图片 URL 计算 HyperConnect 风格的缓存键 `<16位十六进制_sha256>_0`。
pub fn cache_key_for_url(url: &str) -> String {
    let digest = Sha256::digest(url.trim().as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}_0",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
    )
}

fn is_ignored_model_token(token: &str) -> bool {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.len() > 96 {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "linux pc"
            | "windows pc"
            | "macos pc"
            | "mac"
            | "pc"
            | "unknown"
            | "xiaomi_unknown"
            | "xiaomi_phone"
            | "xiaomi_pad"
            | "xiaomi_pc"
            | "other_pc"
            | "apple_mac"
            | "apple_iphone"
            | "apple_ipad"
            | "xiaomi_tv"
            | "xiaomi_sound"
            | "xiaomi_vela_wear"
            | "xiaomi_vela_sound"
            | "xiaomi_car"
            | "xiaomi_router"
            | "xiaomi_camera"
            | "xiaomi_glasses"
            | "xiaomi_watch"
            | "xiaomi_nas"
            | "phone"
            | "pad"
            | "tablet"
            | "test"
            | "test-model"
            | "小米设备"
            | "小米手机"
            | "小米平板"
            | "小米电脑"
            | "个人电脑"
            | "未知设备"
            | "未登录"
    ) || trimmed.starts_with("Xiaomi Device")
        || trimmed.starts_with("O/")
}

fn push_candidate(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if is_ignored_model_token(trimmed) {
        return;
    }
    if !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("小米") {
        let rest = rest.trim();
        if !rest.is_empty() {
            let en_spaced = format!("Xiaomi {rest}");
            if !out.iter().any(|existing| existing == &en_spaced) {
                out.push(en_spaced);
            }
        }
    }
}

/// 从设备上报的 `model_name`、`market_name` 和 `device_name` 中提取按优先级排序的候选型号标识列表。
pub fn candidate_models_for_device(
    model_name: &str,
    market_name: &str,
    device_name: &str,
) -> Vec<String> {
    let mut candidates = Vec::new();
    push_candidate(&mut candidates, model_name);
    push_candidate(&mut candidates, market_name);

    let trimmed_name = device_name.trim();
    if let Some((_, suffix)) = trimmed_name.rsplit_once('的') {
        push_candidate(&mut candidates, suffix);
    }
    if let Some((_, suffix)) = trimmed_name.split_once('的') {
        push_candidate(&mut candidates, suffix);
    }
    if !trimmed_name.contains('的') {
        push_candidate(&mut candidates, trimmed_name);
    }
    candidates
}

fn write_exact_canvas_lanczos_png(
    raw_bytes: &[u8],
    canvas_w: u32,
    canvas_h: u32,
    out_png_path: &Path,
) -> bool {
    if canvas_w == 0 || canvas_h == 0 {
        return false;
    }
    let Ok(dyn_img) = image::load_from_memory(raw_bytes) else {
        return false;
    };
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return false;
    }

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (x, y, pixel) in rgba.enumerate_pixels() {
        if pixel[3] > 8 {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    let mut cropped = if min_x <= max_x && min_y <= max_y {
        let pad = 1u32;
        let x0 = min_x.saturating_sub(pad);
        let y0 = min_y.saturating_sub(pad);
        let x1 = (max_x + 1 + pad).min(w);
        let y1 = (max_y + 1 + pad).min(h);
        image::imageops::crop_imm(&rgba, x0, y0, x1 - x0, y1 - y0).to_image()
    } else {
        rgba
    };

    let (cw, ch) = cropped.dimensions();
    if cw == 0 || ch == 0 {
        return false;
    }

    // 在 Lanczos3 卷积前先做 Alpha 预乘，防止全透明背景像素 `(0,0,0,0)` 在机身钛金属边框处渗出黑边。
    for pixel in cropped.pixels_mut() {
        let a = u16::from(pixel[3]);
        pixel[0] = ((u16::from(pixel[0]) * a + 127) / 255) as u8;
        pixel[1] = ((u16::from(pixel[1]) * a + 127) / 255) as u8;
        pixel[2] = ((u16::from(pixel[2]) * a + 127) / 255) as u8;
    }

    // 手机和横向平板共用画布，按先抵达边界的一侧等比缩放。
    let mut resized = image::DynamicImage::ImageRgba8(cropped)
        .resize(canvas_w, canvas_h, image::imageops::FilterType::Lanczos3)
        .into_rgba8();

    // 还原为非预乘 RGBA 以便写入标准 PNG。
    for pixel in resized.pixels_mut() {
        let a = u16::from(pixel[3]);
        if a > 0 && a < 255 {
            pixel[0] = ((u16::from(pixel[0]) * 255 + a / 2) / a).min(255) as u8;
            pixel[1] = ((u16::from(pixel[1]) * 255 + a / 2) / a).min(255) as u8;
            pixel[2] = ((u16::from(pixel[2]) * 255 + a / 2) / a).min(255) as u8;
        }
    }

    let mut canvas = image::RgbaImage::new(canvas_w, canvas_h);
    let x_offset = (canvas_w - resized.width()) / 2;
    let y_offset = (canvas_h - resized.height()) / 2;
    image::imageops::replace(
        &mut canvas,
        &resized,
        i64::from(x_offset),
        i64::from(y_offset),
    );
    canvas.save(out_png_path).is_ok()
}

fn raw_cache_file_from_any_path(path: &Path) -> PathBuf {
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return path.to_path_buf();
    };
    let base = if let Some((prefix, _)) = file_name.split_once("_0_c") {
        format!("{prefix}_0")
    } else if let Some(prefix) = file_name.strip_suffix("_hq.png") {
        prefix.to_string()
    } else if let Some(prefix) = file_name.strip_suffix(".png") {
        prefix.to_string()
    } else {
        file_name.to_string()
    };
    path.with_file_name(base)
}

/// 从原始 CDN 缓存图 `<cache_key>` 使用预乘 Lanczos3 下采样生成（或复用已缓存的）`canvas_w × canvas_h` 1:1 像素对齐 PNG 画布。
pub fn ensure_exact_canvas_png(cached_or_raw_path: &Path, canvas_w: u32, canvas_h: u32) -> PathBuf {
    let raw_file = raw_cache_file_from_any_path(cached_or_raw_path);
    let base_name = raw_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("device");
    let target_file =
        raw_file.with_file_name(format!("{base_name}_c{canvas_w}x{canvas_h}_fit.png"));
    if target_file.is_file() {
        return target_file;
    }
    let source = if raw_file.is_file() {
        &raw_file
    } else {
        cached_or_raw_path
    };
    if let Ok(bytes) = fs::read(source) {
        if write_exact_canvas_lanczos_png(&bytes, canvas_w, canvas_h, &target_file) {
            return target_file;
        }
    }
    cached_or_raw_path.to_path_buf()
}

/// 使用 Lanczos3 下采样与抗锯齿圆形 Alpha 遮罩生成（或复用已缓存的）`diameter_px × diameter_px` 圆形头像 PNG，
/// 以确保 GPUI 单级 mipmap 采样器渲染边缘锐利且无锯齿或方角残留。
pub fn ensure_circular_avatar_png(raw_avatar_path: &Path, diameter_px: u32) -> PathBuf {
    let d = diameter_px.max(16);
    let stem = raw_avatar_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avatar");
    let target_file = raw_avatar_path.with_file_name(format!("{stem}_circle_v3_{d}.png"));
    if target_file.is_file() {
        return target_file;
    }
    let Ok(bytes) = fs::read(raw_avatar_path) else {
        return raw_avatar_path.to_path_buf();
    };
    let Ok(decoded) = image::load_from_memory(&bytes) else {
        return raw_avatar_path.to_path_buf();
    };
    let rgba = decoded.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return raw_avatar_path.to_path_buf();
    }
    let side = w.min(h);
    let x0 = (w - side) / 2;
    let y0 = (h - side) / 2;
    let cropped = image::imageops::crop_imm(&rgba, x0, y0, side, side).to_image();
    let resized = image::imageops::resize(&cropped, d, d, image::imageops::FilterType::Lanczos3);
    let mut resized = image::imageops::unsharpen(&resized, 0.75, 2);
    let r = d as f32 * 0.5;
    for y in 0..d {
        let dy = (y as f32 + 0.5) - r;
        for x in 0..d {
            let dx = (x as f32 + 0.5) - r;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r - dist + 0.5).clamp(0.0, 1.0);
            let p = resized.get_pixel_mut(x, y);
            p[3] = ((f32::from(p[3]) * cov).round()).clamp(0.0, 255.0) as u8;
        }
    }
    if resized.save(&target_file).is_ok() {
        return target_file;
    }
    raw_avatar_path.to_path_buf()
}

fn ensure_png_alias(raw_cache_file: &Path, png_cache_file: &Path) -> Option<PathBuf> {
    let default_canvas = ensure_exact_canvas_png(raw_cache_file, 72, 108);
    if default_canvas.is_file() {
        if !png_cache_file.is_file() {
            let _ = fs::copy(&default_canvas, png_cache_file);
        }
        return Some(default_canvas);
    }
    if png_cache_file.is_file() {
        if !raw_cache_file.is_file() {
            let _ = fs::copy(png_cache_file, raw_cache_file);
        }
        return Some(png_cache_file.to_path_buf());
    }
    if raw_cache_file.is_file() {
        if fs::copy(raw_cache_file, png_cache_file).is_ok() {
            return Some(png_cache_file.to_path_buf());
        }
        return Some(raw_cache_file.to_path_buf());
    }
    None
}

fn load_disk_cache(data_dir: &Path) -> DeviceImageCacheFile {
    let path = cache_json_path(data_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return DeviceImageCacheFile {
            version: 1,
            ttl_ms: DEVICE_IMAGE_CACHE_TTL_MS,
            entries: BTreeMap::new(),
        };
    };
    serde_json::from_str::<DeviceImageCacheFile>(&raw).unwrap_or_else(|_| DeviceImageCacheFile {
        version: 1,
        ttl_ms: DEVICE_IMAGE_CACHE_TTL_MS,
        entries: BTreeMap::new(),
    })
}

fn save_disk_cache(data_dir: &Path, cache: &DeviceImageCacheFile) {
    let path = cache_json_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(serialized) = serde_json::to_string_pretty(cache) {
        let _ = crate::host::atomic_file::write(&path, serialized.as_bytes());
    }
}

/// 仅检查内存与本地磁盘缓存（`interconnect-device-image-cache.json` 与 `Cache_Data`），不发起网络请求。
fn lookup_cached_device_model(
    cache: &DeviceImageCache,
    candidates: &[String],
) -> Option<CachedDeviceModelEntry> {
    if candidates.is_empty() {
        return None;
    }
    let data_dir = &cache.data_dir;
    let now_ms = now_unix_ms();

    if let Some(entry) = cache.lookup_candidates(candidates) { return Some(entry); }

    let mut disk = load_disk_cache(data_dir);
    let cache_dir = cache_data_dir(data_dir);
    for candidate in candidates {
        if let Some(mut entry) = disk.entries.get(candidate).cloned() {
            if now_ms < entry.expires_at_ms && !entry.cache_key.is_empty() {
                let raw_path = cache_dir.join(&entry.cache_key);
                let png_path = cache_dir.join(format!("{}.png", entry.cache_key));
                if let Some(usable_path) = ensure_png_alias(&raw_path, &png_path) {
                    entry.local_image_path = usable_path.to_string_lossy().into_owned();
                    crate::host::lock_policy::reset_cache(&cache.memory, "设备型号图")
                        .insert(candidate.clone(), entry.clone());
                    return Some(entry);
                }
            } else if now_ms >= entry.expires_at_ms {
                disk.entries.remove(candidate);
            }
        }
    }
    None
}

/// 解析小米 `modelinfos` 响应载荷，提取 `(model, model_code, market_name, device_type, list_url, list_off_url, detail_url, detail_off_url, full_url)`。
pub fn parse_modelinfos_response(
    body: &str,
    requested_models: &[String],
) -> Option<(
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
)> {
    let root: Value = serde_json::from_str(body.trim()).ok()?;
    let data = root.get("data")?.as_object()?;

    let mut matched_obj: Option<(&str, &serde_json::Map<String, Value>)> = None;
    for req in requested_models {
        if let Some(obj) = data.get(req).and_then(Value::as_object) {
            matched_obj = Some((req.as_str(), obj));
            break;
        }
    }
    if matched_obj.is_none() {
        for (k, v) in data {
            if let Some(obj) = v.as_object() {
                matched_obj = Some((k.as_str(), obj));
                break;
            }
        }
    }
    let (matched_key, info) = matched_obj?;

    let str_field = |key: &str| -> String {
        info.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };

    let list_image_url = str_field("listImageUrl");
    let list_offline_image_url = str_field("listOfflineImageUrl");
    let detail_image_url = str_field("detailImageUrl");
    let detail_offline_image_url = str_field("detailOfflineImageUrl");
    let full_image_url = str_field("fullImageUrl");

    let primary_url = if !list_image_url.is_empty() {
        list_image_url.clone()
    } else if !full_image_url.is_empty() {
        full_image_url.clone()
    } else if !detail_image_url.is_empty() {
        detail_image_url.clone()
    } else {
        return None;
    };

    let raw_model = str_field("model");
    let zh_model_name = info
        .get("zh_CN")
        .and_then(|v| v.get("modelName"))
        .and_then(Value::as_str)
        .or_else(|| {
            info.get("default")
                .and_then(|v| v.get("modelName"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("");

    let (model_code, market_name) = if let Some((code, mkt)) = raw_model.split_once('~') {
        (
            code.trim().to_string(),
            if !zh_model_name.is_empty() {
                zh_model_name.to_string()
            } else {
                mkt.trim().to_string()
            },
        )
    } else {
        (
            if !raw_model.is_empty() {
                raw_model.clone()
            } else {
                matched_key.to_string()
            },
            if !zh_model_name.is_empty() {
                zh_model_name.to_string()
            } else {
                matched_key.to_string()
            },
        )
    };

    let device_type = str_field("deviceType");
    let model = if !raw_model.is_empty() {
        raw_model
    } else {
        matched_key.to_string()
    };

    Some((
        model,
        model_code,
        market_name,
        device_type,
        primary_url,
        list_offline_image_url,
        detail_image_url,
        detail_offline_image_url,
        full_image_url,
    ))
}

fn fetch_and_cache_from_cloud(
    cache: Arc<DeviceImageCache>,
    candidates: &[String],
) -> Option<CachedDeviceModelEntry> {
    if candidates.is_empty() {
        return None;
    }
    let models_json = serde_json::to_string(candidates).ok()?;
    let data_dir_owned = cache.data_dir.clone();
    let candidates_owned = candidates.to_vec();
    let worker_cache = cache.clone();

    let result = crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(6))
            .build()?;
        let resp = client
            .get(MODELINFOS_API_URL)
            .query(&[("models", models_json.as_str())])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body = resp.text().await?;
        let Some((
            model,
            model_code,
            market_name,
            device_type,
            list_image_url,
            list_offline_image_url,
            detail_image_url,
            detail_offline_image_url,
            full_image_url,
        )) = parse_modelinfos_response(&body, &candidates_owned)
        else {
            return Ok(None);
        };

        let cache_key = cache_key_for_url(&list_image_url);
        let cache_dir = cache_data_dir(&data_dir_owned);
        fs::create_dir_all(&cache_dir)?;
        let raw_file_path = cache_dir.join(&cache_key);
        let png_file_path = cache_dir.join(format!("{cache_key}.png"));

        if ensure_png_alias(&raw_file_path, &png_file_path).is_none() {
            let img_resp = client.get(&list_image_url).send().await?;
            if !img_resp.status().is_success() {
                return Ok(None);
            }
            let bytes = img_resp.bytes().await?;
            if bytes.is_empty() {
                return Ok(None);
            }
            crate::host::atomic_file::write(&raw_file_path, &bytes)?;
        }

        let usable_path = ensure_png_alias(&raw_file_path, &png_file_path).unwrap_or(raw_file_path);
        let now_ms = now_unix_ms();
        let entry = CachedDeviceModelEntry {
            model,
            model_code: model_code.clone(),
            market_name: market_name.clone(),
            device_type,
            list_image_url,
            list_offline_image_url,
            detail_image_url,
            detail_offline_image_url,
            full_image_url,
            cache_key,
            local_image_path: usable_path.to_string_lossy().into_owned(),
            updated_at_ms: now_ms,
            expires_at_ms: now_ms + DEVICE_IMAGE_CACHE_TTL_MS,
        };

        // 锁本身无状态，每次进入均重新读取原子替换后的缓存文件。
        let _disk_guard = crate::host::lock_policy::reset_cache(&worker_cache.disk_lock, "设备型号图磁盘缓存");
        let mut disk = load_disk_cache(&data_dir_owned);
        let mut keys_to_store = candidates_owned.clone();
        if !model_code.is_empty() && !keys_to_store.contains(&model_code) {
            keys_to_store.push(model_code);
        }
        if !market_name.is_empty() && !keys_to_store.contains(&market_name) {
            keys_to_store.push(market_name);
        }
        for key in &keys_to_store {
            disk.entries.insert(key.clone(), entry.clone());
        }
        save_disk_cache(&data_dir_owned, &disk);

        {
            let mut mem = crate::host::lock_policy::reset_cache(&worker_cache.memory, "设备型号图");
            for key in keys_to_store {
                mem.insert(key, entry.clone());
            }
        }
        Ok::<_, anyhow::Error>(Some(entry))
    })
    .ok()
    .flatten();

    if result.is_none() {
        let now_ms = now_unix_ms();
        {
            let mut neg = crate::host::lock_policy::reset_cache(&cache.negative, "设备型号图失败冷却");
            for candidate in candidates {
                neg.insert(candidate.clone(), now_ms);
            }
        }
    }
    result
}

impl DeviceImageCache {
    /// 优先后台读取本地缓存，缺失时再访问云端；队列和并发数均有明确上限。
    pub(crate) fn request(self: &Arc<Self>, model_name: &str, market_name: &str, device_name: &str) {
        let candidates = candidate_models_for_device(model_name, market_name, device_name);
        if candidates.is_empty() || self.lookup_candidates(&candidates).is_some() { return; }
        let now = now_unix_ms();
        let actionable = {
            let mut negative = crate::host::lock_policy::reset_cache(&self.negative, "设备型号图失败冷却");
            negative.retain(|_, ts| now.saturating_sub(*ts) < NEGATIVE_CACHE_COOLDOWN_MS);
            candidates.into_iter().filter(|candidate| !negative.contains_key(candidate)).collect::<Vec<_>>()
        };
        if actionable.is_empty() { return; }
        {
            // 不清空仍有工作线程持有的任务登记，否则旧任务可能错误撤销新登记。
            let Ok(mut pending) = crate::host::lock_policy::lock_required(&self.in_flight, "设备型号图调度") else {
                return;
            };
            if pending.len().saturating_add(actionable.len()) > 64 || actionable.iter().any(|candidate| pending.contains(candidate)) { return; }
            pending.extend(actionable.iter().cloned());
        }
        let owner = Arc::downgrade(self);
        let workers = self.workers.clone();
        crate::host::async_rt::spawn(async move {
            let Ok(_permit) = workers.acquire_owned().await else { return; };
            let Some(cache) = owner.upgrade() else { return; };
            let worker = cache.clone();
            let candidates = actionable.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _heavy = crate::host::memory::begin_heavy_work("device_image_cache_fetch");
                if lookup_cached_device_model(&worker, &candidates).is_none() {
                    let _ = fetch_and_cache_from_cloud(worker, &candidates);
                }
            }).await;
            let Ok(mut pending) = crate::host::lock_policy::lock_required(&cache.in_flight, "设备型号图调度") else {
                return;
            };
            for candidate in actionable { pending.remove(&candidate); }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_canvas_centers_portrait_and_landscape_images_without_stretching() {
        let dir = std::env::temp_dir().join(format!("device-canvas-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        for (w, h, x_range, y_range) in [(200, 100, 0..60, 16..46), (100, 200, 14..45, 0..62)] {
            let source = dir.join(format!("fixture-{w}_0.png"));
            image::RgbaImage::from_pixel(w, h, image::Rgba([100, 150, 200, 255]))
                .save(&source)
                .unwrap();
            let path = ensure_exact_canvas_png(&source, 60, 62);
            let canvas = image::open(&path).unwrap().into_rgba8();
            assert_eq!(canvas.dimensions(), (60, 62));
            for (x, y, pixel) in canvas.enumerate_pixels() {
                assert_eq!(pixel[3] > 0, x_range.contains(&x) && y_range.contains(&y));
            }
            assert_eq!(ensure_exact_canvas_png(&path, 60, 62), path);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_cache_memory_is_local_to_instance_and_expires() {
        let first = DeviceImageCache::new(Path::new("fixture-one"));
        let second = DeviceImageCache::new(Path::new("fixture-two"));
        let now = now_unix_ms();
        let entry = CachedDeviceModelEntry {
            model: "fixture-model".into(),
            model_code: String::new(),
            market_name: String::new(),
            device_type: String::new(),
            list_image_url: String::new(),
            list_offline_image_url: String::new(),
            detail_image_url: String::new(),
            detail_offline_image_url: String::new(),
            full_image_url: String::new(),
            cache_key: "fixture-key".into(),
            local_image_path: "fixture-image.png".into(),
            updated_at_ms: now,
            expires_at_ms: i64::MAX,
        };
        first.memory.lock().unwrap().insert(entry.model.clone(), entry.clone());
        assert_eq!(first.lookup(&entry.model, "", ""), Some(entry.clone()));
        assert_eq!(second.lookup(&entry.model, "", ""), None);
        first.memory.lock().unwrap().get_mut(&entry.model).unwrap().expires_at_ms = 0;
        assert_eq!(first.lookup(&entry.model, "", ""), None);
    }

    #[test]
    fn image_cache_refuses_new_work_when_pending_queue_is_full() {
        let cache = DeviceImageCache::new(Path::new("fixture-cache"));
        cache.in_flight.lock().unwrap().extend((0..64).map(|i| format!("fixture-{i}")));
        cache.request("fixture-next", "", "");
        let pending = cache.in_flight.lock().unwrap();
        assert_eq!(pending.len(), 64);
        assert!(!pending.contains("fixture-next"));
    }
}
