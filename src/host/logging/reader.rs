//! 诊断页只读取近期尾部。分享时以固定文件列表逐行校验和压缩，不把整个日志目录装入内存。
use super::{
    storage::{self, MAX_BACKUPS, NAMES},
    Record, Settings, Stage,
};
use flate2::{write::GzEncoder, Compression};
use serde::Serialize;
use std::{
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const WINDOW: u64 = 256 * 1024;
const LINE_LIMIT: u64 = 32 * 1024;
const HISTORY: usize = 1000;

#[derive(Default, Debug)]
pub(crate) struct Report {
    /// 本轮文件元数据的比较值，仅用于同一窗口内跳过未变化的刷新。
    pub(crate) revision: u64,
    pub(crate) settings: Settings,
    pub(crate) rows: Vec<Record>,
    pub(crate) skipped: usize,
    pub(crate) bytes: u64,
    pub(crate) truncated: bool,
    pub(crate) config_invalid: bool,
}

#[derive(Default, Serialize)]
struct Totals {
    events: u64,
    skipped: u64,
    failed: u64,
    fallback: u64,
    completed: u64,
    total_ms: u64,
    max_ms: u64,
}

impl Totals {
    fn observe(&mut self, row: &Record) {
        self.events += 1;
        if let Some(step) = row.step {
            if step.stage == Stage::Fallback {
                self.fallback += 1;
            } else if let Some(ms) = step.elapsed_ms {
                self.completed += 1;
                self.failed += u64::from(step.reason.is_some());
                self.total_ms = self.total_ms.saturating_add(ms);
                self.max_ms = self.max_ms.max(ms);
            }
        }
    }
}

/// 只在打开快照时占用写入锁。即使随后发生轮转，已打开的句柄和长度仍对应同一份内容。
fn files(dir: &Path) -> io::Result<Vec<(File, u64, u8, &'static str)>> {
    let _lock = storage::exclusive(dir, false)?;
    let mut result = Vec::new();
    for name in NAMES {
        for index in 0..=MAX_BACKUPS {
            let path = storage::path(dir, name, index);
            if storage::regular(&path)? {
                let file = File::open(path)?;
                let len = file.metadata()?.len();
                result.push((file, len, index, name));
            }
        }
    }
    Ok(result)
}

fn read_rows(
    mut file: File,
    len: u64,
    limit: u64,
    mut accept: impl FnMut(Record) -> io::Result<()>,
) -> io::Result<usize> {
    let start = len.saturating_sub(limit);
    file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
    let mut reader = BufReader::new(file.take(len - start.saturating_sub(1)));
    if start > 0 {
        reader.skip_until(b'\n')?;
    }
    let mut skipped = 0;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader
            .by_ref()
            .take(LINE_LIMIT)
            .read_until(b'\n', &mut buf)?
            == 0
        {
            break;
        }
        if buf.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
            skipped += 1;
        } else if let Some(row) = Record::checked(&buf) {
            accept(row)?;
        } else {
            skipped += 1;
        }
    }
    Ok(skipped)
}

pub(crate) fn recent(dir: &Path, previous: Option<u64>) -> io::Result<Option<Report>> {
    let settings = Settings::read(dir);
    let mut report = Report {
        config_invalid: settings.is_err(),
        settings: settings.unwrap_or_default(),
        ..Report::default()
    };
    let snapshot = files(dir)?;
    let mut fingerprint = DefaultHasher::new();
    (
        report.config_invalid,
        report.settings.backups,
        report.settings.level.label(),
    )
        .hash(&mut fingerprint);
    for (file, len, index, name) in &snapshot {
        (name, index, len, file.metadata()?.modified().ok()).hash(&mut fingerprint);
    }
    report.revision = fingerprint.finish();
    if previous == Some(report.revision) {
        return Ok(None);
    }
    let mut remaining = WINDOW;
    let mut current = "";
    for (file, len, _, name) in snapshot {
        report.bytes += len;
        if current != name {
            current = name;
            remaining = WINDOW;
        }
        if len > remaining {
            report.truncated = true;
        }
        if remaining == 0 {
            continue;
        }
        report.skipped += read_rows(file, len, remaining, |row| {
            report.rows.push(row);
            Ok(())
        })?;
        remaining = remaining.saturating_sub(len);
    }
    report
        .rows
        .sort_by_key(|row| std::cmp::Reverse(row.time_ms));
    report.truncated |= report.rows.len() > HISTORY;
    report.rows.truncate(HISTORY);
    Ok(Some(report))
}

/// 诊断包是单个 gzip 压缩的 JSON，独占创建并在压缩及同步成功后发布，绝不覆盖已有文件。
pub(crate) fn export(
    dir: &Path,
    destination: &Path,
    snapshot: &impl Serialize,
) -> io::Result<PathBuf> {
    let path = destination.join(format!(
        "XiaomiInterconnect-{}-{}.json.gz",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut temporary = tempfile::NamedTempFile::new_in(destination)?;
    let mut gzip = GzEncoder::new(temporary.as_file_mut(), Compression::fast());
    gzip.write_all(br#"{"schema":1,"environment":"#)?;
    serde_json::to_writer(&mut gzip, snapshot)?;
    gzip.write_all(br#","settings":"#)?;
    serde_json::to_writer(&mut gzip, &Settings::read(dir).ok())?;
    gzip.write_all(br#","events":["#)?;
    let mut totals = Totals::default();
    for (file, len, _, _) in files(dir)? {
        let skipped = read_rows(file, len, len, |row| {
            if totals.events > 0 {
                gzip.write_all(b",")?;
            }
            serde_json::to_writer(&mut gzip, &row)?;
            totals.observe(&row);
            Ok(())
        })?;
        totals.skipped += skipped as u64;
    }
    gzip.write_all(br#"],"totals":"#)?;
    serde_json::to_writer(&mut gzip, &totals)?;
    gzip.write_all(b"}")?;
    gzip.finish()?.sync_all()?;
    temporary.persist_noclobber(&path).map_err(|e| e.error)?;
    Ok(path)
}
