//! 每条原生流独占一个下载目录内的临时文件。完整接收后先校验可识别的 SHA-256、
//! 在目标目录无覆盖地提交文件，再允许 SDK 应答成功。缺少摘要时仍校验长度、偏移和加密分片。

use super::super::{channel_wire::ReceivedMiShareFileMetadata, engine::destination_candidates, FileTransferEngine};
use crate::continuity::channel_rpc::{wrap_file_stream_state, EncryptedChannelStream};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

pub(super) struct VerifiedFile<W> {
    writer: W,
    check: Option<([u8; 32], Sha256)>,
}

impl<W> VerifiedFile<W> {
    fn new(writer: W, digest: &str) -> Self {
        let mut expected = [0; 32];
        let check = hex::decode_to_slice(digest, &mut expected).is_ok()
            .then(|| (expected, Sha256::new()));
        Self { writer, check }
    }
}

impl<W: Write> Write for VerifiedFile<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len = self.writer.write(bytes)?;
        if let Some((_, hash)) = &mut self.check { hash.update(&bytes[..len]); }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        if let Some((expected, hash)) = &self.check {
            if &<[u8; 32]>::from(hash.clone().finalize()) != expected {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "互传文件 SHA-256 校验失败"));
            }
        }
        Ok(())
    }
}

impl VerifiedFile<BufWriter<NamedTempFile>> {
    pub(super) fn create(directory: &Path, digest: &str) -> Result<Self> {
        std::fs::create_dir_all(directory).context("无法创建下载目录")?;
        let file = tempfile::Builder::new()
            .prefix(".mishare-").suffix(".part")
            .tempfile_in(directory).context("无法创建互传临时文件")?;
        Ok(Self::new(BufWriter::with_capacity(1024 * 1024, file), digest))
    }

    pub(super) fn commit(self, name: &str) -> Result<PathBuf> {
        super::validate_inbound_name(name)?;
        // 关闭写入句柄后再移动，避免 Windows 文件共享冲突。冲突时保留本次临时文件继续尝试。
        let mut pending = self.writer.into_inner().map_err(|err| err.into_error())?.into_temp_path();
        let target = pending.parent().context("缺少下载目录")?.join(name);
        for candidate in destination_candidates(&target) {
            match pending.persist_noclobber(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => pending = error.path,
                Err(error) => return Err(error.error).context("无法保存互传文件"),
            }
        }
        anyhow::bail!("下载目录的同名文件过多")
    }
}

pub(super) fn receive(
    stream: &mut EncryptedChannelStream<'_>,
    transfer: &FileTransferEngine,
    meta: &ReceivedMiShareFileMetadata,
    id: &str,
    name: &str,
    digest: &str,
) -> Result<PathBuf> {
    let liveness = stream.liveness();
    let active = || liveness.is_open() && transfer.is_inbound_enabled() && !transfer.is_cancelled(id);
    let mut saved = None;
    let mut received = 0;
    let total = meta.content_len as i64;
    let mut last_progress = Instant::now();
    let result = (|| {
        super::validate_inbound_name(name)?;
        let writer = VerifiedFile::create(&transfer.download_dir(), digest)?;
        anyhow::ensure!(active(), "互传接收已取消");
        stream.send_control_packet(&wrap_file_stream_state(meta.packet_id, 2, 0xffff))?;
        stream.receive_to_writer_with_commit(
            meta.packet_id, meta.content_len, writer,
            |done, _| {
                received = done as i64;
                if received >= total || last_progress.elapsed() >= Duration::from_millis(50) {
                    last_progress = Instant::now();
                    transfer.report_progress(id, name, received, total, false);
                }
                active()
            },
            |writer| {
                saved = Some(writer.commit(name)?);
                Ok(())
            },
        )
    })();
    if let Some(path) = &saved {
        transfer.set_transfer_context(id, "", "", Some(path));
    }
    if let Err(error) = result {
        if saved.is_none() && transfer.is_cancelled(id) && stream.is_open() {
            let _ = stream.send_control_packet(&wrap_file_stream_state(meta.packet_id, 4, 0xffff));
            let _ = stream.flush_packets(Duration::from_millis(500));
        }
        let message = if saved.is_some() {
            "文件已保存，未能向发送方确认"
        } else {
            "文件接收、校验或保存失败"
        };
        transfer.report_failure(id, name, received, total, message);
        return Err(error);
    }
    saved.context("互传文件尚未保存")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_checked_before_success_even_for_same_length_mutation() {
        let digest = hex::encode_upper(Sha256::digest(b"fixture"));
        for data in [b"fixture", b"mixture"] {
            let mut writer = VerifiedFile::new(Vec::new(), &digest);
            writer.write_all(&data[..2]).unwrap();
            writer.write_all(&data[2..]).unwrap();
            assert_eq!(writer.flush().is_ok(), data == b"fixture");
        }
    }

    #[test]
    fn concurrent_commits_preserve_original_and_both_new_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let name = "示例.bin";
        let original = dir.path().join(name);
        std::fs::write(&original, b"original").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let jobs = [b"first".as_slice(), b"second"].map(|bytes| {
            let mut file = VerifiedFile::create(dir.path(), "").unwrap();
            file.write_all(bytes).unwrap();
            file.flush().unwrap();
            let ready = barrier.clone();
            std::thread::spawn(move || {
                ready.wait();
                let saved = file.commit(name).unwrap();
                assert_eq!(std::fs::read(&saved).unwrap(), bytes);
                saved
            })
        });
        let paths = jobs.map(|job| job.join().unwrap());
        assert_ne!(paths[0], paths[1]);
        assert_eq!(std::fs::read(original).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn invalid_names_or_an_interrupted_write_leave_no_partial_downloads() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["", ".", "..", "folder/file", "folder\\file", "bad\0name"] {
            let file = VerifiedFile::create(dir.path(), "").unwrap();
            assert!(file.commit(name).is_err());
        }
        let mut interrupted = VerifiedFile::create(dir.path(), "").unwrap();
        interrupted.write_all(b"incomplete").unwrap();
        drop(interrupted);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
