//! Source application icons from Xiaomi's public app detail pages. Only package
//! names are looked up; notification text and account credentials are not sent.
//! Downloads run outside the UI and notification delivery paths.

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

#[derive(Default)]
struct Lookups {
    active: usize,
    // None means in flight; Some(deadline) is a negative-cache entry.
    pending: HashMap<String, Option<Instant>>,
}

pub struct AppIconCache {
    directory: PathBuf,
    lookups: Mutex<Lookups>,
    network_enabled: AtomicBool,
}

impl AppIconCache {
    pub fn new(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            directory: data_dir.join("Cache/app-icons"),
            lookups: Mutex::new(Lookups::default()),
            network_enabled: AtomicBool::new(true),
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

    /// Returns a local icon immediately and schedules one bounded background
    /// refresh if needed. A stale icon remains usable while offline.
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
            let mut lookups = self.lookups.lock().unwrap();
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
        let mut lookups = self.lookups.lock().unwrap();
        lookups.active = lookups.active.saturating_sub(1);
        if success {
            lookups.pending.remove(package);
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

// Deliberately only read image attributes, not URLs inside scripts, links or
// app descriptions. The detail page's first app-CDN image is its app icon.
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
    crate::runtime::async_rt::block_on_borrowed(async {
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

fn write_icon(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?.thumbnail(96, 96);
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
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

