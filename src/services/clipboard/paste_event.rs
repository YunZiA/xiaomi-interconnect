//! 按需拉取远端剪贴板内容（对应 `VirtualPasteEvent`）。
//!
//! 对齐 `com.xiaomi.dist.universalclipboardservice.client.VirtualPasteEvent`：
//! 虚拟粘贴复用已认证的通道连接，按需拉取选定历史条目（`RequestTextContent` 或
//! `RequestFileInfo` → `RequestFileContent`），向 UI 报告进度并在超过
//! `TIME_OUT = 20000` ms 后超时失败。
//!
//! 本文件仅封装与具体传输无关的状态机和 [`RemoteClipboardRequester`] 契约，
//! 便于单元测试与运行时 KCP 客户端解耦。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::services::clipboard::topic_payload::MimeCode;

/// 虚拟粘贴超时上限（对应 `VirtualPasteEvent.TIME_OUT`）。
pub const VIRTUAL_PASTE_TIMEOUT: Duration = Duration::from_secs(20);

/// 同步进度事件（对应 `VirtualPasteEvent.SYNC_START` / `SYNC_PROGRESS_UPDATE` / `SYNC_FINISH`）。
#[derive(Debug, Clone, PartialEq)]
pub enum SyncProgress {
    /// `SYNC_START`：通知界面展示来源设备名。
    Start { device_name: String },
    /// `SYNC_PROGRESS_UPDATE`：已拉取字节数与总字节数。
    Progress { completed: u64, total: u64 },
    /// `SYNC_FINISH`：`success` 对应 `isProgress100()`。
    Finished { success: bool },
}

/// 同步进度监听器（对应 `SessionProgressListener`）。
pub trait SyncProgressListener: Send + Sync {
    fn on_progress(&self, progress: SyncProgress);
}

/// 虚拟粘贴依赖的传输层拉取接口，由运行时基于 `ChannelRpcClient` 实现以保持状态机可测。
pub type RequesterFuture<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

pub trait RemoteClipboardRequester: Send + Sync {
    /// 对单个历史条目发起 `RequestTextContent`，返回拉取到的完整文本。
    fn request_text<'a>(
        &'a self,
        device_id: &'a str,
        sequence_id: i32,
        item_id: i32,
        mime_type: i32,
    ) -> RequesterFuture<'a, String>;

    /// 对单个历史条目依次发起 `RequestFileInfo` 与 `RequestFileContent`。
    fn request_file<'a>(
        &'a self,
        device_id: &'a str,
        sequence_id: i32,
        item_id: i32,
    ) -> RequesterFuture<'a, Vec<u8>>;
}

/// 待从对端主题公告中拉取的剪贴板条目描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteTarget {
    pub sequence_id: i32,
    pub item_id: i32,
    /// `MimeCode` 值（`0xec` 文本、`0xed` HTML、`0xef` 文本+HTML 请求时映射为 `0xec`，其余为文件 MIME 码）。
    pub mime_type: i32,
    /// 是否为文件或图片条目公告。
    pub is_file: bool,
}

/// 单次虚拟粘贴执行器。
pub struct VirtualPasteEvent {
    requester: Arc<dyn RemoteClipboardRequester>,
    listener: Option<Arc<dyn SyncProgressListener>>,
    timeout: Duration,
}

/// 虚拟粘贴拉取结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteResult {
    Text(String),
    File(Vec<u8>),
}

impl VirtualPasteEvent {
    pub fn new(requester: Arc<dyn RemoteClipboardRequester>) -> Self {
        Self {
            requester,
            listener: None,
            timeout: VIRTUAL_PASTE_TIMEOUT,
        }
    }

    pub fn with_listener(mut self, listener: Arc<dyn SyncProgressListener>) -> Self {
        self.listener = Some(listener);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn notify(&self, progress: SyncProgress) {
        if let Some(listener) = &self.listener {
            listener.on_progress(progress);
        }
    }

    /// 从 `device_id` 拉取指定 `target`，并全程上报 Start/Progress/Finished 进度；
    /// `device_name` 仅用于起始通知展示（对应 `DialogActivity` 的 `KEY_DEVICE_NAME`）。
    pub async fn run(
        &self,
        device_id: &str,
        device_name: &str,
        target: PasteTarget,
    ) -> anyhow::Result<PasteResult> {
        self.notify(SyncProgress::Start {
            device_name: device_name.to_owned(),
        });

        let operation = async {
            if target.is_file {
                let bytes = self
                    .requester
                    .request_file(device_id, target.sequence_id, target.item_id)
                    .await?;
                let total = bytes.len() as u64;
                self.notify(SyncProgress::Progress {
                    completed: total,
                    total,
                });
                Ok(PasteResult::File(bytes))
            } else {
                let request_mime = if target.mime_type == i32::from(MimeCode::TextAndHtml.as_u8())
                    || target.mime_type == 0
                {
                    i32::from(MimeCode::Text.as_u8())
                } else {
                    target.mime_type
                };
                let text = self
                    .requester
                    .request_text(
                        device_id,
                        target.sequence_id,
                        target.item_id,
                        request_mime,
                    )
                    .await?;
                let total = text.len() as u64;
                self.notify(SyncProgress::Progress {
                    completed: total,
                    total,
                });
                Ok(PasteResult::Text(text))
            }
        };

        let result = tokio::time::timeout(self.timeout, operation).await;
        match result {
            Ok(Ok(value)) => {
                self.notify(SyncProgress::Finished { success: true });
                Ok(value)
            }
            Ok(Err(error)) => {
                self.notify(SyncProgress::Finished { success: false });
                Err(error)
            }
            Err(_) => {
                self.notify(SyncProgress::Finished { success: false });
                anyhow::bail!("virtual paste timed out after {:?}", self.timeout)
            }
        }
    }
}

