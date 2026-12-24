//! 有界队列异步落盘与日志文件轮转。
//!
//! 按进程角色分离日志文件名（如 `app.log` / `ui.log` / `confirm.log` / `mirror.log`），
//! 避免 Windows 下多进程竞争同一文件句柄导致轮转失败。

use std::fs;
use std::path::{Path, PathBuf};

/// 非阻塞日志写入器：业务线程只把格式化结果入队，独立线程负责落盘。
///
/// 文件写入被杀软/磁盘阻塞时只积压或丢弃日志（队列满丢新条目），
/// 绝不冻结业务线程。
struct LogWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.tx.try_send(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter {
            tx: self.tx.clone(),
        }
    }
}

/// 日志文件轮转阈值（32 MiB）；超过阈值即轮转为 `<file_name>.1`。
const LOG_ROTATE_BYTES: u64 = 32 * 1024 * 1024;

/// 轮转指定日志文件：先删旧备份再重命名（Windows 上重命名到已存在目标会失败）。
fn rotate_log(log_path: &Path, backup_path: &Path) {
    let _ = fs::remove_file(backup_path);
    let _ = fs::rename(log_path, backup_path);
}

/// 初始化当前进程的异步文件日志，写入 `<data_dir>/<file_name>` 并按 `<file_name>.1` 轮转。
pub(crate) fn init_logging(data_dir: &Path, file_name: &str) {
    let _ = fs::create_dir_all(data_dir);
    let log_path: PathBuf = data_dir.join(file_name);
    let backup_path: PathBuf = data_dir.join(format!("{file_name}.1"));

    // 启动时超限先轮转：不把新进程继续拴在已经诱发写阻塞的巨文件上。
    if fs::metadata(&log_path)
        .map(|meta| meta.len() >= LOG_ROTATE_BYTES)
        .unwrap_or(false)
    {
        rotate_log(&log_path, &backup_path);
    }

    let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return;
    };

    let mut written = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
    // 2048 条 × 平均 ~200 字节 ≈ 400 KiB 缓冲；写盘卡住时超过即丢弃。
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2048);
    let rotate_path = log_path.clone();
    let rotate_backup = backup_path;
    let writer = std::thread::Builder::new()
        .name(format!("log-writer-{file_name}"))
        .spawn(move || {
            use std::io::Write as _;
            let mut file = Some(file);
            for buf in rx {
                let Some(handle) = file.as_mut() else {
                    break;
                };
                let _ = handle.write_all(&buf);
                written += buf.len() as u64;
                if written >= LOG_ROTATE_BYTES {
                    // Windows 上重命名打开中的文件会失败，先关再转。
                    drop(file.take());
                    rotate_log(&rotate_path, &rotate_backup);
                    file = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&rotate_path)
                        .ok();
                    written = 0;
                }
            }
        });
    if writer.is_err() {
        return;
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(LogWriter { tx })
        .try_init();
}
