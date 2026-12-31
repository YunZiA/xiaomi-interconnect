//! Dokan `Context` 对应的远程文件/目录句柄表。
//!
//! 采用“表锁 + 单句柄文件锁”两级结构并严格遵守单锁不变量：
//! 表锁仅用于查找、插入、修改路径/删除标记及摘除记录，获取任何单句柄文件锁前必须先释放表锁，
//! 持有单句柄文件锁期间绝不再次获取表锁，从而避免慢句柄阻塞独立句柄并杜绝死锁。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::host::lock_policy::CriticalMutex;
use crate::services::remote_file::backend::RemoteFsFile;

pub type HandleId = u64;

type SharedFileSlot = Arc<CriticalMutex<Option<Box<dyn RemoteFsFile>>>>;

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

struct HandleRecord {
    path: String,
    kind: RemoteHandleKind,
    generation: u64,
    delete_pending: bool,
    renamed: bool,
    file: Option<SharedFileSlot>,
}

/// 线程安全的句柄表。`DOKAN_FILE_INFO.Context == 0` 永远表示无有效句柄。
#[derive(Clone)]
pub struct HandleTable {
    next: Arc<AtomicU64>,
    entries: Arc<CriticalMutex<HashMap<HandleId, HandleRecord>>>,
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
        let file = file.map(|file| Arc::new(CriticalMutex::new(Some(file), "Dokan 远程文件句柄")));
        let mut entries = self.entries.lock().map_err(lock_error)?;
        entries.insert(
            id,
            HandleRecord {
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
        let Some(record) = entries.get_mut(&id) else {
            return Ok(false);
        };
        record.delete_pending = pending;
        Ok(true)
    }

    /// 重命名或移动成功后同步更新当前句柄路径，以及同路径或子路径下其他已打开句柄的路径。
    pub fn update_path(&self, id: HandleId, from_path: &str, to_path: &str) -> io::Result<()> {
        let mut entries = self.entries.lock().map_err(lock_error)?;
        let from_prefix = format!("{from_path}/");
        for (&entry_id, record) in entries.iter_mut() {
            if entry_id == id || record.path == from_path {
                record.path = to_path.to_string();
                record.renamed = true;
            } else if let Some(suffix) = record.path.strip_prefix(&from_prefix) {
                record.path = format!("{to_path}/{suffix}");
                record.renamed = true;
            }
        }
        Ok(())
    }

    /// 读取句柄当前关联的远程路径；仅短持表锁，不触碰单句柄文件锁。
    pub fn path_of(&self, id: HandleId) -> Option<String> {
        self.entries
            .lock()
            .ok()?
            .get(&id)
            .map(|record| record.path.clone())
    }

    #[cfg(test)]
    pub fn snapshot_path_and_delete(&self, id: HandleId) -> Option<(String, bool)> {
        self.entries
            .lock()
            .ok()?
            .get(&id)
            .map(|record| (record.path.clone(), record.delete_pending))
    }

    pub fn remove(&self, id: HandleId) -> io::Result<Option<RemoteHandleEntry>> {
        let removed = {
            let mut entries = self.entries.lock().map_err(lock_error)?;
            entries.remove(&id)
        };
        let Some(record) = removed else {
            return Ok(None);
        };
        let file = match record.file {
            Some(slot) => slot.lock().map_err(lock_error)?.take(),
            None => None,
        };
        Ok(Some(RemoteHandleEntry {
            path: record.path,
            kind: record.kind,
            generation: record.generation,
            delete_pending: record.delete_pending,
            renamed: record.renamed,
            file,
        }))
    }

    /// 取出句柄持有的文件对象（保留路径与重命名标记），供 Cleanup 在删除前原子关闭或按最新路径删除。
    pub fn take_file_and_path(
        &self,
        id: HandleId,
    ) -> io::Result<Option<(String, RemoteHandleKind, bool, Option<Box<dyn RemoteFsFile>>)>> {
        let extracted = {
            let mut entries = self.entries.lock().map_err(lock_error)?;
            entries.get_mut(&id).map(|record| {
                (
                    record.path.clone(),
                    record.kind,
                    record.renamed,
                    record.file.take(),
                )
            })
        };
        let Some((mut path, kind, mut renamed, file_slot)) = extracted else {
            return Ok(None);
        };
        let file = match file_slot {
            Some(slot) => slot.lock().map_err(lock_error)?.take(),
            None => None,
        };
        // 等待单句柄文件锁期间可能发生并发重命名，释放文件锁后回读最新路径与重命名标记（保持单锁不变量）。
        let entries = self.entries.lock().map_err(lock_error)?;
        if let Some(record) = entries.get(&id) {
            path = record.path.clone();
            renamed = record.renamed;
        }
        Ok(Some((path, kind, renamed, file)))
    }

    pub fn with_file<T>(
        &self,
        id: HandleId,
        operation: impl FnOnce(&mut dyn RemoteFsFile) -> io::Result<T>,
    ) -> io::Result<T> {
        let file_slot = {
            let entries = self.entries.lock().map_err(lock_error)?;
            let record = entries
                .get(&id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "远程文件句柄已关闭"))?;
            if record.kind == RemoteHandleKind::Directory {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "目录句柄不能执行文件读写",
                ));
            }
            record
                .file
                .as_ref()
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "远程文件句柄已关闭"))?
        };
        let mut guard = file_slot.lock().map_err(lock_error)?;
        let file = guard
            .as_deref_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "远程文件句柄已关闭"))?;
        operation(file)
    }

    /// 账号切换、网络会话失效或卸载时调用，保证后续 Cleanup/CloseFile 幂等安全。
    pub fn clear(&self) -> io::Result<usize> {
        let drained: Vec<HandleRecord> = {
            let mut entries = self.entries.lock().map_err(lock_error)?;
            entries.drain().map(|(_, record)| record).collect()
        };
        let count = drained.len();
        for record in drained {
            if let Some(slot) = record.file {
                slot.teardown(|file| {
                    drop(file.take());
                });
            }
        }
        Ok(count)
    }
}

fn lock_error(err: anyhow::Error) -> io::Error {
    io::Error::other(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    struct Gate {
        state: Mutex<(bool, bool)>, // (entered, released)
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            })
        }

        fn enter_and_wait(&self) {
            let mut guard = self.state.lock().unwrap();
            guard.0 = true;
            self.cv.notify_all();
            while !guard.1 {
                guard = self.cv.wait(guard).unwrap();
            }
        }

        fn wait_entered(&self) {
            let mut guard = self.state.lock().unwrap();
            let timeout = Duration::from_secs(5);
            while !guard.0 {
                let (next, res) = self.cv.wait_timeout(guard, timeout).unwrap();
                guard = next;
                assert!(!res.timed_out(), "等待慢句柄进入临界区超时");
            }
        }

        fn release(&self) {
            let mut guard = self.state.lock().unwrap();
            guard.1 = true;
            self.cv.notify_all();
        }
    }

    struct MockRemoteFile {
        data: Vec<u8>,
        read_gate: Option<Arc<Gate>>,
        active_ops: Arc<AtomicUsize>,
        max_concurrent_ops: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl MockRemoteFile {
        fn new(data: Vec<u8>, read_gate: Option<Arc<Gate>>) -> (Self, Arc<AtomicUsize>, Arc<AtomicBool>) {
            let max_concurrent_ops = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Self {
                    data,
                    read_gate,
                    active_ops: Arc::new(AtomicUsize::new(0)),
                    max_concurrent_ops: Arc::clone(&max_concurrent_ops),
                    dropped: Arc::clone(&dropped),
                },
                max_concurrent_ops,
                dropped,
            )
        }

        fn record_concurrency(&self) -> usize {
            let current = self.active_ops.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_ops.fetch_max(current, Ordering::SeqCst);
            current
        }
    }

    impl Drop for MockRemoteFile {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl RemoteFsFile for MockRemoteFile {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.record_concurrency();
            if let Some(gate) = self.read_gate.take() {
                gate.enter_and_wait();
            }
            let start = (offset as usize).min(self.data.len());
            let end = (start + buf.len()).min(self.data.len());
            let n = end - start;
            buf[..n].copy_from_slice(&self.data[start..end]);
            self.active_ops.fetch_sub(1, Ordering::SeqCst);
            Ok(n)
        }

        fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<usize> {
            self.record_concurrency();
            let start = offset as usize;
            let end = start + data.len();
            if end > self.data.len() {
                self.data.resize(end, 0);
            }
            self.data[start..end].copy_from_slice(data);
            self.active_ops.fetch_sub(1, Ordering::SeqCst);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.record_concurrency();
            self.active_ops.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }

        fn len(&self) -> io::Result<u64> {
            Ok(self.data.len() as u64)
        }

        fn set_len(&mut self, size: u64) -> io::Result<()> {
            self.data.resize(size as usize, 0);
            Ok(())
        }

        fn mark_delete_on_close(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn paused_handle_does_not_block_other_handles_or_inserts_and_serializes_same_handle() {
        let table = HandleTable::new();
        let gate_a = Gate::new();
        let (file_a, max_ops_a, _) = MockRemoteFile::new(b"alpha".to_vec(), Some(Arc::clone(&gate_a)));
        let (file_b, _, _) = MockRemoteFile::new(b"bravo".to_vec(), None);

        let handle_a = table
            .insert("/sdcard/a.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_a)))
            .unwrap();
        let handle_b = table
            .insert("/sdcard/b.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_b)))
            .unwrap();

        let table_a1 = table.clone();
        let reader_a = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            let n = table_a1
                .with_file(handle_a, |f| f.read_at(0, &mut buf))
                .unwrap();
            (n, buf)
        });

        gate_a.wait_entered();

        // 1. 句柄 A 暂停期间，独立句柄 B 的读写/刷新与新句柄打开均不得阻塞。
        let mut buf_b = [0u8; 5];
        let n_b = table
            .with_file(handle_b, |f| f.read_at(0, &mut buf_b))
            .unwrap();
        assert_eq!(&buf_b[..n_b], b"bravo");
        table
            .with_file(handle_b, |f| f.write_at(5, b"!"))
            .unwrap();
        table.with_file(handle_b, |f| f.flush()).unwrap();

        let (file_c, _, _) = MockRemoteFile::new(b"charlie".to_vec(), None);
        let handle_c = table
            .insert("/sdcard/c.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_c)))
            .unwrap();
        let mut buf_c = [0u8; 7];
        let n_c = table
            .with_file(handle_c, |f| f.read_at(0, &mut buf_c))
            .unwrap();
        assert_eq!(&buf_c[..n_c], b"charlie");

        // 2. 同一句柄 A 的并发写必须等待读完成后串行执行（并发深度恒为 1）。
        let table_a2 = table.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer_a = std::thread::spawn(move || {
            table_a2
                .with_file(handle_a, |f| f.write_at(0, b"ALPHA"))
                .unwrap();
            let _ = done_tx.send(());
        });

        // 在释放 gate_a 前，writer_a 不能抢先完成。
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        gate_a.release();

        let (n_a, buf_a) = reader_a.join().unwrap();
        assert_eq!(&buf_a[..n_a], b"alpha");
        writer_a.join().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(max_ops_a.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn remove_during_inflight_io_does_not_block_other_handles_and_waits_for_completion() {
        let table = HandleTable::new();
        let gate_a = Gate::new();
        let (file_a, _, dropped_a) = MockRemoteFile::new(b"alpha".to_vec(), Some(Arc::clone(&gate_a)));
        let (file_b, _, _) = MockRemoteFile::new(b"bravo".to_vec(), None);

        let handle_a = table
            .insert("/sdcard/a.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_a)))
            .unwrap();
        let handle_b = table
            .insert("/sdcard/b.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_b)))
            .unwrap();

        let table_reader = table.clone();
        let reader_a = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            table_reader
                .with_file(handle_a, |f| f.read_at(0, &mut buf))
                .unwrap();
            buf
        });
        gate_a.wait_entered();

        let table_remover = table.clone();
        let (removed_tx, removed_rx) = std::sync::mpsc::channel();
        let remover = std::thread::spawn(move || {
            let entry = table_remover.remove(handle_a).unwrap();
            drop(entry);
            let _ = removed_tx.send(());
        });

        // 等待 remove 从表摘除 handle_a（不能在摘除前调用 with_file(A)，否则测试线程会阻塞在 A 的文件锁上）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while table.snapshot_path_and_delete(handle_a).is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            table
                .with_file(handle_a, |f| f.flush())
                .expect_err("remove 摘除后句柄 A 应立即可观测到 NotFound")
                .kind(),
            io::ErrorKind::NotFound
        );

        // remove 等待 A 在途读完成期间，句柄 B 仍能正常读取，且 A 尚未被释放。
        let mut buf_b = [0u8; 5];
        assert_eq!(
            table
                .with_file(handle_b, |f| f.read_at(0, &mut buf_b))
                .unwrap(),
            5
        );
        assert!(!dropped_a.load(Ordering::SeqCst));
        assert!(removed_rx.recv_timeout(Duration::from_millis(50)).is_err());

        gate_a.release();
        assert_eq!(&reader_a.join().unwrap(), b"alpha");
        remover.join().unwrap();
        assert!(removed_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(dropped_a.load(Ordering::SeqCst));
    }

    #[test]
    fn clear_during_inflight_io_does_not_deadlock_and_leaves_subsequent_calls_safe() {
        let table = HandleTable::new();
        let gate_a = Gate::new();
        let (file_a, _, dropped_a) = MockRemoteFile::new(b"alpha".to_vec(), Some(Arc::clone(&gate_a)));
        let (file_b, _, dropped_b) = MockRemoteFile::new(b"bravo".to_vec(), None);

        let handle_a = table
            .insert("/sdcard/a.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_a)))
            .unwrap();
        let _handle_b = table
            .insert("/sdcard/b.txt".into(), RemoteHandleKind::File, 1, Some(Box::new(file_b)))
            .unwrap();

        let table_reader = table.clone();
        let reader_a = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            table_reader
                .with_file(handle_a, |f| f.read_at(0, &mut buf))
                .unwrap();
        });
        gate_a.wait_entered();

        let table_clear = table.clone();
        let clearer = std::thread::spawn(move || table_clear.clear().unwrap());

        // clear 摘除全部条目后释放表锁，新查询立即可见空表且不会死锁。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while table.snapshot_path_and_delete(handle_a).is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }

        gate_a.release();
        reader_a.join().unwrap();
        assert_eq!(clearer.join().unwrap(), 2);
        assert!(dropped_a.load(Ordering::SeqCst));
        assert!(dropped_b.load(Ordering::SeqCst));

        // 清理后重复调用 remove / take_file_and_path / with_file / clear 均幂等安全。
        assert!(table.remove(handle_a).unwrap().is_none());
        assert!(table.take_file_and_path(handle_a).unwrap().is_none());
        assert_eq!(
            table
                .with_file(handle_a, |f| f.flush())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(table.clear().unwrap(), 0);
    }

    #[test]
    fn take_file_and_path_refreshes_path_and_renamed_after_waiting_on_inflight_io() {
        let table = HandleTable::new();
        let gate_a = Gate::new();
        let (file_a, _, _) = MockRemoteFile::new(b"alpha".to_vec(), Some(Arc::clone(&gate_a)));
        let handle_a = table
            .insert(
                "/sdcard/a.txt".into(),
                RemoteHandleKind::File,
                1,
                Some(Box::new(file_a)),
            )
            .unwrap();

        let table_reader = table.clone();
        let reader_a = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            table_reader
                .with_file(handle_a, |f| f.read_at(0, &mut buf))
                .unwrap();
            buf
        });
        gate_a.wait_entered();

        let table_taker = table.clone();
        let taker = std::thread::spawn(move || table_taker.take_file_and_path(handle_a).unwrap());

        // 等待 take_file_and_path 摘走 record.file 并阻塞在单句柄文件锁上（避免测试线程提前调 with_file 死锁）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while table
            .entries
            .lock()
            .unwrap()
            .get(&handle_a)
            .is_some_and(|record| record.file.is_some())
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            table
                .with_file(handle_a, |f| f.flush())
                .expect_err("record.file 已被摘走，后续 with_file 应返回 NotFound")
                .kind(),
            io::ErrorKind::NotFound
        );

        // 在 take_file_and_path 等待在途读完成期间并发重命名句柄路径。
        table
            .update_path(handle_a, "/sdcard/a.txt", "/sdcard/a_renamed.txt")
            .unwrap();

        gate_a.release();
        assert_eq!(&reader_a.join().unwrap(), b"alpha");
        let (path, kind, renamed, file) = taker
            .join()
            .unwrap()
            .expect("take_file_and_path 应返回句柄信息与文件对象");
        assert_eq!(path, "/sdcard/a_renamed.txt");
        assert_eq!(kind, RemoteHandleKind::File);
        assert!(renamed);
        assert!(file.is_some());
    }
}
