//! Dokan 文件属性、磁盘空间与卷信息回调。

use std::io;
use std::sync::Arc;

use crate::services::remote_file::backend::{
    dokan_path_to_remote, RemoteFsDiskSpace, RemoteFsMetadata,
};
use crate::services::remote_file::{WINDOWS_EPOCH_DIFF_SECS, WINDOWS_TICK_PER_SEC};

use super::DokanContext;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DokanFileInformation {
    pub attributes: u32,
    pub size: u64,
    pub created_time: i64,
    pub accessed_time: i64,
    pub write_time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DokanDiskSpace {
    pub free_bytes_available: u64,
    pub total_number_of_bytes: u64,
    pub total_number_of_free_bytes: u64,
}

pub fn file_information(
    context: &Arc<DokanContext>,
    path: &str,
) -> io::Result<DokanFileInformation> {
    let metadata = context.backend.stat(&dokan_path_to_remote(path)?)?;
    Ok(to_file_information(&metadata))
}

pub fn disk_space(context: &Arc<DokanContext>) -> io::Result<DokanDiskSpace> {
    let space = context.backend.disk_space()?;
    Ok(to_disk_space(space))
}

pub fn to_file_information(metadata: &RemoteFsMetadata) -> DokanFileInformation {
    let mut attributes = if metadata.is_dir { 0x10 } else { 0x80 };
    if metadata.readonly {
        attributes |= 0x1;
    }
    DokanFileInformation {
        attributes,
        size: metadata.size,
        created_time: to_filetime(metadata.created_at),
        accessed_time: to_filetime(metadata.accessed_at),
        write_time: to_filetime(metadata.modified_at),
    }
}

pub fn to_disk_space(space: RemoteFsDiskSpace) -> DokanDiskSpace {
    DokanDiskSpace {
        free_bytes_available: space.available_bytes,
        total_number_of_bytes: space.total_bytes,
        total_number_of_free_bytes: space.free_bytes,
    }
}

pub fn to_filetime(unix_seconds: i64) -> i64 {
    if unix_seconds <= 0 {
        return 0;
    }
    unix_seconds
        .saturating_add(WINDOWS_EPOCH_DIFF_SECS)
        .saturating_mul(WINDOWS_TICK_PER_SEC)
}
