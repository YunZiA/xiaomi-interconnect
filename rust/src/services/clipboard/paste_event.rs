//! On-demand remote clipboard paste (`VirtualPasteEvent`).
//!
//! Mirrors `com.xiaomi.dist.universalclipboardservice.client.VirtualPasteEvent`:
//! a virtual paste opens/reuses the authenticated Channel SDK stream and pulls
//! the selected history item (`RequestTextContent` or `RequestFileInfo` →
//! `RequestFileContent`), reporting progress to the UI and failing after
//! `TIME_OUT = 20000` ms.
//!
//! The wire messages themselves already live in this module
//! (`encode_request_text_content`, `encode_request_file_info`, …); this file
//! provides the state machine and the requester contract the runtime fills in
//! with the real KCP-backed client.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::services::clipboard::topic_payload::MimeCode;

/// `VirtualPasteEvent.TIME_OUT`.
pub const VIRTUAL_PASTE_TIMEOUT: Duration = Duration::from_secs(20);

/// `VirtualPasteEvent.SYNC_START` / `SYNC_PROGRESS_UPDATE` / `SYNC_FINISH`.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncProgress {
    /// SYNC_START — dialog shows the source device name.
    Start { device_name: String },
    /// SYNC_PROGRESS_UPDATE — bytes pulled so far.
    Progress { completed: u64, total: u64 },
    /// SYNC_FINISH — `success` mirrors `isProgress100()`.
    Finished { success: bool },
}

/// Progress listener (`SessionProgressListener`).
pub trait SyncProgressListener: Send + Sync {
    fn on_progress(&self, progress: SyncProgress);
}

/// Transport-facing operations a virtual paste needs.
///
/// Implemented by the runtime on top of [`super::UniversalClipboardChannelClient`]
/// so this state machine stays transport-agnostic and unit-testable.
pub type RequesterFuture<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

pub trait RemoteClipboardRequester: Send + Sync {
    /// `RequestTextContent` for one history item; returns the pulled text.
    fn request_text<'a>(
        &'a self,
        device_id: &'a str,
        sequence_id: i32,
        item_id: i32,
        mime_type: i32,
    ) -> RequesterFuture<'a, String>;

    /// `RequestFileInfo` + `RequestFileContent` for one history item.
    fn request_file<'a>(
        &'a self,
        device_id: &'a str,
        sequence_id: i32,
        item_id: i32,
    ) -> RequesterFuture<'a, Vec<u8>>;
}

/// Clipboard item to pull, as advertised by the peer's topic message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteTarget {
    pub sequence_id: i32,
    pub item_id: i32,
    /// `MimeCode` value (`0xec` text, `0xed` HTML, `0xef` text+HTML mapped to
    /// `0xec` on request, file MIME codes otherwise).
    pub mime_type: i32,
    /// `true` when the item is a file/image advertisement.
    pub is_file: bool,
}

/// One virtual paste run.
pub struct VirtualPasteEvent {
    requester: Arc<dyn RemoteClipboardRequester>,
    listener: Option<Arc<dyn SyncProgressListener>>,
    timeout: Duration,
}

/// Result of a virtual paste.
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

    /// Pull `target` from `device_id`, reporting start/progress/finish.
    ///
    /// `device_name` is used only for the start notification, matching
    /// `DialogActivity`'s `KEY_DEVICE_NAME` extra.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeRequester {
        text: Mutex<Option<String>>,
        file: Mutex<Option<Vec<u8>>>,
        delay: Duration,
    }

    impl RemoteClipboardRequester for FakeRequester {
        fn request_text<'a>(
            &'a self,
            _device_id: &'a str,
            _sequence_id: i32,
            _item_id: i32,
            _mime_type: i32,
        ) -> RequesterFuture<'a, String> {
            Box::pin(async move {
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.text
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("no text"))
            })
        }

        fn request_file<'a>(
            &'a self,
            _device_id: &'a str,
            _sequence_id: i32,
            _item_id: i32,
        ) -> RequesterFuture<'a, Vec<u8>> {
            Box::pin(async move {
                self.file
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("no file"))
            })
        }
    }

    struct Recorder(Mutex<Vec<SyncProgress>>);

    impl SyncProgressListener for Recorder {
        fn on_progress(&self, progress: SyncProgress) {
            self.0.lock().unwrap().push(progress);
        }
    }

    fn target(is_file: bool) -> PasteTarget {
        PasteTarget {
            sequence_id: 7,
            item_id: 1,
            mime_type: 0x9d,
            is_file,
        }
    }

    #[tokio::test]
    async fn text_paste_reports_start_progress_finish() {
        let requester = Arc::new(FakeRequester {
            text: Mutex::new(Some("hello".into())),
            file: Mutex::new(None),
            delay: Duration::ZERO,
        });
        let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
        let event = VirtualPasteEvent::new(requester).with_listener(recorder.clone());
        let result = event.run("phone", "Xiaomi 17", target(false)).await.unwrap();
        assert_eq!(result, PasteResult::Text("hello".into()));
        assert_eq!(
            *recorder.0.lock().unwrap(),
            vec![
                SyncProgress::Start {
                    device_name: "Xiaomi 17".into()
                },
                SyncProgress::Progress {
                    completed: 5,
                    total: 5
                },
                SyncProgress::Finished { success: true },
            ]
        );
    }

    #[tokio::test]
    async fn file_paste_returns_bytes_and_timeout_fails_closed() {
        let requester = Arc::new(FakeRequester {
            text: Mutex::new(None),
            file: Mutex::new(Some(vec![1, 2, 3])),
            delay: Duration::ZERO,
        });
        let event = VirtualPasteEvent::new(requester.clone());
        assert_eq!(
            event.run("phone", "phone", target(true)).await.unwrap(),
            PasteResult::File(vec![1, 2, 3])
        );

        let slow = Arc::new(FakeRequester {
            text: Mutex::new(Some("late".into())),
            file: Mutex::new(None),
            delay: Duration::from_millis(50),
        });
        let event = VirtualPasteEvent::new(slow).with_timeout(Duration::from_millis(10));
        assert!(event.run("phone", "phone", target(false)).await.is_err());
    }

    #[tokio::test]
    async fn text_and_html_paste_requests_universal_text_mime() {
        use std::sync::atomic::{AtomicI32, Ordering};
        struct MimeRecordingRequester {
            observed_mime: AtomicI32,
        }
        impl RemoteClipboardRequester for MimeRecordingRequester {
            fn request_text<'a>(
                &'a self,
                _device_id: &'a str,
                _sequence_id: i32,
                _item_id: i32,
                mime_type: i32,
            ) -> RequesterFuture<'a, String> {
                self.observed_mime.store(mime_type, Ordering::SeqCst);
                Box::pin(async { Ok("plain".into()) })
            }
            fn request_file<'a>(
                &'a self,
                _device_id: &'a str,
                _sequence_id: i32,
                _item_id: i32,
            ) -> RequesterFuture<'a, Vec<u8>> {
                Box::pin(async { anyhow::bail!("unexpected") })
            }
        }

        let requester = Arc::new(MimeRecordingRequester {
            observed_mime: AtomicI32::new(-1),
        });
        let event = VirtualPasteEvent::new(requester.clone());
        let target = PasteTarget {
            sequence_id: 3,
            item_id: 0,
            mime_type: i32::from(MimeCode::TextAndHtml.as_u8()),
            is_file: false,
        };
        let res = event.run("phone", "Phone", target).await.unwrap();
        assert_eq!(res, PasteResult::Text("plain".into()));
        assert_eq!(
            requester.observed_mime.load(Ordering::SeqCst),
            i32::from(MimeCode::Text.as_u8())
        );
    }
}
