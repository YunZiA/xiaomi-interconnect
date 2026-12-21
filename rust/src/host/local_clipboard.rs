//! Clipboard monitor module
//!
//! Provides a thread-safe system clipboard monitor with content-addressed
//! deduplication, timed suppression for remote writes, and SHA-256-based
//! hashing stable across restarts.
//!
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Re-decoding an unchanged Linux image clipboard on every UI tick creates a
/// full RGBA allocation each time. Text polling remains responsive, while an
/// image clipboard is sampled at this bounded interval until it changes.
///
/// The Flutter event pump runs every two seconds. Matching that cadence avoids
/// repeatedly allocating multi-megabyte RGBA buffers while still detecting a
/// changed clipboard on the next fallback poll or owner-change notification.
const IMAGE_CLIPBOARD_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

// X11 selections remain owned only while the backend connection is alive.
// Direct protocol entry points do not own a ClipboardMonitor, so retain their
// writer here instead of dropping it immediately after set_text().
static DIRECT_CLIPBOARD_BACKEND: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();

/// RGBA clipboard image returned by the platform backend.
#[derive(Debug, Clone)]
pub struct ClipboardImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Clipboard change event.
#[derive(Debug, Clone)]
pub struct ClipboardEvent {
    pub text: Option<String>,
    pub image: Option<ClipboardImage>,
    pub mime_type: String,
    pub timestamp_ms: i64,
    /// Content hash for deduplication (truncated SHA-256).
    pub content_hash: u64,
}

/// Thread-safe clipboard monitor.
///
/// Holds a long-lived `arboard::Clipboard` backend to avoid repeated
/// connection overhead.  Polls the system clipboard, suppressing
/// duplicate content and writes originating from this process.
pub struct ClipboardMonitor {
    /// Dedup hash for text content.
    text_hash: Mutex<Option<u64>>,

    /// Dedup hash for image content.
    image_hash: Mutex<Option<u64>>,

    /// Last successful image read, used to avoid repeatedly decoding the same
    /// high-resolution clipboard payload.
    last_image_probe: Mutex<Option<Instant>>,

    /// Short blanket suppression for image representations written from a
    /// remote event. Some Linux backends round-trip RGBA through a different
    /// alpha/channel representation, so a hash-only suppression can mistake
    /// the same image for a new local copy and echo it back to the phone.
    image_suppression_until: Mutex<Option<Instant>>,

    /// Long-lived system clipboard backend (lazily initialised).
    backend: Mutex<Option<arboard::Clipboard>>,

    /// Suppression: timestamp until which a specific hash is suppressed.
    suppression_until: Mutex<Option<Instant>>,

    /// Suppression: the hash being suppressed.
    suppressed_hash: Mutex<Option<u64>>,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self {
            text_hash: Mutex::new(None),
            image_hash: Mutex::new(None),
            last_image_probe: Mutex::new(None),
            image_suppression_until: Mutex::new(None),
            backend: Mutex::new(None),
            suppression_until: Mutex::new(None),
            suppressed_hash: Mutex::new(None),
        }
    }

    // ── backend access ──────────────────────────────────────────────────

    /// Re-create the clipboard backend (e.g. after display server restart).
    pub fn reconnect(&self) {
        if let Ok(mut guard) = self.backend.lock() {
            *guard = arboard::Clipboard::new().ok();
        }
    }

    /// Snapshot the clipboard that already exists when the application
    /// starts, without reporting it as a new local copy action.
    ///
    /// Clipboard managers commonly retain the last image after its original
    /// owner exits. Treating that retained value as new on every autostart
    /// creates a local duplicate of the most recent Xiaomi record and can hide
    /// its source-device label in history.
    pub fn prime(&self) {
        let Ok(mut backend_guard) = self.backend.lock() else {
            return;
        };
        if backend_guard.is_none() {
            *backend_guard = arboard::Clipboard::new().ok();
        }
        let Some(backend) = backend_guard.as_mut() else {
            return;
        };

        let now = Instant::now();
        if let Ok(image) = backend.get_image() {
            let expected_len = image
                .width
                .checked_mul(image.height)
                .and_then(|pixels| pixels.checked_mul(4));
            if image.width > 0
                && image.height > 0
                && expected_len == Some(image.bytes.len())
                && image.bytes.len() <= 64 * 1024 * 1024
            {
                if let Ok(mut g) = self.image_hash.lock() {
                    *g = Some(truncated_sha256(&image.bytes));
                }
                if let Ok(mut g) = self.last_image_probe.lock() {
                    *g = Some(now);
                }
                if let Ok(mut g) = self.text_hash.lock() {
                    *g = backend
                        .get_text()
                        .ok()
                        .filter(|t| !t.is_empty())
                        .map(|t| truncated_sha256(t.as_bytes()));
                }
                return;
            }
        }

        *self.last_image_probe.lock().unwrap() = None;
        if let Ok(text) = backend.get_text() {
            if !text.is_empty() {
                *self.text_hash.lock().unwrap() = Some(truncated_sha256(text.as_bytes()));
            }
        }
    }

    // ── poll ────────────────────────────────────────────────────────────

    /// Poll the system clipboard for new content.
    ///
    /// Returns `Some(event)` when new text or image content is available. Returns `None`
    /// when the content hasn't changed, is suppressed, or the backend
    /// is unavailable.
    ///
    pub fn poll(&self) -> Option<ClipboardEvent> {
        // Lazily initialise or retrieve the long-lived backend.
        let mut backend_guard = self.backend.lock().ok()?;
        if backend_guard.is_none() {
            *backend_guard = arboard::Clipboard::new().ok();
        }
        let backend = backend_guard.as_mut()?;

        // ── check suppression ───────────────────────────────────────
        {
            let until = *self.suppression_until.lock().unwrap();
            if until.is_some_and(|deadline| Instant::now() >= deadline) {
                // Suppression is content-specific. Only clear expired state
                // here; a different local clipboard value must still be
                // observable immediately during the suppression window.
                *self.suppression_until.lock().unwrap() = None;
                *self.suppressed_hash.lock().unwrap() = None;
            }
        }

        // ── image ───────────────────────────────────────────────────
        // Prefer the image representation when a clipboard owner exposes
        // both image bytes and a text/HTML fallback. Otherwise one copy action
        // would be recorded and sent twice with different MIME types.
        let image_probe_time = Instant::now();
        if self.image_probe_due(image_probe_time) {
            if let Ok(image) = backend.get_image() {
                *self.last_image_probe.lock().unwrap() = Some(image_probe_time);
                let expected_len = image
                    .width
                    .checked_mul(image.height)
                    .and_then(|p| p.checked_mul(4));
                if let Some(expected_len) = expected_len {
                    if image.width > 0
                        && image.height > 0
                        && expected_len > 0
                        && expected_len <= 64 * 1024 * 1024
                        && image.bytes.len() == expected_len
                    {
                        let hash = truncated_sha256(&image.bytes);
                        let suppression_until =
                            self.image_suppression_until.lock().ok().and_then(|g| *g);
                        let companion_text_hash = backend
                            .get_text()
                            .ok()
                            .filter(|t| !t.is_empty())
                            .map(|t| truncated_sha256(t.as_bytes()));
                        if suppression_until.is_some_and(|deadline| image_probe_time < deadline) {
                            if let Ok(mut g) = self.image_hash.lock() {
                                *g = Some(hash);
                            }
                            if let Ok(mut g) = self.text_hash.lock() {
                                *g = companion_text_hash;
                            }
                            return None;
                        } else {
                            if suppression_until.is_some() {
                                if let Ok(mut g) = self.image_suppression_until.lock() {
                                    *g = None;
                                }
                            }
                            let mut last = self.image_hash.lock().ok()?;
                            if *last != Some(hash) {
                                *last = Some(hash);
                                if let Ok(mut g) = self.text_hash.lock() {
                                    *g = companion_text_hash;
                                }
                                return Some(ClipboardEvent {
                                    text: None,
                                    image: Some(ClipboardImage {
                                        width: image.width,
                                        height: image.height,
                                        rgba: image.bytes.into_owned(),
                                    }),
                                    mime_type: "image/png".into(),
                                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                                    content_hash: hash,
                                });
                            }
                            let text_unchanged = self
                                .text_hash
                                .lock()
                                .map(|g| *g == companion_text_hash || companion_text_hash.is_none())
                                .unwrap_or(true);
                            if text_unchanged {
                                return None;
                            }
                        }
                    }
                }
            } else {
                if let Ok(mut g) = self.last_image_probe.lock() {
                    *g = None;
                }
                if let Ok(mut g) = self.image_hash.lock() {
                    *g = None;
                }
            }
        }

        // ── text ────────────────────────────────────────────────────
        if let Ok(text) = backend.get_text() {
            if text.is_empty() {
                return None;
            }
            let hash = truncated_sha256(text.as_bytes());

            // Check suppression by hash *before* dedup check.
            {
                let suppressed = *self.suppressed_hash.lock().unwrap();
                let until = *self.suppression_until.lock().unwrap();
                if let (Some(suppressed_hash), Some(deadline)) = (suppressed, until) {
                    if suppressed_hash == hash && Instant::now() < deadline {
                        return None;
                    }
                }
            }

            // Dedup check.
            {
                let mut last = self.text_hash.lock().unwrap();
                if *last == Some(hash) {
                    return None;
                }
                *last = Some(hash);
                *self.image_hash.lock().unwrap() = None;
            }

            return Some(ClipboardEvent {
                text: Some(text),
                image: None,
                mime_type: "text/plain".into(),
                timestamp_ms: chrono::Utc::now().timestamp_millis(),
                content_hash: hash,
            });
        }

        None
    }

    fn image_probe_due(&self, now: Instant) -> bool {
        self.last_image_probe
            .lock()
            .unwrap()
            .is_none_or(|last| now.duration_since(last) >= IMAGE_CLIPBOARD_RECHECK_INTERVAL)
    }

    // ── write ───────────────────────────────────────────────────────────

    /// Write text to the system clipboard without registering suppression.
    ///
    /// Prefer [`write_and_suppress`] for remote clipboard writes to avoid
    /// feedback loops.
    pub fn set_text(text: &str) -> anyhow::Result<()> {
        let backend = DIRECT_CLIPBOARD_BACKEND.get_or_init(|| Mutex::new(None));
        let mut guard = backend
            .lock()
            .map_err(|_| anyhow::anyhow!("direct clipboard backend lock is poisoned"))?;
        if guard.is_none() {
            *guard = Some(arboard::Clipboard::new()?);
        }
        guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("direct clipboard backend is unavailable"))?
            .set_text(text)?;
        Ok(())
    }

    /// Write text to the system clipboard AND register a timed suppression
    /// so the next poll does not re-detect this write as a local change.
    ///
    /// This is the preferred method for writing clipboard content received
    /// from a remote peer.
    pub fn write_and_suppress(
        &self,
        text: &str,
        suppress_duration: Duration,
    ) -> anyhow::Result<()> {
        // 1. Compute hash BEFORE writing (the write itself doesn't change the hash).
        let hash = truncated_sha256(text.as_bytes());

        // 2. Write to system clipboard.
        let mut backend = self
            .backend
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard backend lock is poisoned"))?;
        if backend.is_none() {
            *backend = Some(arboard::Clipboard::new()?);
        }
        backend
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("clipboard backend is unavailable"))?
            .set_text(text)?;

        // 3. Register suppression so the next poll() skips this content.
        let deadline = Instant::now()
            .checked_add(suppress_duration)
            .unwrap_or(Instant::now() + Duration::from_secs(3));
        *self.suppressed_hash.lock().unwrap() = Some(hash);
        *self.suppression_until.lock().unwrap() = Some(deadline);

        // 4. Also update the text dedup hash so a second identical remote
        //    write doesn't trigger a local change event.
        *self.text_hash.lock().unwrap() = Some(hash);

        Ok(())
    }

    /// Suppress a specific text content hash for `duration`.
    ///
    /// Used by external callers that manage their own clipboard writes
    /// but want the monitor to ignore the content on the next poll.
    pub fn suppress_content(&self, text: &str, duration: Duration) {
        let hash = truncated_sha256(text.as_bytes());
        let deadline = Instant::now()
            .checked_add(duration)
            .unwrap_or(Instant::now() + Duration::from_secs(3));
        *self.suppressed_hash.lock().unwrap() = Some(hash);
        *self.suppression_until.lock().unwrap() = Some(deadline);
        *self.text_hash.lock().unwrap() = Some(hash);
    }

    /// Write image data to the system clipboard and suppress the resulting
    /// local echo from the next polling cycle.
    pub fn write_image_and_suppress(
        &self,
        width: usize,
        height: usize,
        rgba: &[u8],
    ) -> anyhow::Result<()> {
        let expected_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("clipboard image dimensions overflow"))?;
        if width == 0 || height == 0 || rgba.len() != expected_len {
            anyhow::bail!("clipboard image has invalid RGBA dimensions");
        }
        let hash = truncated_sha256(rgba);
        let img = arboard::ImageData {
            width,
            height,
            bytes: Cow::Borrowed(rgba),
        };
        let mut backend = self
            .backend
            .lock()
            .map_err(|_| anyhow::anyhow!("clipboard backend lock is poisoned"))?;
        if backend.is_none() {
            *backend = Some(arboard::Clipboard::new()?);
        }
        backend
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("clipboard backend is unavailable"))?
            .set_image(img)?;
        *self.image_hash.lock().unwrap() = Some(hash);
        *self.image_suppression_until.lock().unwrap() =
            Instant::now().checked_add(Duration::from_secs(3));
        Ok(())
    }

    // ── dedup management ─────────────────────────────────────────────────

    /// Force-reset the text dedup state.
    ///
    /// DEPRECATED: Use [`write_and_suppress`] or [`suppress_content`] instead.
    /// This method only clears the dedup hash; it does NOT register a timed
    /// suppression and can cause feedback loops when used before a clipboard write.
    #[deprecated(
        since = "0.2.0",
        note = "Use write_and_suppress() or suppress_content()"
    )]
    pub fn reset_dedup(&self) {
        *self.text_hash.lock().unwrap() = None;
        *self.image_hash.lock().unwrap() = None;
    }
}

// ── helpers ──────────────────────────────────────────────────────────────

/// Return the first 8 bytes of SHA-256 as a `u64` for content-addressed
/// deduplication.
fn truncated_sha256(data: &[u8]) -> u64 {
    let digest = Sha256::digest(data);
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(bytes)
}

// ── tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_truncation_is_stable() {
        let a = truncated_sha256(b"hello");
        let b = truncated_sha256(b"hello");
        assert_eq!(a, b);
    }

    #[test]
    fn sha256_differs_for_different_input() {
        let a = truncated_sha256(b"hello");
        let b = truncated_sha256(b"world");
        assert_ne!(a, b);
    }

    #[test]
    fn suppression_tracks_one_content_hash_for_duration() {
        let monitor = ClipboardMonitor::new();

        // Pre-seed the backend — we can't easily mock arboard, so this
        // test verifies the suppression hash and deadline are stored.
        monitor.suppress_content("test text", Duration::from_millis(500));

        let hash = *monitor.suppressed_hash.lock().unwrap();
        let until = *monitor.suppression_until.lock().unwrap();

        assert_eq!(hash, Some(truncated_sha256(b"test text")));
        assert!(until.is_some());
        assert!(until.unwrap() > Instant::now());
    }

    #[test]
    fn dedup_hash_different_for_text_after_trim_removal() {
        // Whitespace is now preserved — verify that "  a  " and "a" produce
        // different hashes (they would have collided with trim).
        let hash_spaces = truncated_sha256(b"  a  ");
        let hash_no_spaces = truncated_sha256(b"a");
        assert_ne!(hash_spaces, hash_no_spaces);
    }

    #[test]
    fn image_probe_is_throttled_only_for_the_bounded_interval() {
        let monitor = ClipboardMonitor::new();
        let now = Instant::now();
        *monitor.last_image_probe.lock().unwrap() = Some(now);

        assert!(!monitor.image_probe_due(now));
        assert!(monitor.image_probe_due(now + IMAGE_CLIPBOARD_RECHECK_INTERVAL));
    }
}
