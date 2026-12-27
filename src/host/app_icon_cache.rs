//! 从小米应用商店公开详情页拉取通知来源应用图标；仅查询包名，不上传通知文本或账号凭据。
//! 下载任务在独立后台线程执行，不阻塞 UI 与通知投递路径。

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context};
use sha2::{Digest, Sha256};

const CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const FAILURE_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const MAX_WORKERS: usize = 4;
const MAX_DOWNLOAD: usize = 2 * 1024 * 1024;
const ICON_SIZE_PX: u32 = 96;

#[derive(Default)]
struct Lookups {
    active: usize,
    // `None` 表示下载中；`Some(deadline)` 为失败后的负缓存截止时间。
    pending: HashMap<String, Option<Instant>>,
}

pub struct AppIconCache {
    directory: PathBuf,
    lookups: Mutex<Lookups>,
    network_enabled: AtomicBool,
    on_ready: Box<dyn Fn() + Send + Sync>,
}

impl AppIconCache {
    /// 图标成功落盘后通知使用方重新解析路径，回调不持有下载队列锁。
    pub fn new(data_dir: &Path, on_ready: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            directory: data_dir.join("Cache/app-icons"),
            lookups: Mutex::new(Lookups::default()),
            network_enabled: AtomicBool::new(true),
            on_ready: Box::new(on_ready),
        })
    }


    fn path(&self, package: &str) -> Option<PathBuf> {
        valid_package_name(package).then(|| {
            self.directory.join(format!(
                "{}.png",
                hex::encode(Sha256::digest(package.as_bytes()))
            ))
        })
    }

    /// 将手机直接回传的应用图标字节（例如最近任务响应）解码并原子落盘到本地图标缓存。
    pub fn store_bytes(self: &Arc<Self>, package: &str, bytes: &[u8]) -> Option<PathBuf> {
        let _heavy = crate::host::memory::begin_heavy_work("app_icon_store_bytes");
        if bytes.is_empty() || bytes.len() > MAX_DOWNLOAD {
            return None;
        }
        let path = self.path(package)?;
        if write_icon(&path, bytes).is_err() {
            return None;
        }
        if let Ok(mut lookups) =
            crate::host::lock_policy::lock_required(&self.lookups, "应用图标调度")
        {
            lookups.pending.remove(package);
        }
        Some(path)
    }

    /// 立即返回本地已缓存的图标路径，并在需要时调度有界后台刷新；离线时过期的旧图标仍可继续使用。
    pub fn resolve(self: &Arc<Self>, package: &str) -> Option<PathBuf> {
        let path = self.path(package)?;
        let metadata = std::fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_DOWNLOAD as u64);
        let cached = metadata.as_ref().map(|_| path.clone());
        let fresh = metadata
            .and_then(|m| m.modified().ok())
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age < CACHE_TTL);
        if fresh || !self.network_enabled.load(Ordering::Acquire) {
            return cached;
        }
        {
            // 活跃工作线程计数不可无条件重置；调度状态受损时仅使用磁盘缓存。
            let Ok(mut lookups) = crate::host::lock_policy::lock_required(&self.lookups, "应用图标调度") else {
                return cached;
            };
            let now = Instant::now();
            if lookups.active >= MAX_WORKERS
                || lookups
                    .pending
                    .get(package)
                    .is_some_and(|entry| entry.is_none_or(|deadline| deadline > now))
            {
                return cached;
            }
            lookups
                .pending
                .retain(|_, entry| entry.is_none_or(|deadline| deadline > now));
            lookups.pending.insert(package.to_owned(), None);
            lookups.active += 1;
        }
        let cache = self.clone();
        let package = package.to_owned();
        let worker_package = package.clone();
        if std::thread::Builder::new().name("notification-app-icon".into()).spawn(move || {
            let _heavy = crate::host::memory::begin_heavy_work("app_icon_cache_fetch");
            let result = download_icon(&worker_package).and_then(|bytes| write_icon(&path, &bytes));
            if result.is_err() {
                tracing::debug!(package = %worker_package, "Source application icon unavailable; retaining fallback");
            }
            cache.finish_lookup(&worker_package, result.is_ok());
        }).is_err() {
            self.finish_lookup(&package, false);
        }
        cached
    }

    fn finish_lookup(&self, package: &str, success: bool) {
        let Ok(mut lookups) = crate::host::lock_policy::lock_required(&self.lookups, "应用图标调度") else {
            return;
        };
        lookups.active = lookups.active.saturating_sub(1);
        if success {
            lookups.pending.remove(package);
            drop(lookups);
            (self.on_ready)();
        } else {
            lookups
                .pending
                .insert(package.to_owned(), Some(Instant::now() + FAILURE_COOLDOWN));
        }
    }
}

fn valid_package_name(package: &str) -> bool {
    !package.is_empty()
        && package.len() <= 240
        && package.contains('.')
        && package.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn icon_url(value: &str) -> Option<reqwest::Url> {
    let value = value.trim().replace("&amp;", "&");
    let absolute = if value.starts_with("//") {
        format!("https:{value}")
    } else {
        value
    };
    let mut url = reqwest::Url::parse(&absolute).ok()?;
    if url.host_str()? != "file.market.xiaomi.com"
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !url.path().starts_with("/thumbnail/")
    {
        return None;
    }
    url.set_scheme("https").ok()?;
    Some(url)
}

// 仅解析 `<img>` 标签的图片属性，忽略脚本、超链接或应用描述中的 URL；详情页首个应用 CDN 图片即应用图标。
fn parse_icon_url(html: &str) -> Option<reqwest::Url> {
    for element in html.split('<') {
        let tag = element.split('>').next()?;
        let Some(rest) = tag
            .strip_prefix("img")
            .filter(|rest| rest.starts_with(char::is_whitespace))
        else {
            continue;
        };
        let mut remaining = rest.trim_start();
        while !remaining.is_empty() {
            let end = remaining
                .find(|c: char| c == '=' || c.is_ascii_whitespace())
                .unwrap_or(remaining.len());
            let name = &remaining[..end];
            remaining = remaining[end..].trim_start();
            if !remaining.starts_with('=') {
                if remaining.is_empty() {
                    break;
                }
                continue;
            }
            remaining = remaining[1..].trim_start();
            let (value, rest) =
                if let Some(quote) = remaining.chars().next().filter(|c| *c == '\'' || *c == '"') {
                    let Some(end) = remaining[1..].find(quote) else {
                        break;
                    };
                    (&remaining[1..end + 1], &remaining[end + 2..])
                } else {
                    let end = remaining
                        .find(char::is_whitespace)
                        .unwrap_or(remaining.len());
                    (&remaining[..end], &remaining[end..])
                };
            remaining = rest.trim_start();
            if matches!(name, "src" | "data-src") {
                if let Some(url) = icon_url(value) {
                    return Some(url);
                }
            }
        }
    }
    None
}

async fn bounded_body(response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut response = response.error_for_status()?;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_DOWNLOAD as u64)
    {
        bail!("application icon response is too large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > MAX_DOWNLOAD {
            bail!("application icon response is too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn download_icon(package: &str) -> anyhow::Result<Vec<u8>> {
    crate::host::async_rt::block_on_borrowed(async {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(6))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 3 {
                    return attempt.stop();
                }
                if attempt.url().scheme() == "https"
                    && matches!(
                        attempt.url().host_str(),
                        Some("app.mi.com" | "file.market.xiaomi.com")
                    )
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .user_agent("Xiaomi-Interconnect/0.1 (application icons)")
            .build()?;
        let page = bounded_body(
            client
                .get("https://app.mi.com/details")
                .query(&[("id", package)])
                .send()
                .await?,
        )
        .await?;
        let page = std::str::from_utf8(&page).context("application detail HTML is not UTF-8")?;
        let icon = parse_icon_url(page).context("application icon not found")?;
        bounded_body(client.get(icon).send().await?).await
    })
}

fn icon_limits(max_side_px: u32) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_side_px);
    limits.max_image_height = Some(max_side_px);
    limits.max_alloc = Some(16 * 1024 * 1024);
    limits
}

fn write_icon(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(icon_limits(1024));
    let image = reader.decode()?.thumbnail(ICON_SIZE_PX, ICON_SIZE_PX);
    write_png(path, &image, None)
}

/// 系统通知不经过 GPUI 裁剪。按原图修改时间复用圆角副本，保留其他视图共用的原图。
pub(super) fn rounded_notification_icon(path: &Path) -> anyhow::Result<PathBuf> {
    let target = path.with_extension("rounded.png");
    let file = std::fs::File::open(path)?;
    let source = file.metadata()?;
    let modified = source.modified()?;
    if std::fs::metadata(&target)
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.modified().ok() == Some(modified))
    {
        return Ok(target);
    }
    if source.len() > MAX_DOWNLOAD as u64 {
        bail!("cached application icon is too large");
    }
    let mut reader =
        image::ImageReader::with_format(std::io::BufReader::new(file), image::ImageFormat::Png);
    reader.limits(icon_limits(ICON_SIZE_PX));
    let mut icon = reader.decode()?.into_rgba8();
    let (width, height) = icon.dimensions();
    // 对齐通知卡片 40 像素图标的 10 像素圆角。按像素中心计算覆盖率，保留原有透明度。
    let radius = width.min(height) as f32 / 4.0;
    for (x, y, pixel) in icon.enumerate_pixels_mut() {
        let dx = (radius - x.min(width - 1 - x) as f32 - 0.5).max(0.0);
        let dy = (radius - y.min(height - 1 - y) as f32 - 0.5).max(0.0);
        let coverage = (radius + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
        pixel[3] = (f32::from(pixel[3]) * coverage).round() as u8;
    }
    write_png(&target, &icon.into(), Some(modified))?;
    Ok(target)
}

fn write_png(
    path: &Path,
    image: &image::DynamicImage,
    modified: Option<SystemTime>,
) -> anyhow::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png)?;
    std::fs::create_dir_all(path.parent().context("icon cache has no directory")?)?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> anyhow::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&temporary)?;
        file.write_all(png.get_ref())?;
        // 与内容一起原子发布来源时间，避免并发刷新后把旧图误认为最新副本。
        if let Some(modified) = modified {
            file.set_modified(modified)?;
        }
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_bytes_caches_valid_png_and_rejects_invalid_input() {
        let dir = std::env::temp_dir().join(format!("app-icon-cache-{}", uuid::Uuid::new_v4()));
        let cache = AppIconCache::new(&dir, || {});
        cache.network_enabled.store(false, Ordering::Release);

        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            4,
            image::Rgba([0x22, 0x66, 0xEE, 0xFF]),
        ));
        let mut png = Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();

        let stored = cache
            .store_bytes("com.example.recent", png.get_ref())
            .expect("valid png should be stored");
        assert!(stored.is_file());
        assert_eq!(cache.resolve("com.example.recent"), Some(stored));
        assert!(cache.store_bytes("invalid-pkg", png.get_ref()).is_none());
        assert!(cache.store_bytes("com.example.bad", b"not-an-image").is_none());

        let _ = std::fs::remove_dir_all(dir);
    }
}

