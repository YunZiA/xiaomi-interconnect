//! Dokan `Context` 对应的远程文件/目录句柄表。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::host::lock_policy::CriticalMutex;
use crate::services::remote_file::backend::RemoteFsFile;

pub type HandleId = u64;

/// 句柄类型：目录句柄不持有底层 `RemoteFsFile` 对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteHandleKind {
    File,
    Directory,
}

/// 句柄表中的单个条目快照。
pub struct RemoteHandleEntry {
    pub path: String,
    pub kind: RemoteHandleKind,
    pub generation: u64,
    pub delete_pending: bool,
    pub renamed: bool,
    pub file: Option<Box<dyn RemoteFsFile>>,
}

impl std::fmt::Debug for RemoteHandleEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteHandleEntry")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("generation", &self.generation)
            .field("delete_pending", &self.delete_pending)
            .field("file", &self.file.as_ref().map(|_| "<remote-file>"))
            .finish()
    }
}

/// 线程安全的句柄表。`DOKAN_FILE_INFO.Context == 0` 永远表示无有效句柄。
#[derive(Clone)]
pub struct HandleTable {
    next: Arc<AtomicU64>,
    entries: Arc<CriticalMutex<HashMap<HandleId, RemoteHandleEntry>>>,
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HandleTable {
    pub fn new() -> Self {
        Self {
            next: Arc::new(AtomicU64::new(1)),
            entries: Arc::new(CriticalMutex::new(HashMap::new(), "Dokan 远程文件句柄表")),
        }
    }

    pub fn insert(
        &self,
        path: String,
        kind: RemoteHandleKind,
        generation: u64,
        file: Option<Box<dyn RemoteFsFile>>,
    ) -> io::Result<HandleId> {
        let id = self.next.fetch_add(1, Ordering::Relaxed).max(1);
        let mut entries = self.entries.lock().map_err(lock_error)?;
        entries.insert(
            id,
            RemoteHandleEntry {
                path,
                kind,
                generation,
                delete_pending: false,
                renamed: false,
                file,
            },
        );
        Ok(id)
    }

    /// 置位或撤销句柄上的待删除标记（对应 Dokan `DeleteFile`/`DeleteDirectory` 的置位与取消语义）。
    pub fn set_delete_pending(&self, id: HandleId, pending: bool) -> io::Result<bool> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let Some(entry) = entries.get_mut(&id) else {
            return Ok(false);
        };
        entry.delete_pending = pending;
        Ok(true)
    }

    /// 重命名或移动成功后同步更新当前句柄路径，以及同路径或子路径下其他已打开句柄的路径。
    pub fn update_path(&self, id: HandleId, from_path: &str, to_path: &str) -> io::Result<()> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let from_prefix = format!("{from_path}/");
        for (&entry_id, entry) in entries.iter_mut() {
            if entry_id == id || entry.path == from_path {
                entry.path = to_path.to_string();
                entry.renamed = true;
            } else if let Some(suffix) = entry.path.strip_prefix(&from_prefix) {
                entry.path = format!("{to_path}/{suffix}");
                entry.renamed = true;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn snapshot_path_and_delete(&self, id: HandleId) -> Option<(String, bool)> {
        self.entries
            .lock()
            .ok()?
            .get(&id)
            .map(|entry| (entry.path.clone(), entry.delete_pending))
    }

    pub fn remove(&self, id: HandleId) -> io::Result<Option<RemoteHandleEntry>> {
        Ok(self.entries.lock().map_err(lock_error)?.remove(&id))
    }

    /// 取出句柄持有的文件对象（保留路径与重命名标记），供 Cleanup 在删除前原子关闭或按最新路径删除。
    pub fn take_file_and_path(
        &self,
        id: HandleId,
    ) -> io::Result<Option<(String, RemoteHandleKind, bool, Option<Box<dyn RemoteFsFile>>)>> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let Some(entry) = entries.get_mut(&id) else {
            return Ok(None);
        };
        Ok(Some((
            entry.path.clone(),
            entry.kind,
            entry.renamed,
            entry.file.take(),
        )))
    }

    pub fn with_file<T>(
        &self,
        id: HandleId,
        operation: impl FnOnce(&mut dyn RemoteFsFile) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let entry = entries
            .get_mut(&id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "远程文件句柄已关闭"))?;
        let file = entry.file.as_deref_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "目录句柄不能执行文件读写")
        })?;
        operation(file)
    }

    /// 账号切换、网络会话失效或卸载时调用，保证后续 Cleanup/CloseFile 幂等安全。
    pub fn clear(&self) -> io::Result<usize> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let count = entries.len();
        entries.clear();
        Ok(count)
    }
}

fn lock_error(err: anyhow::Error) -> io::Error {
    io::Error::other(err.to_string())
}
