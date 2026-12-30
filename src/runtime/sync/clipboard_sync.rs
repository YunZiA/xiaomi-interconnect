//! 出站通用剪贴板（Universal Clipboard）同步：经 WLAN KCP 与 BLE 5.0 广播同步文本与文件。


use crate::runtime::Runtime;
use crate::host::device_profile::Business;
use crate::host::logging::{Operation, Reason, Stage, Timer, Trace};
use crate::services::clipboard::publication::ClipboardFilePublication;
use crate::services::clipboard::topic_payload::TopicMessage;
use super::inferred_clipboard_file_mime;
use std::path::Path;
use std::sync::Arc;

#[cfg(test)]
mod tests;

impl Runtime {
    pub(super) fn clipboard_publication_allowed(&self, identity_revision: u64) -> bool {
        use interconnect_core::sdk::host_adapter::HostAdapter;
        !self.is_closed()
            && self.transport.service_requested.load(std::sync::atomic::Ordering::Acquire)
            && self.sdk_host.identity_enrolled()
            && self.sdk_host.snapshot().identity_revision == identity_revision
    }

    fn finish_clipboard_publication(&self, result: anyhow::Result<bool>) -> bool {
        result.unwrap_or_else(|error| {
            tracing::debug!(%error, "剪贴板主题未发布");
            false
        })
    }

    pub(crate) fn send_xiaomi_text(self: &Arc<Self>, text: &str) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        if text.is_empty() {
            self.set_last_error("Cannot send an empty Xiaomi clipboard event");
            return Err(-1);
        }
        if TopicMessage::new_text(0, text).to_message_data().is_err() {
            self.set_last_error("Clipboard text is not a valid Xiaomi universalClipboard payload");
            return Err(-1);
        }
        let (primary_ok, ble_dispatched) = Trace::background(Operation::Clipboard).run(|| {
            let timer = Timer::start(Stage::Publish);
            let result = self.clipboard.outbound.text(
                text,
                || self.business_engine(Business::Clipboard),
                |revision| self.clipboard_publication_allowed(revision),
            );
            let primary = self.finish_clipboard_publication(result);
            let ble = self.dispatch_ble_only_clipboard_text(text);
            timer.finish((!primary && !ble).then_some(Reason::Unavailable));
            (primary, ble)
        });
        if primary_ok || ble_dispatched {
            *self.last_error.lock() = None;
            self.changes.notify(crate::application_events::Domain::Device);
            return Ok(());
        }
        self.set_last_error("Xiaomi MessageCenter is not connected");
        Err(-2)
    }

    pub(crate) fn refresh_ble_device_advertisement(&self) {
        if let Some(publisher) = self.engine.ble_advertisement_publisher() {
            if let Err(error) = publisher.refresh() {
                tracing::warn!(?error, "无法立即刷新本机名称 BLE 广播");
            }
        }
    }


    pub(crate) fn send_xiaomi_file(
        self: &Arc<Self>,
        path: &str,
        requested_mime: Option<&str>,
    ) -> Result<(), i32> {
        self.send_xiaomi_file_with_thumbnail(path, requested_mime, None)
    }

    pub(crate) fn send_xiaomi_file_with_thumbnail(
        self: &Arc<Self>,
        path: &str,
        requested_mime: Option<&str>,
        precomputed_thumbnail: Option<Vec<u8>>,
    ) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
        let path = Path::new(path);
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(_) => {
                self.set_last_error("Clipboard file does not exist or cannot be opened");
                return Err(-1);
            }
        };
        let metadata = match canonical.metadata() {
            Ok(metadata)
                if metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_FILE_BYTES =>
            {
                metadata
            }
            _ => {
                self.set_last_error("Clipboard file size must be between 1 byte and 64 MiB");
                return Err(-1);
            }
        };
        let _ = metadata;
        let Some(file_name) = canonical
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && !value.as_bytes().contains(&0))
        else {
            self.set_last_error("Clipboard file name is invalid");
            return Err(-1);
        };
        let mime_type = requested_mime
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| inferred_clipboard_file_mime(&canonical));
        let mut mime_code = crate::services::clipboard::topic_payload::MimeCode::from_mime_str(mime_type)
            .unwrap_or(crate::services::clipboard::topic_payload::MimeCode::OctetStream);
        if matches!(
            mime_code,
            crate::services::clipboard::topic_payload::MimeCode::Text
                | crate::services::clipboard::topic_payload::MimeCode::Html
                | crate::services::clipboard::topic_payload::MimeCode::TextAndHtml
        ) {
            mime_code = crate::services::clipboard::topic_payload::MimeCode::OctetStream;
        }
        let mime_type = mime_code.to_mime_str();
        let accepted = self.publish_clipboard_files(vec![ClipboardFilePublication {
            path: canonical.clone(),
            file_name: file_name.to_string(),
            mime_type: mime_type.to_string(),
            precomputed_thumbnail,
        }], Some((file_name, mime_code)));

        if accepted {
            *self.last_error.lock() = None;
            self.changes.notify(crate::application_events::Domain::Device);
            return Ok(());
        }

        self.set_last_error("Xiaomi realtime service and BLE are unavailable");
        Err(-2)
    }


    pub(crate) fn send_xiaomi_files(
        self: &Arc<Self>,
        paths: &[String],
    ) -> Result<(), i32> {
        if !self.cross_device_flow_enabled()
            || !self.clipboard_sync_enabled()
        {
            return Ok(());
        }
        const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
        if paths.is_empty() {
            self.set_last_error("Clipboard file list is empty");
            return Err(-1);
        }
        if paths.len() > 7 {
            self.set_last_error("Xiaomi clipboard supports at most 7 file items");
            return Err(-1);
        }
        let mut items: Vec<ClipboardFilePublication> = Vec::with_capacity(paths.len());
        for raw_path in paths {
            let path = Path::new(raw_path);
            let canonical = match path.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    self.set_last_error("Clipboard file does not exist or cannot be opened");
                    return Err(-1);
                }
            };
            match canonical.metadata() {
                Ok(metadata)
                    if metadata.is_file()
                        && metadata.len() > 0
                        && metadata.len() <= MAX_FILE_BYTES => {}
                _ => {
                    self.set_last_error(
                        "Each clipboard file must be between 1 byte and 64 MiB",
                    );
                    return Err(-1);
                }
            }
            let Some(file_name) = canonical
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty() && !value.as_bytes().contains(&0))
            else {
                self.set_last_error("Clipboard file name is invalid");
                return Err(-1);
            };
            let mime_type =
                inferred_clipboard_file_mime(&canonical);
            let mut mime_code =
                crate::services::clipboard::topic_payload::MimeCode::from_mime_str(
                    mime_type,
                )
                .unwrap_or(
                    crate::services::clipboard::topic_payload::MimeCode::OctetStream,
                );
            if matches!(
                mime_code,
                crate::services::clipboard::topic_payload::MimeCode::Text
                    | crate::services::clipboard::topic_payload::MimeCode::Html
                    | crate::services::clipboard::topic_payload::MimeCode::TextAndHtml
            ) {
                mime_code =
                    crate::services::clipboard::topic_payload::MimeCode::OctetStream;
            }
            items.push(ClipboardFilePublication {
                path: canonical.clone(),
                file_name: file_name.to_string(),
                mime_type: mime_code.to_mime_str().to_string(),
                precomputed_thumbnail: None,
            });
        }

        if self.publish_clipboard_files(items, None) {
            *self.last_error.lock() = None;
            self.changes.notify(crate::application_events::Domain::Device);
            return Ok(());
        }

        self.set_last_error("Xiaomi realtime service is unavailable");
        Err(-2)
    }

    /// 发布成功只表示至少有一个传输入口接收任务。
    fn publish_clipboard_files(&self, items: Vec<ClipboardFilePublication>, single: Option<(&str, crate::services::clipboard::topic_payload::MimeCode)>) -> bool {
        Trace::background(Operation::Clipboard).run(|| {
            let timer = Timer::start(Stage::Publish);
            let result = self.clipboard.outbound.files(
                items, single,
                || self.business_engine(Business::Clipboard),
                |revision| self.clipboard_publication_allowed(revision),
            );
            let accepted = self.finish_clipboard_publication(result);
            timer.finish((!accepted).then_some(Reason::Unavailable));
            accepted
        })
    }

}

