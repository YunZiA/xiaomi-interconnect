//! 图片与文件剪贴板写入，统一记录失败与向对端转发的行为。

use super::{CommandError, CommandResult, Runtime};
use crate::host::storage::ClipboardRecord;
use crate::runtime::clipboard::local_clipboard_file_record;
use std::{path::Path, sync::Arc};

impl Runtime {
    fn clipboard_command_error(
        self: &Arc<Self>,
        code: &'static str,
        message: String,
    ) -> CommandError {
        self.set_last_error(message.clone());
        CommandError::new(code, message)
    }

    pub(crate) fn copy_clipboard_history_image(self: &Arc<Self>, path: &str) -> CommandResult<()> {
        self.write_clipboard_image_path(Path::new(path))
            .map_err(|error| {
                self.clipboard_command_error(
                    "clipboard_write_failed",
                    format!("Write clipboard image failed: {error}"),
                )
            })?;
        let mime = crate::runtime::sync::inferred_clipboard_file_mime(Path::new(path));
        let _ = self.send_xiaomi_file(path, Some(mime));
        Ok(())
    }

    pub(crate) fn copy_clipboard_history_file(
        self: &Arc<Self>,
        path: &str,
    ) -> CommandResult<ClipboardRecord> {
        let record = local_clipboard_file_record(Path::new(path)).map_err(|error| {
            self.clipboard_command_error(
                "invalid_file",
                format!("Record local clipboard file failed: {error}"),
            )
        })?;
        self.write_clipboard_files(&[record.content.clone().into()])
            .map_err(|error| {
                self.clipboard_command_error(
                    "clipboard_write_failed",
                    format!("写入文件剪贴板失败：{error}"),
                )
            })?;
        if let Some(last) = self.history.matching_recent_event(&record) {
            return Ok(last);
        }
        let record = self.enqueue_record(record).map_err(|error| {
            self.clipboard_command_error(
                "history_write_failed",
                format!("Store local clipboard file failed: {error}"),
            )
        })?;
        self.forward_local_clipboard_record(&record);
        Ok(record)
    }
}
