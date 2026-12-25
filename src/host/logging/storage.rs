//! 写入、轮转与清理共用固定锁。只在批次内持有文件句柄，同一角色的多个窗口可以交错写入。
use super::{Level, Record, Role};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tracing_subscriber::EnvFilter;

pub(super) const NAMES: [&str; 5] = [
    "app.log",
    "ui.log",
    "confirm.log",
    "mirror.log",
    "panic.log",
];
pub(super) const MAX_BACKUPS: u8 = 7;
pub(super) const LIMIT: u64 = 32 * 1024 * 1024;
const CONFIG: &str = "logging.json";
const CLEARED: &str = ".log-cleared";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Settings {
    /// 自动模式尊重本进程启动时的 RUST_LOG，缺省为 info。
    pub(crate) level: Level,
    /// 每个角色除当前文件外的备份份数，范围 1 到 7。
    pub(crate) backups: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            level: Level::Auto,
            backups: 1,
        }
    }
}

impl Settings {
    pub(super) fn filter(self) -> EnvFilter {
        if self.level == Level::Auto {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
        } else {
            EnvFilter::new(self.level.label().to_ascii_lowercase())
        }
    }

    fn validate(self) -> io::Result<Self> {
        if !(1..=MAX_BACKUPS).contains(&self.backups) {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(self)
    }

    pub(crate) fn read(dir: &Path) -> io::Result<Self> {
        let file = dir.join(CONFIG);
        if !regular(&file)? {
            return Ok(Self::default());
        }
        if fs::metadata(&file)?.len() > 4096 {
            return Err(ErrorKind::InvalidData.into());
        }
        match fs::read(file) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)?.validate(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn save(self, dir: &Path) -> io::Result<()> {
        let _lock = exclusive(dir, false)?;
        crate::host::atomic_file::write(
            &dir.join(CONFIG),
            &serde_json::to_vec(&self.validate()?)?,
        )?;
        prune(dir, self.backups)
    }
}

fn append_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    regular(path)?;
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

pub(super) fn regular(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if m.nlink() != 1 {
                    return Err(ErrorKind::InvalidInput.into());
                }
            }
            Ok(true)
        }
        Ok(_) => Err(ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn exclusive(dir: &Path, panic: bool) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let lock = append_file(&dir.join(".logging.lock"))?;
    if panic {
        // 钩子可能运行在持锁线程。给其他短批次让出时间，但不能无限等待自己释放锁。
        for _ in 0..20 {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        return Err(ErrorKind::WouldBlock.into());
    } else {
        lock.lock()?;
    }
    Ok(lock)
}

pub(super) fn sync_current(dir: &Path, role: Role) -> io::Result<()> {
    let _lock = exclusive(dir, false)?;
    let path = dir.join(role.file());
    if regular(&path)? {
        append_file(&path)?.sync_data()?;
    }
    Ok(())
}

pub(super) fn path(dir: &Path, name: &str, index: u8) -> PathBuf {
    if index == 0 {
        dir.join(name)
    } else {
        dir.join(format!("{name}.{index}"))
    }
}

fn prune(dir: &Path, keep: u8) -> io::Result<()> {
    for name in NAMES {
        for i in keep + 1..=MAX_BACKUPS {
            let file = path(dir, name, i);
            if regular(&file)? {
                fs::remove_file(file)?;
            }
        }
    }
    Ok(())
}

/// 清理仅覆盖固定名称的日志。先设置截止时间，避免旧进程队列在清理后重新写回历史。
pub(crate) fn clear(dir: &Path) -> io::Result<()> {
    let _lock = exclusive(dir, false)?;
    crate::host::atomic_file::write(
        &dir.join(CLEARED),
        &crate::host::clock::unix_ms().to_le_bytes(),
    )?;
    prune(dir, 0)?;
    for name in NAMES {
        let file = dir.join(name);
        if regular(&file)? {
            fs::remove_file(file)?;
        }
    }
    Ok(())
}

fn rotate(dir: &Path, name: &str, keep: u8) -> io::Result<()> {
    for index in (0..keep).rev() {
        let from = path(dir, name, index);
        if regular(&from)? {
            let to = path(dir, name, index + 1);
            regular(&to)?;
            fs::rename(from, to)?;
        }
    }
    Ok(())
}

pub(super) fn append(
    dir: &Path,
    name: &str,
    rows: &[Record],
    limit: u64,
    sync: bool,
) -> io::Result<()> {
    let _lock = exclusive(dir, name == "panic.log")?;
    let marker = dir.join(CLEARED);
    let cutoff = if regular(&marker)? && fs::metadata(&marker)?.len() == 8 {
        let time = u64::from_le_bytes(
            fs::read(marker)?
                .try_into()
                .map_err(|_| ErrorKind::InvalidData)?,
        );
        // 系统时间回拨时，旧清理标记不能导致新日志长期消失。
        (time <= crate::host::clock::unix_ms()).then_some(time)
    } else {
        None
    };
    let mut bytes = Vec::new();
    for row in rows {
        if cutoff.is_some_and(|t| row.time_ms <= t) {
            continue;
        }
        serde_json::to_writer(&mut bytes, row)?;
        bytes.push(b'\n');
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let current = dir.join(name);
    if regular(&current)? {
        let size = fs::metadata(&current)?.len();
        if size > 0 && size.saturating_add(bytes.len() as u64) > limit {
            rotate(
                dir,
                name,
                Settings::read(dir).map_or(MAX_BACKUPS, |s| s.backups),
            )?;
        }
    }
    let mut file = append_file(&current)?;
    file.write_all(&bytes)?;
    if sync {
        file.sync_data()?;
    }
    Ok(())
}

pub(super) fn crash(dir: &Path, role: Role, line: u32) {
    let stack = std::backtrace::Backtrace::force_capture().to_string();
    let row = Record::panic(role, line, &stack);
    if append(dir, "panic.log", &[row], LIMIT, true).is_err() {
        eprintln!("无法写入崩溃日志");
    }
}
