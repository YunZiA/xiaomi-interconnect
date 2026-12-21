//! Xiaomi cloud device model image lookup and 30-day local disk cache.
//!
//! When a Xiaomi phone/tablet connects or appears in the same-account device
//! list, we query Xiaomi's model metadata endpoint:
//! `https://api.device.xiaomi.net/modelinfos?models=["DEMO17MODEL","Xiaomi 17"]`
//!
//! - URL mappings are persisted in `<data_dir>/interconnect/interconnect-device-image-cache.json`
//!   with a 30-day TTL (`720 * 60 * 60 * 1000` ms).
//! - Downloaded PNG binaries are stored under `<data_dir>/Cache/Cache_Data/<16_hex>_0`
//!   (plus a `.png` sibling for extension-sensitive image decoders) so subsequent
//!   launches read directly from local cache without network requests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MODELINFOS_API_URL: &str = "https://api.device.xiaomi.net/modelinfos";
/// 30 days in milliseconds (`720 * 60 * 60 * 1000` ms).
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

impl CachedDeviceModelEntry {
    pub fn is_valid_at(&self, now_ms: i64) -> bool {
        if now_ms >= self.expires_at_ms {
            return false;
        }
        if self.local_image_path.is_empty() {
            return false;
        }
        Path::new(&self.local_image_path).is_file()
    }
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

static MEMORY_CACHE: Mutex<BTreeMap<String, CachedDeviceModelEntry>> = Mutex::new(BTreeMap::new());
static NEGATIVE_CACHE: Mutex<BTreeMap<String, i64>> = Mutex::new(BTreeMap::new());
static IN_FLIGHT_MODELS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn cache_json_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_JSON_REL_PATH)
}

pub fn cache_data_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_DATA_REL_DIR)
}

/// Computes the HyperConnect-style cache key `<16_hex_sha256>_0` for a CDN image URL.
pub fn cache_key_for_url(url: &str) -> String {
    let digest = Sha256::digest(url.trim().as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}_0",
        digest[0],
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
        digest[6],
        digest[7]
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
            | "pc"
            | "unknown"
            | "xiaomi_unknown"
            | "xiaomi_phone"
            | "xiaomi_pad"
            | "xiaomi_pc"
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

/// Extracts ordered candidate model identifiers (e.g. `["DEMO17MODEL", "Xiaomi 17"]`)
/// from a device's reported `model_name`, `market_name`, and `device_name`.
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

    // Premultiply RGB by Alpha before Lanczos3 convolution so transparent background
    // pixels (0,0,0,0) never bleed dark fringes into the phone's titanium bezel.
    for pixel in cropped.pixels_mut() {
        let a = u16::from(pixel[3]);
        pixel[0] = ((u16::from(pixel[0]) * a + 127) / 255) as u8;
        pixel[1] = ((u16::from(pixel[1]) * a + 127) / 255) as u8;
        pixel[2] = ((u16::from(pixel[2]) * a + 127) / 255) as u8;
    }

    let mut phone_w =
        ((u64::from(cw) * u64::from(canvas_h) + u64::from(ch) / 2) / u64::from(ch)).max(1) as u32;
    phone_w = phone_w.min(canvas_w);
    if (canvas_w - phone_w) % 2 != 0 && phone_w < canvas_w {
        phone_w += 1;
    }

    let mut resized = image::imageops::resize(
        &cropped,
        phone_w,
        canvas_h,
        image::imageops::FilterType::Lanczos3,
    );

    // Un-premultiply back to straight RGBA for PNG storage.
    for pixel in resized.pixels_mut() {
        let a = u16::from(pixel[3]);
        if a > 0 && a < 255 {
            pixel[0] = ((u16::from(pixel[0]) * 255 + a / 2) / a).min(255) as u8;
            pixel[1] = ((u16::from(pixel[1]) * 255 + a / 2) / a).min(255) as u8;
            pixel[2] = ((u16::from(pixel[2]) * 255 + a / 2) / a).min(255) as u8;
        }
    }

    let mut canvas = image::RgbaImage::new(canvas_w, canvas_h);
    let x_offset = (canvas_w - phone_w) / 2;
    image::imageops::replace(&mut canvas, &resized, i64::from(x_offset), 0);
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

/// Generates (or returns if already cached) a 1:1 pixel-exact PNG canvas of `canvas_w × canvas_h`
/// using premultiplied Lanczos3 downsampling from the pristine raw CDN image `<cache_key>`.
pub fn ensure_exact_canvas_png(
    cached_or_raw_path: &Path,
    canvas_w: u32,
    canvas_h: u32,
) -> PathBuf {
    static CANVAS_MEM_CACHE: Mutex<BTreeMap<(PathBuf, u32, u32), PathBuf>> =
        Mutex::new(BTreeMap::new());
    let cache_key = (cached_or_raw_path.to_path_buf(), canvas_w, canvas_h);
    if let Ok(guard) = CANVAS_MEM_CACHE.lock() {
        if let Some(hit) = guard.get(&cache_key) {
            return hit.clone();
        }
    }
    let raw_file = raw_cache_file_from_any_path(cached_or_raw_path);
    let base_name = raw_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("device");
    let target_file = raw_file.with_file_name(format!("{base_name}_c{canvas_w}x{canvas_h}.png"));
    if target_file.is_file() {
        if let Ok(mut guard) = CANVAS_MEM_CACHE.lock() {
            guard.insert(cache_key, target_file.clone());
        }
        return target_file;
    }
    let source = if raw_file.is_file() {
        &raw_file
    } else {
        cached_or_raw_path
    };
    if let Ok(bytes) = fs::read(source) {
        if write_exact_canvas_lanczos_png(&bytes, canvas_w, canvas_h, &target_file) {
            if let Ok(mut guard) = CANVAS_MEM_CACHE.lock() {
                guard.insert(cache_key, target_file.clone());
            }
            return target_file;
        }
    }
    cached_or_raw_path.to_path_buf()
}

/// Generates (or returns if already cached) a 1:1 pixel-exact circular avatar PNG of `diameter_px × diameter_px`
/// using Lanczos3 downsampling and an anti-aliased circular alpha mask so GPUI's 1-mip texture sampler
/// renders a razor-sharp circular avatar with zero mipmap aliasing or square corners.
pub fn ensure_circular_avatar_png(raw_avatar_path: &Path, diameter_px: u32) -> PathBuf {
    static AVATAR_MEM_CACHE: Mutex<BTreeMap<(PathBuf, u32), PathBuf>> =
        Mutex::new(BTreeMap::new());
    let d = diameter_px.max(16);
    let cache_key = (raw_avatar_path.to_path_buf(), d);
    if let Ok(guard) = AVATAR_MEM_CACHE.lock() {
        if let Some(hit) = guard.get(&cache_key) {
            return hit.clone();
        }
    }
    let stem = raw_avatar_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("avatar");
    let target_file = raw_avatar_path.with_file_name(format!("{stem}_circle_v3_{d}.png"));
    if target_file.is_file() {
        if let Ok(mut guard) = AVATAR_MEM_CACHE.lock() {
            guard.insert(cache_key, target_file.clone());
        }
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
    let resized =
        image::imageops::resize(&cropped, d, d, image::imageops::FilterType::Lanczos3);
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
        if let Ok(mut guard) = AVATAR_MEM_CACHE.lock() {
            guard.insert(cache_key, target_file.clone());
        }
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
        let _ = fs::write(&path, serialized);
    }
}

/// Checks memory and local disk cache (`interconnect-device-image-cache.json` + `Cache_Data`)
/// without making any network requests.
pub fn lookup_cached_device_model(
    data_dir: &Path,
    model_name: &str,
    market_name: &str,
    device_name: &str,
) -> Option<CachedDeviceModelEntry> {
    let candidates = candidate_models_for_device(model_name, market_name, device_name);
    if candidates.is_empty() {
        return None;
    }
    let now_ms = now_unix_ms();

    if let Ok(mem) = MEMORY_CACHE.lock() {
        for candidate in &candidates {
            if let Some(entry) = mem.get(candidate) {
                if entry.is_valid_at(now_ms) {
                    return Some(entry.clone());
                }
            }
        }
    }

    let mut disk = load_disk_cache(data_dir);
    let cache_dir = cache_data_dir(data_dir);
    for candidate in &candidates {
        if let Some(mut entry) = disk.entries.get(candidate).cloned() {
            if now_ms < entry.expires_at_ms && !entry.cache_key.is_empty() {
                let raw_path = cache_dir.join(&entry.cache_key);
                let png_path = cache_dir.join(format!("{}.png", entry.cache_key));
                if let Some(usable_path) = ensure_png_alias(&raw_path, &png_path) {
                    entry.local_image_path = usable_path.to_string_lossy().into_owned();
                    if let Ok(mut mem) = MEMORY_CACHE.lock() {
                        mem.insert(candidate.clone(), entry.clone());
                    }
                    return Some(entry);
                }
            } else if now_ms >= entry.expires_at_ms {
                disk.entries.remove(candidate);
            }
        }
    }
    None
}

/// Parses Xiaomi's `modelinfos` response payload and extracts `(model, model_code, market_name, device_type, list_url, list_off_url, detail_url, detail_off_url, full_url)`.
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

    let mut matched_obj: Option<(&str, & serde_json::Map<String, Value>)> = None;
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
    data_dir: &Path,
    candidates: &[String],
) -> Option<CachedDeviceModelEntry> {
    if candidates.is_empty() {
        return None;
    }
    let models_json = serde_json::to_string(candidates).ok()?;
    let data_dir_owned = data_dir.to_path_buf();
    let candidates_owned = candidates.to_vec();

    let result = std::thread::spawn(move || -> anyhow::Result<Option<CachedDeviceModelEntry>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let client = reqwest::Client::builder()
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
                fs::write(&raw_file_path, &bytes)?;
            }

            let usable_path = ensure_png_alias(&raw_file_path, &png_file_path)
                .unwrap_or(raw_file_path);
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

            if let Ok(mut mem) = MEMORY_CACHE.lock() {
                for key in keys_to_store {
                    mem.insert(key, entry.clone());
                }
            }
            Ok(Some(entry))
        })
    })
    .join()
    .ok()
    .and_then(Result::ok)
    .flatten();

    if result.is_none() {
        let now_ms = now_unix_ms();
        if let Ok(mut neg) = NEGATIVE_CACHE.lock() {
            for candidate in candidates {
                neg.insert(candidate.clone(), now_ms);
            }
        }
    }
    result
}

/// Resolves a device's model metadata and cached local image path.
///
/// - Always checks the 30-day local cache (`interconnect-device-image-cache.json` + `Cache_Data`) first.
/// - On cache miss:
///   - If `blocking` is `true`, queries `https://api.device.xiaomi.net/modelinfos?models=[...]`,
///     downloads the CDN PNG into `Cache/Cache_Data/<hash>_0`, persists the JSON mapping, and returns it.
///   - If `blocking` is `false`, triggers a deduplicated background fetch so the caller never blocks.
pub fn resolve_or_fetch_device_model(
    data_dir: &Path,
    model_name: &str,
    market_name: &str,
    device_name: &str,
    blocking: bool,
) -> Option<CachedDeviceModelEntry> {
    if let Some(cached) = lookup_cached_device_model(data_dir, model_name, market_name, device_name)
    {
        return Some(cached);
    }

    let candidates = candidate_models_for_device(model_name, market_name, device_name);
    if candidates.is_empty() {
        return None;
    }

    let now_ms = now_unix_ms();
    let actionable: Vec<String> = if let Ok(neg) = NEGATIVE_CACHE.lock() {
        candidates
            .into_iter()
            .filter(|c| {
                neg.get(c)
                    .is_none_or(|ts| now_ms.saturating_sub(*ts) >= NEGATIVE_CACHE_COOLDOWN_MS)
            })
            .collect()
    } else {
        candidates
    };
    if actionable.is_empty() {
        return None;
    }

    if blocking {
        return fetch_and_cache_from_cloud(data_dir, &actionable);
    }

    let should_spawn = if let Ok(mut inflight) = IN_FLIGHT_MODELS.lock() {
        if actionable.iter().any(|c| inflight.contains(c)) {
            false
        } else {
            for c in &actionable {
                inflight.insert(c.clone());
            }
            true
        }
    } else {
        false
    };

    if should_spawn {
        let data_dir_owned = data_dir.to_path_buf();
        std::thread::spawn(move || {
            let _ = fetch_and_cache_from_cloud(&data_dir_owned, &actionable);
            if let Ok(mut inflight) = IN_FLIGHT_MODELS.lock() {
                for c in &actionable {
                    inflight.remove(c);
                }
            }
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_candidate_models_from_device_fields() {
        let models = candidate_models_for_device(
            "DEMO17MODEL",
            "Xiaomi 17",
            "DemoDev1 Xiaomi 17",
        );
        assert_eq!(models, vec!["DEMO17MODEL", "Xiaomi 17"]);

        let from_name_only = candidate_models_for_device("", "", "DemoDev2 Xiaomi 13");
        assert_eq!(from_name_only, vec!["Xiaomi 13"]);
    }

    #[test]
    fn parses_xiaomi_cloud_modelinfos_payload_and_computes_cache_key() {
        let sample = r#"{
            "result": "ok",
            "code": 0,
            "data": {
                "DEMO17MODEL": {
                    "deviceType": "MI_PHONE",
                    "default": {"modelName": "Xiaomi 17", "deviceName": "Mi phone"},
                    "zh_CN": {"modelName": "Xiaomi 17", "deviceName": "小米手机"},
                    "detailImageUrl": "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_detail.png",
                    "fullImageUrl": "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17.png",
                    "listImageUrl": "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_list.png",
                    "listOfflineImageUrl": "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_offlist.png",
                    "detailOfflineImageUrl": "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_offdetail.png",
                    "model": "DEMO17MODEL~Xiaomi 17"
                }
            }
        }"#;
        let requested = vec!["DEMO17MODEL".to_string(), "Xiaomi 17".to_string()];
        let parsed = parse_modelinfos_response(sample, &requested).expect("valid modelinfos");
        assert_eq!(parsed.0, "DEMO17MODEL~Xiaomi 17");
        assert_eq!(parsed.1, "DEMO17MODEL");
        assert_eq!(parsed.2, "Xiaomi 17");
        assert_eq!(parsed.3, "MI_PHONE");
        assert_eq!(
            parsed.4,
            "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_list.png"
        );
        let key = cache_key_for_url(&parsed.4);
        assert!(key.ends_with("_0"));
        assert_eq!(key.len(), 18);
    }

    #[test]
    fn persists_and_reloads_30_day_disk_cache_without_network() {
        let temp_dir = std::env::temp_dir().join(format!(
            "cs-img-cache-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let cache_dir = cache_data_dir(&temp_dir);
        fs::create_dir_all(&cache_dir).unwrap();

        let url = "https://cdn.cnbj1.fds.api.mi-img.com/device-model-img/P2_17_list.png";
        let key = cache_key_for_url(url);
        let raw_file = cache_dir.join(&key);
        fs::write(&raw_file, b"\x89PNG\r\n\x1a\nfakepng").unwrap();

        let now = now_unix_ms();
        let entry = CachedDeviceModelEntry {
            model: "DEMO17MODEL~Xiaomi 17".to_string(),
            model_code: "DEMO17MODEL".to_string(),
            market_name: "Xiaomi 17".to_string(),
            device_type: "MI_PHONE".to_string(),
            list_image_url: url.to_string(),
            list_offline_image_url: String::new(),
            detail_image_url: String::new(),
            detail_offline_image_url: String::new(),
            full_image_url: String::new(),
            cache_key: key.clone(),
            local_image_path: raw_file.to_string_lossy().into_owned(),
            updated_at_ms: now,
            expires_at_ms: now + DEVICE_IMAGE_CACHE_TTL_MS,
        };

        let mut disk = DeviceImageCacheFile {
            version: 1,
            ttl_ms: DEVICE_IMAGE_CACHE_TTL_MS,
            entries: BTreeMap::new(),
        };
        disk.entries.insert("DEMO17MODEL".to_string(), entry);
        save_disk_cache(&temp_dir, &disk);

        assert!(cache_json_path(&temp_dir).is_file());
        let loaded = lookup_cached_device_model(&temp_dir, "DEMO17MODEL", "", "")
            .expect("should hit disk cache");
        assert_eq!(loaded.model_code, "DEMO17MODEL");
        assert_eq!(loaded.market_name, "Xiaomi 17");
        assert!(Path::new(&loaded.local_image_path).is_file());

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
