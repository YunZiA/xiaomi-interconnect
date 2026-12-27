//! 跨平台事件驱动本机剪贴板监听器。
//!
//! 架构分层：
//! 1. **Linux Wayland 原生**：基于 `ext-data-control-v1`（`wayland-protocols` 官方标准）及
//!    `zwlr-data-control-v1`（wlroots/KDE 兼容）事件流，在 `data_offer` 阶段即可获知 MIME 列表。
//! 2. **Linux X11 / GNOME XWayland**：基于 `x11rb` 的 `XFixesSelectionNotify` 阻塞等待
//!    `CLIPBOARD` Owner 变更，并通过 `TARGETS` 原子嗅探 MIME 类型（几十字节），绝不盲拉大图。
//! 3. **Windows 10/11**：基于 `HWND_MESSAGE` 消息窗口 + `AddClipboardFormatListener` 阻塞监听
//!    `WM_CLIPBOARDUPDATE`，结合 `GetClipboardSequenceNumber`、`IsClipboardFormatAvailable`
//!    与 `CF_HDROP` 原生支持资源管理器文件复制。
//! 4. **50ms 滑动防抖（Debounce）+ 内容指纹 + 自写抑制**：吸收剪贴板管理器二次接管与延迟渲染锁冲突。

use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 在 macOS 上为 `arboard` 的 AppKit / `NSPasteboard` 读写调用统一包裹 `autoreleasepool`，
/// 避免在无 RunLoop 的后台工作线程上产生未释放的 `NSData` / `NSArray` 临时对象。
#[inline]
fn with_clipboard_pool<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| f())
    }
    #[cfg(not(target_os = "macos"))]
    {
        f()
    }
}

/// 剪贴板管理器二次接管与延迟渲染的滑动防抖窗口。
const SELECTION_DEBOUNCE_WINDOW: Duration = Duration::from_millis(50);

/// 平台底层给出的RGBA图像载荷。
#[derive(Debug, Clone)]
pub struct ClipboardImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 本机剪贴板变更事件。
#[derive(Debug, Clone)]
pub struct ClipboardEvent {
    pub text: Option<String>,
    pub image: Option<ClipboardImage>,
    /// macOS `public.png` 直通快路径原始 PNG 字节（零 TIFF 合成、零二次重编码）。
    pub png_bytes: Option<Vec<u8>>,
    pub files: Vec<PathBuf>,
    pub mime_type: String,
    pub timestamp_ms: i64,
}

/// 原生事件监听器嗅探到的当前剪贴板元数据提示（避免盲调 `get_image()`）。
#[derive(Debug, Clone)]
struct SelectionHint {
    has_image: bool,
    has_text: bool,
    has_files: bool,
    files: Vec<PathBuf>,
}

impl Default for SelectionHint {
    fn default() -> Self {
        Self {
            has_image: true,
            has_text: true,
            has_files: true,
            files: Vec::new(),
        }
    }
}

/// 跨线程剪贴板变更信号与元数据同步槽。
struct ClipboardWatchSignal {
    watcher_active: AtomicBool,
    epoch: AtomicU64,
    state: Mutex<(u64, Option<Instant>, SelectionHint)>,
    cvar: Condvar,
}

impl Default for ClipboardWatchSignal {
    fn default() -> Self {
        Self {
            watcher_active: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            state: Mutex::new((0, None, SelectionHint::default())),
            cvar: Condvar::new(),
        }
    }
}

impl ClipboardWatchSignal {
    fn notify_change(&self, hint: SelectionHint) {
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = self.state.lock() {
            guard.0 = next;
            guard.1 = Some(Instant::now());
            guard.2 = hint;
        }
        self.cvar.notify_all();
    }

    fn wake(&self) {
        self.cvar.notify_all();
    }
}

/// 不持有 `ClipboardMonitor` 外层互斥锁的无锁事件等待句柄，
/// 保证后台阻塞等待剪贴板事件期间不阻塞主线程或远端通道调用 `write_and_suppress`。
#[derive(Clone)]
pub struct ClipboardWaitHandle {
    signal: Arc<ClipboardWatchSignal>,
    last_consumed_epoch: Arc<AtomicU64>,
}

impl ClipboardWaitHandle {
    /// 阻塞等待下一次系统剪贴板变更事件（完成 50ms 滑动防抖后返回），或到达 `max_wait` 超时。
    pub fn wait_for_change(&self, max_wait: Duration) {
        if !self.signal.watcher_active.load(Ordering::Acquire) {
            std::thread::park_timeout(max_wait);
            return;
        }
        let consumed = self.last_consumed_epoch.load(Ordering::Acquire);
        let Ok(mut guard) = self.signal.state.lock() else {
            std::thread::park_timeout(max_wait);
            return;
        };
        if guard.0 <= consumed {
            let (next_guard, _) = self
                .signal
                .cvar
                .wait_timeout(guard, max_wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
        if guard.0 <= consumed {
            return;
        }
        // 50ms 滑动窗口防抖：吸收剪贴板管理器在复制瞬间连续改写 Selection Owner。
        loop {
            let Some(changed_at) = guard.1 else {
                break;
            };
            let elapsed = changed_at.elapsed();
            if elapsed >= SELECTION_DEBOUNCE_WINDOW {
                break;
            }
            let remain = SELECTION_DEBOUNCE_WINDOW - elapsed;
            let (next_guard, _) = self
                .signal
                .cvar
                .wait_timeout(guard, remain)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }
}

/// 线程安全本机剪贴板监听器。
pub struct ClipboardMonitor {
    text_hash: Mutex<Option<u64>>,
    image_hash: Mutex<Option<u64>>,
    files_hash: Mutex<Option<u64>>,
    image_suppression_until: Mutex<Option<Instant>>,
    #[cfg(target_os = "macos")]
    suppressed_image_change_count: Mutex<Option<isize>>,
    backend: Mutex<Option<arboard::Clipboard>>,
    suppression_until: Mutex<Option<Instant>>,
    suppressed_hash: Mutex<Option<u64>>,
    signal: Arc<ClipboardWatchSignal>,
    last_consumed_epoch: Arc<AtomicU64>,
    watcher_started: AtomicBool,
}

impl ClipboardMonitor {
    pub fn new() -> Self {
        Self {
            text_hash: Mutex::new(None),
            image_hash: Mutex::new(None),
            files_hash: Mutex::new(None),
            image_suppression_until: Mutex::new(None),
            #[cfg(target_os = "macos")]
            suppressed_image_change_count: Mutex::new(None),
            backend: Mutex::new(None),
            suppression_until: Mutex::new(None),
            suppressed_hash: Mutex::new(None),
            signal: Arc::new(ClipboardWatchSignal::default()),
            last_consumed_epoch: Arc::new(AtomicU64::new(0)),
            watcher_started: AtomicBool::new(false),
        }
    }

    /// 获取不占用 `ClipboardMonitor` 锁的事件等待句柄。
    pub fn wait_handle(&self) -> ClipboardWaitHandle {
        self.ensure_platform_watcher();
        ClipboardWaitHandle {
            signal: Arc::clone(&self.signal),
            last_consumed_epoch: Arc::clone(&self.last_consumed_epoch),
        }
    }

    /// 启动平台原生事件监听线程，并快照启动时已有的剪贴板内容（不作为新复制事件上报）。
    pub fn prime(&self) {
        self.ensure_platform_watcher();

        with_clipboard_pool(|| {
            let Ok(mut backend_guard) = self.backend.lock() else {
                return;
            };
            if backend_guard.is_none() {
                *backend_guard = arboard::Clipboard::new().ok();
            }
            let Some(backend) = backend_guard.as_mut() else {
                return;
            };

            if let Ok(files) = backend.get().file_list() {
                if !files.is_empty() {
                    *self.files_hash.lock().unwrap() = Some(file_list_hash(&files));
                }
            }
            if let Ok(text) = backend.get_text() {
                if !text.is_empty() {
                    *self.text_hash.lock().unwrap() = Some(truncated_sha256(text.as_bytes()));
                }
            }
            #[cfg(target_os = "macos")]
            let primed_fast_png = match macos::read_pasteboard_png_fast() {
                macos::FastPngProbe::Accepted(png_bytes) => {
                    if let Ok(mut g) = self.image_hash.lock() {
                        *g = Some(truncated_sha256(&png_bytes));
                    }
                    true
                }
                macos::FastPngProbe::Rejected => {
                    if let Ok(mut g) = self.image_hash.lock() {
                        *g = None;
                    }
                    true
                }
                macos::FastPngProbe::NoNativePng => false,
            };
            #[cfg(not(target_os = "macos"))]
            let primed_fast_png = false;

            if !primed_fast_png {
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
                    }
                }
            }
        });
        let current_epoch = self.signal.epoch.load(Ordering::Acquire);
        self.last_consumed_epoch
            .store(current_epoch, Ordering::Release);
    }

    fn ensure_platform_watcher(&self) {
        if self.watcher_started.swap(true, Ordering::AcqRel) {
            return;
        }
        spawn_platform_clipboard_watcher(Arc::clone(&self.signal));
    }

    /// 唤醒正在 `wait_for_change` 中阻塞的监听线程（用于停机退出）。
    pub fn wake(&self) {
        self.signal.wake();
    }

    /// 读取并消费最新一次剪贴板变更。
    ///
    /// 若原生事件监听器在线且自上次消费以来没有任何剪贴板变更事件，直接 O(1) 返回 `None`，
    /// 绝不发起跨进程 `arboard` 调用或解码图片。
    pub fn poll(&self) -> Option<ClipboardEvent> {
        self.ensure_platform_watcher();

        let watcher_active = self.signal.watcher_active.load(Ordering::Acquire);
        let hint = if watcher_active {
            let current_epoch = self.signal.epoch.load(Ordering::Acquire);
            let prev_epoch = self.last_consumed_epoch.load(Ordering::Acquire);
            if current_epoch <= prev_epoch {
                return None;
            }
            self.last_consumed_epoch
                .store(current_epoch, Ordering::Release);
            self.signal
                .state
                .lock()
                .ok()
                .map(|g| g.2.clone())
                .unwrap_or_default()
        } else {
            SelectionHint::default()
        };

        // 清理已过期的文本抑制窗口
        {
            let until = *self.suppression_until.lock().unwrap();
            if until.is_some_and(|deadline| Instant::now() >= deadline) {
                *self.suppression_until.lock().unwrap() = None;
                *self.suppressed_hash.lock().unwrap() = None;
            }
        }

        with_clipboard_pool(|| {
            let mut backend_guard = self.backend.lock().ok()?;
            if backend_guard.is_none() {
                *backend_guard = arboard::Clipboard::new().ok();
            }
            let backend = backend_guard.as_mut()?;

            // 1. Windows 事件可直接带 CF_HDROP；Linux MIME 提示则需读取实际 text/uri-list。
            let mut files = if !hint.files.is_empty() {
                hint.files
            } else if hint.has_files {
                backend.get().file_list().unwrap_or_default()
            } else {
                Vec::new()
            };
            files.retain(|path| !is_virtual_remote_desktop_fuse_path(path));
            if !files.is_empty() {
                let hash = file_list_hash(&files);
                let mut last = self.files_hash.lock().ok()?;
                if *last == Some(hash) {
                    return None;
                }
                *last = Some(hash);
                *self.text_hash.lock().unwrap() = None;
                *self.image_hash.lock().unwrap() = None;
                return Some(ClipboardEvent {
                    text: None,
                    image: None,
                    png_bytes: None,
                    files,
                    mime_type: "text/uri-list".into(),
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                });
            }
            *self.files_hash.lock().unwrap() = None;

            // 2. 图片（macOS 优先直通读取 `public.png` 原始字节，跳过 AppKit TIFF 合成；其余回退 RGBA）
            if hint.has_image {
                let image_probe_time = Instant::now();
                let suppression_until = self.image_suppression_until.lock().ok().and_then(|g| *g);

                #[cfg(target_os = "macos")]
                let skip_fallback_get_image = {
                    let current_change_count = macos::current_pasteboard_change_count();
                    let suppressed_count = self
                        .suppressed_image_change_count
                        .lock()
                        .ok()
                        .and_then(|g| *g);
                    if suppressed_count == Some(current_change_count) {
                        return None;
                    }
                    if suppressed_count.is_some() {
                        if let Ok(mut g) = self.suppressed_image_change_count.lock() {
                            *g = None;
                        }
                    }

                    match macos::read_pasteboard_png_fast() {
                        macos::FastPngProbe::Accepted(png_bytes) => {
                            let hash = truncated_sha256(&png_bytes);
                            let companion_text_hash = if hint.has_text {
                                backend
                                    .get_text()
                                    .ok()
                                    .filter(|t| !t.is_empty())
                                    .map(|t| truncated_sha256(t.as_bytes()))
                            } else {
                                None
                            };
                            if suppression_until.is_some_and(|deadline| image_probe_time < deadline)
                            {
                                if let Ok(mut g) = self.image_hash.lock() {
                                    *g = Some(hash);
                                }
                                if let Ok(mut g) = self.text_hash.lock() {
                                    *g = companion_text_hash;
                                }
                                return None;
                            }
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
                                    image: None,
                                    png_bytes: Some(png_bytes),
                                    files: Vec::new(),
                                    mime_type: "image/png".into(),
                                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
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
                            true
                        }
                        macos::FastPngProbe::Rejected => {
                            if let Ok(mut g) = self.image_hash.lock() {
                                *g = None;
                            }
                            true
                        }
                        macos::FastPngProbe::NoNativePng => false,
                    }
                };
                #[cfg(not(target_os = "macos"))]
                let skip_fallback_get_image = false;

                if !skip_fallback_get_image {
                if let Ok(image) = backend.get_image() {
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
                            let companion_text_hash = if hint.has_text {
                                backend
                                    .get_text()
                                    .ok()
                                    .filter(|t| !t.is_empty())
                                    .map(|t| truncated_sha256(t.as_bytes()))
                            } else {
                                None
                            };
                            if suppression_until.is_some_and(|deadline| image_probe_time < deadline)
                            {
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
                                        png_bytes: None,
                                        files: Vec::new(),
                                        mime_type: "image/png".into(),
                                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                                    });
                                }
                                let text_unchanged = self
                                    .text_hash
                                    .lock()
                                    .map(|g| {
                                        *g == companion_text_hash || companion_text_hash.is_none()
                                    })
                                    .unwrap_or(true);
                                if text_unchanged {
                                    return None;
                                }
                            }
                        }
                    }
                } else if let Ok(mut g) = self.image_hash.lock() {
                    *g = None;
                }
                }
            } else if let Ok(mut g) = self.image_hash.lock() {
                *g = None;
            }

            // 3. 文本（仅当元数据提示包含文本/URI 时读取）
            if hint.has_text {
                if let Ok(text) = backend.get_text() {
                    if text.is_empty() {
                        return None;
                    }
                    let hash = truncated_sha256(text.as_bytes());

                    {
                        let suppressed = *self.suppressed_hash.lock().unwrap();
                        let until = *self.suppression_until.lock().unwrap();
                        if let (Some(suppressed_hash), Some(deadline)) = (suppressed, until) {
                            if suppressed_hash == hash && Instant::now() < deadline {
                                return None;
                            }
                        }
                    }

                    {
                        let mut last = self.text_hash.lock().unwrap();
                        if *last == Some(hash) {
                            return None;
                        }
                        *last = Some(hash);
                        *self.image_hash.lock().unwrap() = None;
                        *self.files_hash.lock().unwrap() = None;
                    }

                    return Some(ClipboardEvent {
                        text: Some(text),
                        image: None,
                        png_bytes: None,
                        files: Vec::new(),
                        mime_type: "text/plain".into(),
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    });
                }
            }

            None
        })
    }

    /// 将远端接收到的文本写入系统剪贴板，并注册抑制窗口防止自写回环。
    pub fn write_and_suppress(
        &self,
        text: &str,
        suppress_duration: Duration,
    ) -> anyhow::Result<()> {
        let hash = truncated_sha256(text.as_bytes());

        let deadline = Instant::now()
            .checked_add(suppress_duration)
            .unwrap_or(Instant::now() + Duration::from_secs(3));
        *self.suppressed_hash.lock().unwrap() = Some(hash);
        *self.suppression_until.lock().unwrap() = Some(deadline);
        *self.text_hash.lock().unwrap() = Some(hash);

        with_clipboard_pool(|| -> anyhow::Result<()> {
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
            Ok(())
        })?;
        *self.files_hash.lock().unwrap() = None;
        #[cfg(target_os = "macos")]
        {
            *self.suppressed_image_change_count.lock().unwrap() = None;
        }

        Ok(())
    }

    /// 将远端接收到的 RGBA 图像写入系统剪贴板，并注册抑制窗口防止自写回环。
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
        *self.image_hash.lock().unwrap() = Some(hash);
        *self.image_suppression_until.lock().unwrap() =
            Instant::now().checked_add(Duration::from_secs(3));

        let img = arboard::ImageData {
            width,
            height,
            bytes: Cow::Borrowed(rgba),
        };
        with_clipboard_pool(|| -> anyhow::Result<()> {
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
            Ok(())
        })?;
        #[cfg(target_os = "macos")]
        {
            *self.suppressed_image_change_count.lock().unwrap() =
                Some(macos::current_pasteboard_change_count());
        }
        *self.files_hash.lock().unwrap() = None;
        Ok(())
    }

    /// 写入系统文件剪贴板并记录同一文件列表的指纹，不暂停后续监听。
    pub fn write_files_and_suppress(&self, files: &[PathBuf]) -> anyhow::Result<()> {
        anyhow::ensure!(!files.is_empty() && files.iter().all(|p| p.is_file()), "剪贴板文件不存在");
        with_clipboard_pool(|| -> anyhow::Result<()> {
            let mut backend = self.backend.lock()
                .map_err(|_| anyhow::anyhow!("clipboard backend lock is poisoned"))?;
            if backend.is_none() {
                *backend = Some(arboard::Clipboard::new()?);
            }
            backend.as_mut().unwrap().set().file_list(files)?;
            Ok(())
        })?;
        *self.files_hash.lock().unwrap() = Some(file_list_hash(files));
        *self.text_hash.lock().unwrap() = None;
        *self.image_hash.lock().unwrap() = None;
        *self.image_suppression_until.lock().unwrap() = None;
        #[cfg(target_os = "macos")]
        {
            *self.suppressed_image_change_count.lock().unwrap() = None;
        }
        *self.suppressed_hash.lock().unwrap() = None;
        *self.suppression_until.lock().unwrap() = None;
        Ok(())
    }
}

fn file_list_hash(files: &[PathBuf]) -> u64 {
    let mut hasher = Sha256::new();
    for path in files {
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().unwrap())
}

fn truncated_sha256(data: &[u8]) -> u64 {
    let digest = Sha256::digest(data);
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(bytes)
}

#[cfg(target_os = "linux")]
fn classify_mime_list<'a>(mimes: impl IntoIterator<Item = &'a str>) -> SelectionHint {
    let mut has_image = false;
    let mut has_text = false;
    let mut has_files = false;
    let mut any_mime = false;
    for mime in mimes {
        any_mime = true;
        let lower = mime.trim().to_ascii_lowercase();
        if lower == "text/uri-list" || lower == "x-special/gnome-copied-files" {
            has_files = true;
            has_text = true;
        } else if lower.starts_with("image/") {
            has_image = true;
        } else if lower.starts_with("text/")
            || lower == "utf8_string"
            || lower == "string"
            || lower == "text"
            || lower == "x-special/gnome-copied-files"
        {
            has_text = true;
        }
    }
    if !any_mime {
        return SelectionHint::default();
    }
    SelectionHint {
        has_image,
        has_text,
        has_files,
        files: Vec::new(),
    }
}

// ── Linux 平台：Wayland (ext-data-control-v1 / wlr-data-control-v1) → X11/XWayland XFixes ──

#[cfg(target_os = "linux")]
fn spawn_platform_clipboard_watcher(signal: Arc<ClipboardWatchSignal>) {
    let _ = std::thread::Builder::new()
        .name("clipboard-event-watcher".into())
        .spawn(move || {
            // 1. 优先尝试 Wayland 原生 ext-data-control-v1 / zwlr-data-control-v1
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                if run_wayland_data_control_watcher(&signal).is_ok() {
                    return;
                }
            }
            // 2. 次选 X11 / GNOME Mutter XWayland XFixes 事件流
            if let Err(err) = run_x11_xfixes_watcher(&signal) {
                tracing::debug!(?err, "X11 XFixes clipboard watcher unavailable; falling back to timed poll");
                signal.watcher_active.store(false, Ordering::Release);
            }
        });
}

#[cfg(target_os = "linux")]
fn run_wayland_data_control_watcher(signal: &Arc<ClipboardWatchSignal>) -> anyhow::Result<()> {
    use std::collections::HashMap;
    use wayland_client::{
        delegate_noop,
        protocol::{wl_registry, wl_seat},
        Connection, Dispatch, QueueHandle, WEnum,
    };
    use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    };
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    };

    struct WaylandDataControlState {
        signal: Arc<ClipboardWatchSignal>,
        seat: Option<wl_seat::WlSeat>,
        ext_manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
        wlr_manager: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
        ext_device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
        wlr_device: Option<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1>,
        offer_mimes: HashMap<u32, Vec<String>>,
        primed_initial: bool,
        finished: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WaylandDataControlState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_seat" if state.seat.is_none() => {
                        state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ));
                    }
                    "ext_data_control_manager_v1" if state.ext_manager.is_none() => {
                        state.ext_manager = Some(
                            registry
                                .bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
                                    name, 1, qh, (),
                                ),
                        );
                    }
                    "zwlr_data_control_manager_v1" if state.wlr_manager.is_none() => {
                        state.wlr_manager = Some(
                            registry
                                .bind::<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, _, _>(
                                    name,
                                    version.min(2),
                                    qh,
                                    (),
                                ),
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    delegate_noop!(WaylandDataControlState: ignore wl_seat::WlSeat);
    delegate_noop!(WaylandDataControlState: ignore ext_data_control_manager_v1::ExtDataControlManagerV1);
    delegate_noop!(WaylandDataControlState: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);

    impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for WaylandDataControlState {
        fn event(
            state: &mut Self,
            offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
            event: ext_data_control_offer_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
                use wayland_client::Proxy;
                state
                    .offer_mimes
                    .entry(offer.id().protocol_id())
                    .or_default()
                    .push(mime_type);
            }
        }
    }

    impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for WaylandDataControlState {
        fn event(
            state: &mut Self,
            offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
            event: zwlr_data_control_offer_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
                use wayland_client::Proxy;
                state
                    .offer_mimes
                    .entry(offer.id().protocol_id())
                    .or_default()
                    .push(mime_type);
            }
        }
    }

    impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for WaylandDataControlState {
        fn event(
            state: &mut Self,
            _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
            event: ext_data_control_device_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use wayland_client::Proxy;
            match event {
                ext_data_control_device_v1::Event::Selection { id } => {
                    let Some(offer) = id else {
                        return;
                    };
                    let mimes = state
                        .offer_mimes
                        .remove(&offer.id().protocol_id())
                        .unwrap_or_default();
                    offer.destroy();
                    if !state.primed_initial {
                        state.primed_initial = true;
                        return;
                    }
                    let hint = classify_mime_list(mimes.iter().map(String::as_str));
                    state.signal.notify_change(hint);
                }
                ext_data_control_device_v1::Event::PrimarySelection { id } => {
                    if let Some(offer) = id {
                        state.offer_mimes.remove(&offer.id().protocol_id());
                        offer.destroy();
                    }
                }
                ext_data_control_device_v1::Event::Finished => {
                    state.finished = true;
                }
                _ => {}
            }
        }

        wayland_client::event_created_child!(WaylandDataControlState, ext_data_control_device_v1::ExtDataControlDeviceV1, [
            ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()>
        for WaylandDataControlState
    {
        fn event(
            state: &mut Self,
            _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
            event: zwlr_data_control_device_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            use wayland_client::Proxy;
            let _ = WEnum::<u32>::Value(0);
            match event {
                zwlr_data_control_device_v1::Event::Selection { id } => {
                    let Some(offer) = id else {
                        return;
                    };
                    let mimes = state
                        .offer_mimes
                        .remove(&offer.id().protocol_id())
                        .unwrap_or_default();
                    offer.destroy();
                    if !state.primed_initial {
                        state.primed_initial = true;
                        return;
                    }
                    let hint = classify_mime_list(mimes.iter().map(String::as_str));
                    state.signal.notify_change(hint);
                }
                zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                    if let Some(offer) = id {
                        state.offer_mimes.remove(&offer.id().protocol_id());
                        offer.destroy();
                    }
                }
                zwlr_data_control_device_v1::Event::Finished => {
                    state.finished = true;
                }
                _ => {}
            }
        }

        wayland_client::event_created_child!(WaylandDataControlState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
        ]);
    }

    let conn = Connection::connect_to_env()?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();
    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    let mut state = WaylandDataControlState {
        signal: Arc::clone(signal),
        seat: None,
        ext_manager: None,
        wlr_manager: None,
        ext_device: None,
        wlr_device: None,
        offer_mimes: HashMap::new(),
        primed_initial: false,
        finished: false,
    };

    event_queue.roundtrip(&mut state)?;
    let Some(seat) = state.seat.as_ref() else {
        anyhow::bail!("Wayland seat not found");
    };

    if let Some(ext_mgr) = state.ext_manager.as_ref() {
        state.ext_device = Some(ext_mgr.get_data_device(seat, &qh, ()));
        tracing::info!("Clipboard watcher attached to Wayland ext-data-control-v1");
    } else if let Some(wlr_mgr) = state.wlr_manager.as_ref() {
        state.wlr_device = Some(wlr_mgr.get_data_device(seat, &qh, ()));
        tracing::info!("Clipboard watcher attached to Wayland zwlr-data-control-v1");
    } else {
        anyhow::bail!("Wayland compositor does not expose ext-data-control-v1 or zwlr-data-control-v1");
    }

    event_queue.roundtrip(&mut state)?;
    if state.finished {
        anyhow::bail!("Wayland data-control device immediately finished");
    }
    state.primed_initial = true;
    signal.watcher_active.store(true, Ordering::Release);

    loop {
        event_queue.blocking_dispatch(&mut state)?;
        if state.finished {
            anyhow::bail!("Wayland data-control device finished");
        }
    }
}

#[cfg(target_os = "linux")]
fn run_x11_xfixes_watcher(signal: &Arc<ClipboardWatchSignal>) -> anyhow::Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{self, ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::COPY_DEPTH_FROM_PARENT;

    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    xfixes::query_version(&conn, 5, 0)?.reply()?;

    let clipboard_atom = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
    let targets_atom = conn.intern_atom(false, b"TARGETS")?.reply()?.atom;
    let prop_atom = conn
        .intern_atom(false, b"XIAOMI_CLIPBOARD_TARGETS_PROP")?
        .reply()?
        .atom;

    let helper_win = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        helper_win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        screen.root_visual,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;

    conn.xfixes_select_selection_input(
        root,
        clipboard_atom,
        SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE,
    )?;
    conn.flush()?;

    signal.watcher_active.store(true, Ordering::Release);
    tracing::info!("Clipboard watcher attached to X11/XWayland XFixes (SelectionNotify + TARGETS)");

    let mut atom_name_cache = std::collections::HashMap::<u32, String>::new();

    loop {
        let event = conn.wait_for_event()?;
        match event {
            Event::XfixesSelectionNotify(ev) if ev.selection == clipboard_atom => {
                if ev.owner == x11rb::NONE {
                    continue;
                }
                let _ = conn.delete_property(helper_win, prop_atom);
                let _ = conn.convert_selection(
                    helper_win,
                    clipboard_atom,
                    targets_atom,
                    prop_atom,
                    ev.timestamp,
                );
                let _ = conn.flush();
            }
            Event::SelectionNotify(ev) if ev.selection == clipboard_atom => {
                if ev.property == x11rb::NONE {
                    signal.notify_change(SelectionHint::default());
                    continue;
                }
                let Ok(cookie) = conn.get_property(
                    true,
                    helper_win,
                    prop_atom,
                    AtomEnum::ATOM,
                    0,
                    128,
                ) else {
                    signal.notify_change(SelectionHint::default());
                    continue;
                };
                let Ok(reply) = cookie.reply() else {
                    signal.notify_change(SelectionHint::default());
                    continue;
                };
                let mut mimes = Vec::new();
                if let Some(atoms) = reply.value32() {
                    for atom in atoms {
                        if atom == 0 {
                            continue;
                        }
                        if let Some(cached) = atom_name_cache.get(&atom) {
                            mimes.push(cached.clone());
                            continue;
                        }
                        if let Ok(name_cookie) = conn.get_atom_name(atom) {
                            if let Ok(name_reply) = name_cookie.reply() {
                                let name =
                                    String::from_utf8_lossy(&name_reply.name).into_owned();
                                atom_name_cache.insert(atom, name.clone());
                                mimes.push(name);
                            }
                        }
                    }
                }
                let _ = conn.change_property(
                    PropMode::REPLACE,
                    helper_win,
                    prop_atom,
                    AtomEnum::ATOM,
                    32,
                    0,
                    &[],
                );
                let hint = classify_mime_list(mimes.iter().map(String::as_str));
                signal.notify_change(hint);
            }
            _ => {}
        }
    }
}

// ── Windows 平台：HWND_MESSAGE + AddClipboardFormatListener (WM_CLIPBOARDUPDATE + CF_HDROP) ──

#[cfg(target_os = "windows")]
fn spawn_platform_clipboard_watcher(signal: Arc<ClipboardWatchSignal>) {
    let _ = std::thread::Builder::new()
        .name("clipboard-event-watcher".into())
        .spawn(move || {
            if let Err(err) = run_win32_clipboard_watcher(&signal) {
                tracing::warn!(?err, "Win32 clipboard listener failed; falling back to timed poll");
                signal.watcher_active.store(false, Ordering::Release);
            }
        });
}

#[cfg(target_os = "windows")]
fn run_win32_clipboard_watcher(signal: &Arc<ClipboardWatchSignal>) -> anyhow::Result<()> {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_CLIPBOARDUPDATE, WNDCLASSW,
    };

    const CF_UNICODETEXT: u32 = 13;
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;
    const CF_DIBV5: u32 = 17;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class_name = w!("XiaomiInterconnectClipboardListener");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!("XiaomiInterconnectClipboardMsg"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )?;

        AddClipboardFormatListener(hwnd)?;
        signal.watcher_active.store(true, Ordering::Release);
        tracing::info!("Clipboard watcher attached to Win32 AddClipboardFormatListener (WM_CLIPBOARDUPDATE)");

        let mut last_seq = GetClipboardSequenceNumber();
        let mut msg = MSG::default();

        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);

            if msg.message == WM_CLIPBOARDUPDATE {
                let seq = GetClipboardSequenceNumber();
                if seq == last_seq {
                    continue;
                }
                last_seq = seq;

                let has_hdrop = IsClipboardFormatAvailable(CF_HDROP).is_ok();
                let has_image = IsClipboardFormatAvailable(CF_DIBV5).is_ok()
                    || IsClipboardFormatAvailable(CF_DIB).is_ok();
                let has_text = IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok();

                let mut files = Vec::new();
                if has_hdrop {
                    for backoff_ms in [0u64, 15, 30, 60] {
                        if backoff_ms > 0 {
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                        }
                        if OpenClipboard(Some(hwnd)).is_ok() {
                            if let Ok(handle) = GetClipboardData(CF_HDROP) {
                                let hdrop = HDROP(handle.0);
                                let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
                                for idx in 0..count {
                                    let len = DragQueryFileW(hdrop, idx, None);
                                    if len > 0 {
                                        let mut buf = vec![0u16; (len as usize) + 1];
                                        let written = DragQueryFileW(hdrop, idx, Some(&mut buf));
                                        if written > 0 {
                                            let path = PathBuf::from(String::from_utf16_lossy(
                                                &buf[..written as usize],
                                            ));
                                            if path.is_file() {
                                                files.push(path);
                                            }
                                        }
                                    }
                                }
                            }
                            let _ = CloseClipboard();
                            break;
                        }
                    }
                }

                signal.notify_change(SelectionHint {
                    has_image,
                    has_text,
                    has_files: !files.is_empty(),
                    files,
                });
            }
        }

        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

/// 判断路径是否位于 GNOME Remote Desktop 的 `cliprdr-*` 虚拟 FUSE 挂载下。
///
/// 对端 RDP 会话断连或未回应文件读取请求时，同步访问该挂载下的元数据会陷入内核
/// `request_wait_answer` 不可中断 `D` 态导致进程无法正常退出。
pub(crate) fn is_virtual_remote_desktop_fuse_path(path: &std::path::Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::path::Component;
        let mut components = path.components().peekable();
        while let Some(comp) = components.next() {
            if let Component::Normal(dir) = comp {
                if dir == "gnome-remote-desktop" {
                    if let Some(Component::Normal(next)) = components.peek() {
                        if next.to_string_lossy().starts_with("cliprdr-") {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

#[cfg(target_os = "macos")]
#[path = "local_clipboard_macos.rs"]
mod macos;

#[cfg(target_os = "macos")]
fn spawn_platform_clipboard_watcher(signal: Arc<ClipboardWatchSignal>) {
    macos::spawn_platform_clipboard_watcher(signal);
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn spawn_platform_clipboard_watcher(_signal: Arc<ClipboardWatchSignal>) {}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn skips_gnome_remote_desktop_cliprdr_fuse_paths() {
        assert!(is_virtual_remote_desktop_fuse_path(std::path::Path::new(
            "/run/user/1000/gnome-remote-desktop/cliprdr-demo12/example.png"
        )));
        assert!(is_virtual_remote_desktop_fuse_path(std::path::Path::new(
            "/run/user/1000/gnome-remote-desktop/cliprdr-demo12"
        )));
        assert!(!is_virtual_remote_desktop_fuse_path(std::path::Path::new(
            "/run/user/1000/doc/demo12/example.png"
        )));
        assert!(!is_virtual_remote_desktop_fuse_path(std::path::Path::new(
            "/home/demo/Downloads/example.png"
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn classify_mime_list_distinguishes_text_and_image_targets() {
        let text_only = classify_mime_list(["TIMESTAMP", "TARGETS", "UTF8_STRING", "text/plain"]);
        assert!(text_only.has_text);
        assert!(!text_only.has_image);
        assert!(!text_only.has_files);

        let file_only = classify_mime_list(["text/uri-list"]);
        assert!(file_only.has_files);

        let image_only = classify_mime_list(["TARGETS", "image/png", "image/bmp"]);
        assert!(image_only.has_image);
        assert!(!image_only.has_text);

        let empty = classify_mime_list(std::iter::empty::<&str>());
        assert!(empty.has_text);
        assert!(empty.has_image);
    }
}
