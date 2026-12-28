use crate::continuity::channel_rpc::*;
use super::topic_payload::{MimeCode, TopicMessage};
use super::topic_wire::build_universal_clipboard_sync_frame;
use crate::host::config::DEFAULT_MAX_HISTORY as MAX_HISTORY_ITEMS;
use crate::host::lock_policy::CacheMutex;
use anyhow::{bail, ensure, Context};
use prost::Message;
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, MutexGuard},
    time::Duration,
};

const THUMBNAIL_RETENTION_WINDOW_MS: u64 = 600_000;
const MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES: usize = 768 * 1024;
/// 出站剪贴板不可变磁盘快照目录名（归属 `<data_dir>/clipboard_outbound_staging/`）。
pub(crate) const OUTBOUND_STAGING_DIR_NAME: &str = "clipboard_outbound_staging";

/// 清扫出站剪贴板暂存目录中的残留文件（冷启动、清理临时历史或服务停止时调用）。
pub(crate) fn clear_outbound_staging_dir(data_dir: &Path) -> std::io::Result<()> {
    let dir = data_dir.join(OUTBOUND_STAGING_DIR_NAME);
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// 引用计数管理的不可变出站剪贴板磁盘快照。
///
/// 空闲期不持有打开的文件描述符；当历史队列移除且所有在途流读取器均关闭后，
/// 在最后一个 `Arc<StagedClipboardFile>` 析构时自动删除暂存文件。
pub(crate) struct StagedClipboardFile {
    path: PathBuf,
    len: usize,
    cleanup_on_drop: bool,
}

impl StagedClipboardFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// 转为带生命周期守卫的流式载荷来源。
    pub(crate) fn into_stream_source(self: Arc<Self>) -> ChannelStreamSource {
        ChannelStreamSource::File {
            path: self.path.clone(),
            len: self.len,
            keep_alive: Some(self as Arc<dyn Send + Sync>),
        }
    }

    /// 将源文件落盘为受隔离的不可变快照（优先级：macOS `clonefile` → 自有不可变图片硬链接 → 64 KiB 流式拷贝）。
    pub(crate) fn stage_from_path(
        staging_dir: &Path,
        src_path: &Path,
        immutable_roots: &[PathBuf],
        max_bytes: u64,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(staging_dir).context("创建出站剪贴板暂存目录")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(staging_dir, std::fs::Permissions::from_mode(0o700))
                .context("设置出站剪贴板暂存目录权限")?;
        }

        let mut src_file = std::fs::File::open(src_path).context("打开剪贴板源文件")?;
        let src_meta = src_file.metadata().context("读取剪贴板源文件元数据")?;
        ensure!(
            src_meta.is_file() && (1..=max_bytes).contains(&src_meta.len()),
            "剪贴板文件大小或类型无效"
        );

        let dst_path = staging_dir.join(format!("clip-{}.stage", uuid::Uuid::new_v4()));

        // 1. macOS APFS 零拷贝写时复制快照（`fclonefileat`）：直接复用已打开校验的 fd，消除路径替换 TOCTOU。
        #[cfg(target_os = "macos")]
        {
            if let Some(staged) = try_stage_via_fclonefileat(&src_file, &dst_path, max_bytes)? {
                return Ok(staged);
            }
        }

        // 2. 应用自有内容寻址不可变图片目录（写后永不原地修改）：直接硬链接，0 字节拷贝。
        if is_under_immutable_roots(src_path, immutable_roots) {
            if std::fs::hard_link(src_path, &dst_path).is_ok() {
                let verified = std::fs::symlink_metadata(&dst_path)
                    .ok()
                    .filter(|m| m.is_file() && (1..=max_bytes).contains(&m.len()));
                if let Some(meta) = verified {
                    return Ok(Arc::new(Self {
                        path: dst_path,
                        len: meta.len() as usize,
                        cleanup_on_drop: true,
                    }));
                }
                let _ = std::fs::remove_file(&dst_path);
            }
        }

        // 3. 兜底：使用 64 KiB 栈缓冲流式拷贝到临时文件并原子重命名，堆峰值恒定为 0。
        let tmp_path = staging_dir.join(format!(".clip-{}.tmp", uuid::Uuid::new_v4()));
        let copy_res = (|| -> anyhow::Result<usize> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut out = opts.open(&tmp_path).context("创建剪贴板暂存临时文件")?;
            let mut buf = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            let mut limited = (&mut src_file).take(max_bytes + 1);
            loop {
                let n = limited.read(&mut buf).context("流式读取剪贴板源文件")?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                ensure!(total <= max_bytes, "剪贴板文件在暂存期间超出大小上限");
                out.write_all(&buf[..n]).context("写入剪贴板暂存临时文件")?;
            }
            ensure!(total > 0, "剪贴板源文件在暂存期间变为空文件");
            out.flush().context("刷盘剪贴板暂存临时文件")?;
            Ok(total as usize)
        })();

        let len = match copy_res {
            Ok(len) => len,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        };
        if let Err(err) = std::fs::rename(&tmp_path, &dst_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).context("原子提交剪贴板暂存快照");
        }
        Ok(Arc::new(Self {
            path: dst_path,
            len,
            cleanup_on_drop: true,
        }))
    }
}

impl Drop for StagedClipboardFile {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(target_os = "macos")]
fn try_stage_via_fclonefileat(
    src_file: &std::fs::File,
    dst_path: &Path,
    max_bytes: u64,
) -> anyhow::Result<Option<Arc<StagedClipboardFile>>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;

    let Ok(c_dst) = CString::new(dst_path.as_os_str().as_bytes()) else {
        return Ok(None);
    };
    // SAFETY: `src_file.as_raw_fd()` 为已打开并校验常规文件的有效描述符，`c_dst` 为合法以 NUL 结尾的 C 字符串，`flags = 0` 为标准参数。
    let rc = unsafe { libc::fclonefileat(src_file.as_raw_fd(), libc::AT_FDCWD, c_dst.as_ptr(), 0) };
    if rc != 0 {
        return Ok(None);
    }
    let _ = std::fs::set_permissions(dst_path, std::fs::Permissions::from_mode(0o600));
    let meta = match std::fs::symlink_metadata(dst_path) {
        Ok(meta) if meta.is_file() && (1..=max_bytes).contains(&meta.len()) => meta,
        _ => {
            let _ = std::fs::remove_file(dst_path);
            bail!("剪贴板文件在 fclonefileat 快照期间发生非法变更");
        }
    };
    Ok(Some(Arc::new(StagedClipboardFile {
        path: dst_path.to_path_buf(),
        len: meta.len() as usize,
        cleanup_on_drop: true,
    })))
}

fn is_under_immutable_roots(src_path: &Path, immutable_roots: &[PathBuf]) -> bool {
    let Some(parent) = src_path.parent() else {
        return false;
    };
    let canonical_parent = parent.canonicalize().ok();
    immutable_roots.iter().any(|root| {
        parent == root.as_path()
            || canonical_parent.as_ref().is_some_and(|p| {
                root.canonicalize()
                    .ok()
                    .is_some_and(|r| p == &r)
            })
    })
}

fn current_unix_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

#[derive(Clone)]
pub(crate) struct PublishedText {
    pub(crate) sequence_id: u8,
    pub(crate) timestamp_ms: u64,
    pub(crate) text: String,
}

#[derive(Clone)]
pub(crate) struct PublishedFileItem {
    pub(crate) item_id: i32,
    pub(crate) mime_code: i32,
    pub(crate) mime_type: String,
    pub(crate) file_name: String,
    pub(crate) source: ChannelStreamSource,
    pub(crate) thumbnail: Arc<[u8]>,
}

impl PublishedFileItem {
    pub(crate) fn byte_len(&self) -> usize {
        self.source.byte_len()
    }
}

#[derive(Clone)]
pub(crate) struct PublishedFile {
    pub(crate) sequence_id: u8,
    pub(crate) timestamp_ms: u64,
    pub(crate) items: Vec<PublishedFileItem>,
}

impl PublishedFile {
    pub(crate) fn get_item(&self, item_id: i32) -> Option<&PublishedFileItem> {
        self.items.iter().find(|it| it.item_id == item_id)
    }
}

#[derive(Clone)]
pub(crate) enum PublishedClipboard {
    Text(PublishedText),
    File(PublishedFile),
}

impl PublishedClipboard {
    pub(crate) fn sequence_id(&self) -> u8 {
        match self {
            Self::Text(record) => record.sequence_id,
            Self::File(record) => record.sequence_id,
        }
    }

    pub(crate) fn timestamp_ms(&self) -> u64 {
        match self {
            Self::Text(record) => record.timestamp_ms,
            Self::File(record) => record.timestamp_ms,
        }
    }

    pub(crate) fn byte_len(&self) -> usize {
        match self {
            Self::Text(record) => record.text.len(),
            Self::File(record) => record
                .items
                .iter()
                .map(|it| {
                    it.byte_len() + it.thumbnail.len() + it.file_name.len() + it.mime_type.len()
                })
                .sum(),
        }
    }
}

/// 可克隆的每会话出站剪贴板目录，供对端专属剪贴板通道按需拉取。
/// 剪贴板内容仅在已认证会话生命周期内常驻内存；Socket 工作线程持有其克隆句柄，
/// 使新发布的记录在处理 RPC 时立即可见。
fn repair_outbound_history(inner: &mut OutboundClipboardHistoryInner) {
    inner.records.clear();
    inner.prepared_commands.clear();
}

#[derive(Clone)]
pub struct OutboundClipboardHistory {
    pub(crate) inner: Arc<CacheMutex<OutboundClipboardHistoryInner>>,
}

#[derive(Clone)]
pub(crate) struct PreparedCommandPublication {
    pub(crate) command_seq: u64,
    pub(crate) message_sequence: u8,
    pub(crate) topic_sequence: u8,
    pub(crate) topic_message: TopicMessage,
}

pub(crate) struct OutboundClipboardHistoryInner {
    data_dir: Option<PathBuf>,
    pub(crate) next_sequence_id: u8,
    pub(crate) next_topic_sequence: u8,
    pub(crate) records: VecDeque<PublishedClipboard>,
    pub(crate) prepared_commands: VecDeque<PreparedCommandPublication>,
}

impl OutboundClipboardHistoryInner {
    pub(crate) fn total_bytes(&self) -> usize {
        self.records.iter().map(PublishedClipboard::byte_len).sum()
    }

    pub(crate) fn trim_for_incoming(&mut self, incoming_bytes: usize) {
        while self.records.len() >= MAX_HISTORY_ITEMS
            || (!self.records.is_empty()
                && self.total_bytes().saturating_add(incoming_bytes) > MAX_OUTBOUND_HISTORY_BYTES)
        {
            self.records.pop_front();
        }
    }

    /// 按协议有效窗口（10 分钟）与累计 768 KiB 上限从最新到旧淘汰不可达缩略图，
    /// 立即释放多余堆内存，同时完整保留文件快照引用与元数据供后续拉取。
    pub(crate) fn prune_thumbnails(&mut self, now_ms: u64) {
        let min_timestamp_ms = if now_ms > 0 {
            now_ms.saturating_sub(THUMBNAIL_RETENTION_WINDOW_MS)
        } else {
            0
        };
        let mut kept_bytes = 0usize;
        for record in self.records.iter_mut().rev() {
            let PublishedClipboard::File(file) = record else {
                continue;
            };
            let within_window = now_ms == 0 || file.timestamp_ms > min_timestamp_ms;
            for item in &mut file.items {
                if item.thumbnail.is_empty() {
                    continue;
                }
                if within_window
                    && kept_bytes.saturating_add(item.thumbnail.len())
                        <= MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES
                {
                    kept_bytes += item.thumbnail.len();
                } else {
                    item.thumbnail = Arc::from(&[][..]);
                }
            }
        }
    }

    pub(crate) fn ensure_latest_disk_image_loaded(&mut self, requested_seq: i32) {
        if self
            .records
            .iter()
            .any(|r| matches!(r, PublishedClipboard::File(_)))
        {
            return;
        }
        let Some(data_dir) = self.data_dir.as_ref() else {
            return;
        };
        let img_dir = data_dir.join("clipboard_images");
        let Ok(entries) = std::fs::read_dir(&img_dir) else {
            return;
        };
        let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() == 0 || meta.len() > MAX_CHANNEL_FILE_LEN as u64 {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if newest.as_ref().is_none_or(|(prev, _)| modified > *prev) {
                newest = Some((modified, path));
            }
        }
        let Some((_, path)) = newest else {
            return;
        };
        let staging_dir = data_dir.join(OUTBOUND_STAGING_DIR_NAME);
        let immutable_roots = vec![img_dir, data_dir.join("clipboard_runtime_images")];
        let Ok(staged) = StagedClipboardFile::stage_from_path(
            &staging_dir,
            &path,
            &immutable_roots,
            MAX_CHANNEL_FILE_LEN as u64,
        ) else {
            return;
        };
        let thumb = super::publication::image_thumbnail_from_file(staged.path(), staged.len());
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clipboard.png")
            .to_string();
        let seq = u8::try_from(requested_seq.clamp(0, 126)).unwrap_or(0);
        let now_ms = current_unix_ms();
        self.records
            .push_back(PublishedClipboard::File(PublishedFile {
                sequence_id: seq,
                timestamp_ms: now_ms,
                items: vec![PublishedFileItem {
                    item_id: 0,
                    mime_code: i32::from(MimeCode::Png as u8),
                    mime_type: "image/png".to_string(),
                    file_name,
                    source: staged.into_stream_source(),
                    thumbnail: Arc::from(thumb),
                }],
            }));
        self.prune_thumbnails(now_ms);
    }
}

impl Default for OutboundClipboardHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboundClipboardHistory {
    pub fn new() -> Self {
        Self::with_optional_data_dir(None)
    }

    /// 已绑定数据目录的会话才允许使用磁盘暂存快照与本地剪贴板图像缓存。
    pub fn with_data_dir(data_dir: &Path) -> Self {
        Self::with_optional_data_dir(Some(data_dir.to_path_buf()))
    }

    fn with_optional_data_dir(data_dir: Option<PathBuf>) -> Self {
        let seed = chrono::Utc::now().timestamp_millis().unsigned_abs();
        Self {
            inner: Arc::new(CacheMutex::with_repair(
                OutboundClipboardHistoryInner {
                    data_dir,
                    next_sequence_id: (seed % 127) as u8,
                    next_topic_sequence: (seed % 16) as u8,
                    records: VecDeque::new(),
                    prepared_commands: VecDeque::new(),
                },
                "出站剪贴板历史缓存",
                repair_outbound_history as fn(&mut OutboundClipboardHistoryInner),
            )),
        }
    }

    /// 清理过期或超出预算的缩略图并收缩内部队列容量。
    pub fn trim_idle_memory(&self) {
        self.trim_idle_memory_at(current_unix_ms());
    }

    /// 以指定时间戳清理缩略图并收缩队列容量（便于确定性单元测试）。
    pub(crate) fn trim_idle_memory_at(&self, now_ms: u64) {
        let mut inner = self.lock_inner();
        inner.prune_thumbnails(now_ms);
        inner.records.shrink_to_fit();
        inner.prepared_commands.shrink_to_fit();
    }

    /// 若历史中仍存在非空缩略图，返回距离全部当前缩略图退出 10 分钟窗口的剩余时长。
    pub(crate) fn next_thumbnail_expiry_delay(&self, now_ms: u64) -> Option<Duration> {
        let inner = self.lock_inner();
        let latest_ts = inner
            .records
            .iter()
            .filter_map(|record| match record {
                PublishedClipboard::File(file)
                    if file.items.iter().any(|it| !it.thumbnail.is_empty()) =>
                {
                    Some(file.timestamp_ms)
                }
                _ => None,
            })
            .max()?;
        let expires_at = latest_ts.saturating_add(THUMBNAIL_RETENTION_WINDOW_MS);
        let remain_ms = expires_at.saturating_sub(now_ms).max(1);
        Some(Duration::from_millis(remain_ms))
    }

    pub(crate) fn lock_inner(&self) -> MutexGuard<'_, OutboundClipboardHistoryInner> {
        self.inner.lock()
    }

    #[cfg(test)]
    pub fn record_text(&self, sequence_id: u8, text: &str) {
        let mut inner = self.lock_inner();
        let now_ms = current_unix_ms();
        // 会话标识由 (源设备 ID, 序列号) 组成，手机侧 2 分钟冲突窗口内不得保留同序列号的重复记录。
        inner
            .records
            .retain(|record| record.sequence_id() != sequence_id);
        inner.trim_for_incoming(text.len());
        inner
            .records
            .push_back(PublishedClipboard::Text(PublishedText {
                sequence_id,
                timestamp_ms: now_ms,
                text: text.to_owned(),
            }));
        inner.prune_thumbnails(now_ms);
    }

    /// 为指定 `command_seq` 分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录文本条目，
    /// 确保跨多个并发连接共享同一序列号。
    pub fn prepare_text_for_command(&self, command_seq: u64, text: &str) -> (u8, u8, TopicMessage) {
        let mut inner = self.lock_inner();
        if command_seq != 0 {
            if let Some(existing) = inner
                .prepared_commands
                .iter()
                .find(|entry| entry.command_seq == command_seq)
            {
                return (
                    existing.message_sequence,
                    existing.topic_sequence,
                    existing.topic_message.clone(),
                );
            }
        }
        let message_sequence = inner.next_sequence_id;
        let topic_sequence = inner.next_topic_sequence;
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        let topic_message = TopicMessage::new_text(message_sequence, text);
        let now_ms = current_unix_ms();
        inner
            .records
            .retain(|record| record.sequence_id() != message_sequence);
        inner.trim_for_incoming(text.len());
        inner
            .records
            .push_back(PublishedClipboard::Text(PublishedText {
                sequence_id: message_sequence,
                timestamp_ms: now_ms,
                text: text.to_owned(),
            }));
        inner.prune_thumbnails(now_ms);
        if command_seq != 0 {
            while inner.prepared_commands.len() >= MAX_HISTORY_ITEMS {
                inner.prepared_commands.pop_front();
            }
            inner
                .prepared_commands
                .push_back(PreparedCommandPublication {
                    command_seq,
                    message_sequence,
                    topic_sequence,
                    topic_message: topic_message.clone(),
                });
        }
        (message_sequence, topic_sequence, topic_message)
    }

    /// 为指定 `command_seq` 分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录单文件条目，
    /// 确保跨多个并发连接共享同一序列号。
    pub fn prepare_file_for_command(
        &self,
        command_seq: u64,
        mime_code: MimeCode,
        mime_type: &str,
        file_name: &str,
        data: Vec<u8>,
        thumbnail: Vec<u8>,
    ) -> anyhow::Result<(u8, u8, TopicMessage)> {
        self.prepare_stream_files_for_command(
            command_seq,
            vec![(
                file_name.to_owned(),
                mime_type.to_owned(),
                mime_code as u8,
                ChannelStreamSource::Bytes(Arc::from(data)),
                thumbnail,
            )],
        )
    }

    /// 为多文件剪贴板发布分配（或复用）一对 `(message_sequence, topic_sequence)` 并记录全部内存文件项。
    pub fn prepare_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, u8, Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<(u8, u8, TopicMessage)> {
        let files = files
            .into_iter()
            .map(|(name, mime_type, code, data, thumb)| {
                (
                    name,
                    mime_type,
                    code,
                    ChannelStreamSource::Bytes(Arc::from(data)),
                    thumb,
                )
            })
            .collect();
        self.prepare_stream_files_for_command(command_seq, files)
    }

    /// 为多文件（支持磁盘快照与纯内存来源）剪贴板发布分配序列号并登记全部文件项。
    pub(crate) fn prepare_stream_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, u8, ChannelStreamSource, Vec<u8>)>,
    ) -> anyhow::Result<(u8, u8, TopicMessage)> {
        if files.is_empty() {
            anyhow::bail!("Xiaomi clipboard file publication requires at least one file");
        }
        for (file_name, mime_type, _, source, _) in &files {
            let byte_len = source.byte_len();
            if byte_len == 0 || byte_len > MAX_CHANNEL_FILE_LEN {
                bail!("Xiaomi clipboard file must contain 1..={MAX_CHANNEL_FILE_LEN} bytes");
            }
            if file_name.is_empty() || mime_type.is_empty() {
                bail!("Xiaomi clipboard file metadata is incomplete");
            }
        }
        let mut inner = self.lock_inner();
        if command_seq != 0 {
            if let Some(prepared) = inner
                .prepared_commands
                .iter()
                .find(|item| item.command_seq == command_seq)
            {
                return Ok((
                    prepared.message_sequence,
                    prepared.topic_sequence,
                    prepared.topic_message.clone(),
                ));
            }
        }

        let message_sequence = inner.next_sequence_id;
        let topic_sequence = inner.next_topic_sequence;
        let topic_message = if files.len() == 1 {
            let (file_name, _, code, _, _) = &files[0];
            let mime_code = MimeCode::try_from(*code).unwrap_or(MimeCode::OctetStream);
            TopicMessage::new_file(message_sequence, file_name, mime_code)?
        } else {
            let items: Vec<(String, MimeCode)> = files
                .iter()
                .map(|(file_name, _, code, _, _)| {
                    let mime_code = MimeCode::try_from(*code).unwrap_or(MimeCode::OctetStream);
                    (file_name.clone(), mime_code)
                })
                .collect();
            TopicMessage::new_files(message_sequence, &items)?
        };
        inner.next_sequence_id = (inner.next_sequence_id + 1) % 127;
        inner.next_topic_sequence = (inner.next_topic_sequence + 1) % 16;
        inner
            .records
            .retain(|record| record.sequence_id() != message_sequence);
        let incoming_bytes: usize = files
            .iter()
            .map(|(name, mime, _, source, thumb)| {
                name.len() + mime.len() + source.byte_len() + thumb.len()
            })
            .sum();
        inner.trim_for_incoming(incoming_bytes);
        let now_ms = current_unix_ms();
        let items: Vec<PublishedFileItem> = files
            .into_iter()
            .enumerate()
            .map(
                |(idx, (file_name, mime_type, mime_code, source, thumbnail))| PublishedFileItem {
                    item_id: idx as i32,
                    mime_code: i32::from(mime_code),
                    mime_type,
                    file_name,
                    source,
                    thumbnail: Arc::from(thumbnail),
                },
            )
            .collect();
        inner
            .records
            .push_back(PublishedClipboard::File(PublishedFile {
                sequence_id: message_sequence,
                timestamp_ms: now_ms,
                items,
            }));
        inner.prune_thumbnails(now_ms);
        if command_seq != 0 {
            while inner.prepared_commands.len() >= MAX_HISTORY_ITEMS {
                inner.prepared_commands.pop_front();
            }
            inner
                .prepared_commands
                .push_back(PreparedCommandPublication {
                    command_seq,
                    message_sequence,
                    topic_sequence,
                    topic_message: topic_message.clone(),
                });
        }
        Ok((message_sequence, topic_sequence, topic_message))
    }

    /// 解析单条已认证原始业务通道报文，返回符合 Android `Packet.fromBytes` 预期的 protobuf 响应。
    /// 作为旧版逻辑业务路由的兼容入口；文件流需走专用 Socket 通道，因此不通过该纯字节接口返回。
    pub fn handle_request(&self, bytes: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(match self.handle_channel_request(bytes)? {
            Some(ChannelResponse::Bytes(bytes)) => Some(bytes),
            Some(ChannelResponse::File(file_item)) => {
                if std::env::var_os("XIAOMI_CHANNEL_TRACE").is_some() {
                    eprintln!(
                        "TRACE Xiaomi logical file request item_id={} len={}",
                        file_item.item_id,
                        file_item.byte_len()
                    );
                }
                None
            }
            None => None,
        })
    }

    pub(crate) fn handle_channel_request(
        &self,
        bytes: &[u8],
    ) -> anyhow::Result<Option<ChannelResponse>> {
        let request = ChannelMessage::decode(bytes)
            .context("decode Xiaomi universalClipboard business request")?;
        let response = match (request.message_type, request.body) {
            (value, Some(channel_message::Body::RequestThumbnailInfo(request)))
                if value == MessageType::RequestThumbnailInfo as i32 =>
            {
                self.thumbnail_response(request.timestamp)
            }
            (value, Some(channel_message::Body::RequestTextContent(request)))
                if value == MessageType::RequestTextContent as i32 =>
            {
                self.text_response(request)
            }
            (value, Some(channel_message::Body::RequestFileInfo(request)))
                if value == MessageType::RequestFileInfo as i32 =>
            {
                self.file_info_response(request)
            }
            (value, Some(channel_message::Body::RequestFileContent(request)))
                if value == MessageType::RequestFileContent as i32 =>
            {
                return Ok(Some(self.file_content_response(request)));
            }
            _ => return Ok(None),
        };
        Ok(Some(ChannelResponse::Bytes(response.encode_to_vec())))
    }

    pub(crate) fn thumbnail_response(&self, after_timestamp_ms: u64) -> ChannelMessage {
        let mut inner = self.lock_inner();
        let now_ms = current_unix_ms();
        inner.prune_thumbnails(now_ms);
        let latest_sequence_id = inner
            .records
            .back()
            .map(|r| i32::from(r.sequence_id()))
            .unwrap_or(0);
        let min_timestamp_ms = if now_ms > 0 {
            after_timestamp_ms.max(now_ms.saturating_sub(THUMBNAIL_RETENTION_WINDOW_MS))
        } else {
            after_timestamp_ms
        };
        let mut cumulative_thumbnail_bytes = 0usize;
        let detail_data: Vec<ThumbnailDetailData> = inner
            .records
            .iter()
            .filter(|record| record.timestamp_ms() > min_timestamp_ms)
            .map(|record| match record {
                PublishedClipboard::Text(record) => {
                    let utf16: Vec<u16> = record.text.encode_utf16().collect();
                    let complete = utf16.len() <= THUMBNAIL_TEXT_CHARS;
                    let preview =
                        String::from_utf16_lossy(&utf16[..utf16.len().min(THUMBNAIL_TEXT_CHARS)]);
                    ThumbnailDetailData {
                        sequence_id: i32::from(record.sequence_id),
                        timestamp: record.timestamp_ms,
                        thumbnail_data: vec![ThumbnailData {
                            mime_type: TEXT_MIME_CODE,
                            file_name: String::new(),
                            data_size: 0,
                            transfer_data: preview.into_bytes(),
                            is_complete_data: complete,
                        }],
                    }
                }
                PublishedClipboard::File(record) => ThumbnailDetailData {
                    sequence_id: i32::from(record.sequence_id),
                    timestamp: record.timestamp_ms,
                    thumbnail_data: record
                        .items
                        .iter()
                        .map(|it| {
                            let transfer_data = if !it.thumbnail.is_empty()
                                && cumulative_thumbnail_bytes.saturating_add(it.thumbnail.len())
                                    <= MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES
                            {
                                cumulative_thumbnail_bytes += it.thumbnail.len();
                                it.thumbnail.as_ref().to_vec()
                            } else {
                                Vec::new()
                            };
                            ThumbnailData {
                                mime_type: it.mime_code,
                                file_name: it.file_name.clone(),
                                data_size: u64::try_from(it.byte_len()).unwrap_or(u64::MAX),
                                transfer_data,
                                is_complete_data: it.file_name.is_empty()
                                    && !it.thumbnail.is_empty(),
                            }
                        })
                        .collect(),
                },
            })
            .collect();
        let response_status = if detail_data.is_empty() { 1 } else { 0 };
        ChannelMessage {
            message_type: MessageType::ResponseThumbnailInfo as i32,
            body: Some(channel_message::Body::ResponseThumbnailInfo(
                ResponseThumbnailInfo {
                    latest_sequence_id,
                    detail_data,
                    response_status,
                },
            )),
        }
    }

    pub(crate) fn text_response(&self, request: RequestTextContent) -> ChannelMessage {
        let inner = self.lock_inner();
        let text = (request.item_id == 0
            && (request.mime_type == TEXT_MIME_CODE || request.mime_type == HTML_MIME_CODE))
            .then(|| {
                inner
                    .records
                    .iter()
                    .rev()
                    .find_map(|record| match record {
                        PublishedClipboard::Text(record)
                            if i32::from(record.sequence_id) == request.sequence_id =>
                        {
                            Some(record)
                        }
                        _ => None,
                    })
                    .or_else(|| match inner.records.back() {
                        Some(PublishedClipboard::Text(record)) => Some(record),
                        _ => None,
                    })
            })
            .flatten();
        let response = match text {
            Some(record) => ResponseTextContent {
                sequence_id: request.sequence_id,
                item_id: request.item_id,
                mime_type: request.mime_type,
                response_status: 0,
                text_content: record.text.clone(),
            },
            None => ResponseTextContent {
                sequence_id: request.sequence_id,
                item_id: request.item_id,
                mime_type: request.mime_type,
                response_status: 1,
                text_content: String::new(),
            },
        };
        ChannelMessage {
            message_type: MessageType::ResponseTextContent as i32,
            body: Some(channel_message::Body::ResponseTextContent(response)),
        }
    }

    pub(crate) fn file_info_response(&self, request: RequestFileInfo) -> ChannelMessage {
        let mut inner = self.lock_inner();
        inner.ensure_latest_disk_image_loaded(request.sequence_id);
        let file = inner
            .records
            .iter()
            .rev()
            .find_map(|record| match record {
                PublishedClipboard::File(record)
                    if i32::from(record.sequence_id) == request.sequence_id =>
                {
                    Some(record)
                }
                _ => None,
            })
            .or_else(|| {
                inner.records.iter().rev().find_map(|record| match record {
                    PublishedClipboard::File(record) => Some(record),
                    _ => None,
                })
            });
        let (response_status, file_info_map) = match file {
            Some(file) => {
                let map = file
                    .items
                    .iter()
                    .map(|it| {
                        (
                            it.item_id,
                            FileInfo {
                                file_names: it.file_name.clone(),
                                file_sizes: u64::try_from(it.byte_len()).unwrap_or(u64::MAX),
                            },
                        )
                    })
                    .collect();
                (0, map)
            }
            None => (1, HashMap::new()),
        };
        ChannelMessage {
            message_type: MessageType::ResponseFileInfo as i32,
            body: Some(channel_message::Body::ResponseFileInfo(ResponseFileInfo {
                sequence_id: request.sequence_id,
                response_status,
                file_info_map,
            })),
        }
    }

    pub(crate) fn file_content_response(&self, request: RequestFileContent) -> ChannelResponse {
        let mut inner = self.lock_inner();
        inner.ensure_latest_disk_image_loaded(request.sequence_id);
        let item = inner
            .records
            .iter()
            .rev()
            .find_map(|record| match record {
                PublishedClipboard::File(record)
                    if i32::from(record.sequence_id) == request.sequence_id =>
                {
                    record.get_item(request.item_id).cloned()
                }
                _ => None,
            })
            .or_else(|| {
                inner.records.iter().rev().find_map(|record| match record {
                    PublishedClipboard::File(record) => record
                        .get_item(request.item_id)
                        .or_else(|| record.items.first())
                        .cloned(),
                    _ => None,
                })
            });
        let valid_item = item.filter(|item| match &item.source {
            ChannelStreamSource::Bytes(_) => true,
            ChannelStreamSource::File { path, len, .. } => std::fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.len() >= *len as u64),
        });
        match valid_item {
            Some(item) => ChannelResponse::File(ChannelStreamPayload {
                item_id: item.item_id,
                mime_type: item.mime_type,
                file_name: item.file_name,
                source: item.source,
            }),
            None => ChannelResponse::Bytes(
                ChannelMessage {
                    message_type: MessageType::ResponseFileContent as i32,
                    body: Some(channel_message::Body::ResponseFileContent(
                        ResponseFileContent {
                            sequence_id: request.sequence_id,
                            item_id: request.item_id,
                            response_status: 1,
                        },
                    )),
                }
                .encode_to_vec(),
            ),
        }
    }
}

impl ClipboardSessionSink for OutboundClipboardHistory {
    fn prepare_text_for_command(&self, command_seq: u64, text: &str) -> anyhow::Result<Vec<u8>> {
        let (_, topic_sequence, message) = OutboundClipboardHistory::prepare_text_for_command(self, command_seq, text);
        build_universal_clipboard_sync_frame(topic_sequence, &message.to_message_data()?)
    }
    fn prepare_stream_files_for_command(
        &self,
        command_seq: u64,
        files: Vec<(String, String, ChannelStreamSource, Vec<u8>)>,
    ) -> anyhow::Result<Vec<u8>> {
        let files = files
            .into_iter()
            .map(|(name, mime_type, source, thumbnail)| {
                let mime_code = MimeCode::from_file_mime_or_default(&mime_type) as u8;
                (name, mime_type, mime_code, source, thumbnail)
            })
            .collect();
        let (_, topic_sequence, message) =
            OutboundClipboardHistory::prepare_stream_files_for_command(self, command_seq, files)?;
        build_universal_clipboard_sync_frame(topic_sequence, &message.to_message_data()?)
    }
    fn handle_channel_request(&self, bytes: &[u8]) -> anyhow::Result<Option<ChannelResponse>> {
        OutboundClipboardHistory::handle_channel_request(self, bytes)
    }
}

#[cfg(test)]
mod staging_and_thumbnail_tests {
    use super::*;

    fn total_retained_thumbnail_bytes(history: &OutboundClipboardHistory) -> usize {
        let inner = history.lock_inner();
        inner
            .records
            .iter()
            .map(|record| match record {
                PublishedClipboard::File(file) => {
                    file.items.iter().map(|it| it.thumbnail.len()).sum::<usize>()
                }
                PublishedClipboard::Text(_) => 0,
            })
            .sum()
    }

    fn count_staging_entries(data_dir: &Path) -> usize {
        let dir = data_dir.join(OUTBOUND_STAGING_DIR_NAME);
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().count())
            .unwrap_or(0)
    }

    #[test]
    fn staged_snapshot_isolates_source_overwrite_and_deletion() {
        let root = std::env::temp_dir().join(format!(
            "clipboard-stage-isolate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source_path = root.join("source.bin");
        let original = b"fixture-original-payload-0123456789".to_vec();
        std::fs::write(&source_path, &original).unwrap();

        let history = OutboundClipboardHistory::with_data_dir(&root);
        let staging_dir = root.join(OUTBOUND_STAGING_DIR_NAME);
        let staged = StagedClipboardFile::stage_from_path(
            &staging_dir,
            &source_path,
            &[],
            MAX_CHANNEL_FILE_LEN as u64,
        )
        .unwrap();
        let (seq, _, _) = history
            .prepare_stream_files_for_command(
                0,
                vec![(
                    "source.bin".into(),
                    "application/octet-stream".into(),
                    MimeCode::OctetStream as u8,
                    staged.into_stream_source(),
                    Vec::new(),
                )],
            )
            .unwrap();

        // 发布后立即覆写并删除源文件，快照必须保持发布时刻的精确字节与长度。
        std::fs::write(&source_path, b"mutated").unwrap();
        std::fs::remove_file(&source_path).unwrap();

        let info_msg = history.file_info_response(RequestFileInfo {
            sequence_id: i32::from(seq),
        });
        let Some(channel_message::Body::ResponseFileInfo(info)) = info_msg.body else {
            panic!("应返回 ResponseFileInfo");
        };
        assert_eq!(info.response_status, 0);
        assert_eq!(info.file_info_map[&0].file_sizes, original.len() as u64);

        let ChannelResponse::File(payload) = history.file_content_response(RequestFileContent {
            sequence_id: i32::from(seq),
            item_id: 0,
        }) else {
            panic!("应返回文件流载荷");
        };
        assert_eq!(payload.byte_len(), original.len());
        let mut received = Vec::new();
        payload.open_reader().unwrap().read_to_end(&mut received).unwrap();
        assert_eq!(received, original);

        drop(payload);
        drop(history);
        assert_eq!(count_staging_entries(&root), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn in_flight_stream_keeps_staged_file_alive_across_eviction_and_cleans_up_on_close() {
        let root = std::env::temp_dir().join(format!(
            "clipboard-stage-keepalive-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source_path = root.join("evicted.bin");
        let original: Vec<u8> = (0..131_072u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source_path, &original).unwrap();

        let history = OutboundClipboardHistory::with_data_dir(&root);
        let staging_dir = root.join(OUTBOUND_STAGING_DIR_NAME);
        let staged = StagedClipboardFile::stage_from_path(
            &staging_dir,
            &source_path,
            &[],
            MAX_CHANNEL_FILE_LEN as u64,
        )
        .unwrap();
        let (seq, _, _) = history
            .prepare_stream_files_for_command(
                0,
                vec![(
                    "evicted.bin".into(),
                    "application/octet-stream".into(),
                    MimeCode::OctetStream as u8,
                    staged.into_stream_source(),
                    Vec::new(),
                )],
            )
            .unwrap();
        assert_eq!(count_staging_entries(&root), 1);

        // 打开流读取器并释放 ChannelStreamPayload，再连续发布 50 条记录将该文件挤出历史。
        let ChannelResponse::File(payload) = history.file_content_response(RequestFileContent {
            sequence_id: i32::from(seq),
            item_id: 0,
        }) else {
            panic!("应返回文件流载荷");
        };
        let mut reader = payload.open_reader().unwrap();
        drop(payload);

        for idx in 0..MAX_HISTORY_ITEMS {
            history.prepare_text_for_command(0, &format!("fixture-evict-{idx}"));
        }
        assert_eq!(
            count_staging_entries(&root),
            1,
            "在途流尚未关闭前不得提前删除暂存文件"
        );

        let mut streamed = Vec::new();
        reader.read_to_end(&mut streamed).unwrap();
        assert_eq!(streamed, original);

        // 流关闭后最后一个 Arc<StagedClipboardFile> 析构，暂存文件自动删除清零。
        drop(reader);
        assert_eq!(count_staging_entries(&root), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn thumbnail_budget_caps_resident_bytes_and_window_expiry_drops_to_zero() {
        let history = OutboundClipboardHistory::new();
        let thumb_200k = vec![0xABu8; 200 * 1024];

        for idx in 0..6 {
            history
                .prepare_file_for_command(
                    0,
                    MimeCode::Png,
                    "image/png",
                    &format!("fixture-{idx}.png"),
                    vec![1, 2, 3, 4],
                    thumb_200k.clone(),
                )
                .unwrap();
            assert!(
                total_retained_thumbnail_bytes(&history) <= MAX_THUMBNAIL_PAYLOAD_BUDGET_BYTES,
                "常驻缩略图总字节不得超过 768 KiB"
            );
        }
        // 3 * 200 KiB = 600 KiB <= 768 KiB，第 4 条开始被淘汰。
        assert_eq!(total_retained_thumbnail_bytes(&history), 600 * 1024);

        let future_ms = current_unix_ms() + THUMBNAIL_RETENTION_WINDOW_MS + 1_000;
        history.trim_idle_memory_at(future_ms);
        assert_eq!(total_retained_thumbnail_bytes(&history), 0);
        assert!(history.next_thumbnail_expiry_delay(future_ms).is_none());

        // 缩略图释放后原文件元数据与内容拉取仍完整保留。
        let ChannelResponse::File(payload) = history.file_content_response(RequestFileContent {
            sequence_id: 0,
            item_id: 0,
        }) else {
            panic!("缩略图淘汰后文件条目应仍可拉取");
        };
        assert_eq!(payload.byte_len(), 4);
    }
}
