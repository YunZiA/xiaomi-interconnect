//! 进程级日志入口。业务线程只提交已脱敏的结构化事件，文件与热配置均由写入线程处理。
mod reader;
mod record;
mod storage;
#[cfg(test)]
pub(crate) mod tests;
mod trace;

pub(crate) use reader::{export, recent, Report};
pub(crate) use record::{with_transfer_link, Level, Record, Role};
pub(crate) use storage::{clear, Settings};
pub(crate) use trace::{FallbackRoute, Operation, Reason, Stage, Timer, Trace};

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};
use tracing_subscriber::{
    layer::SubscriberExt, reload, util::SubscriberInitExt, EnvFilter, Registry,
};

const REFRESH: Duration = Duration::from_secs(1);
const BATCH: usize = 128;

#[derive(Default)]
struct Health {
    lost: AtomicU64,
    stopping: AtomicBool,
}

struct LogLayer {
    role: Role,
    /// 使用装箱载荷使 2048 容量的有界环形缓冲仅按指针尺寸预分配，降低空闲常驻内存。
    tx: SyncSender<Option<Box<Record>>>,
    health: Arc<Health>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if !self.health.stopping.load(Ordering::Acquire)
            && self
                .tx
                .try_send(Some(Box::new(Record::event(self.role, event))))
                .is_err()
        {
            self.health.lost.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// 持有到当前进程角色退出。磁盘失去响应时最多等待三秒，不阻塞桌面退出。
pub(crate) struct LogGuard {
    tx: SyncSender<Option<Box<Record>>>,
    health: Arc<Health>,
    done: Receiver<()>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.health.stopping.store(true, Ordering::Release);
        let _ = self.tx.try_send(None);
        if self.done.recv_timeout(Duration::from_secs(3)).is_err() {
            eprintln!("等待日志写入线程结束超时或线程异常退出");
        }
    }
}

struct Worker {
    dir: PathBuf,
    role: Role,
    settings: Settings,
    filter: reload::Handle<EnvFilter, Registry>,
    health: Arc<Health>,
}

impl Worker {
    fn refresh(&mut self) {
        match Settings::read(&self.dir) {
            Ok(settings) if settings != self.settings => {
                if self.filter.reload(settings.filter()).is_ok() {
                    self.settings = settings;
                } else {
                    eprintln!("更新日志过滤器失败");
                }
            }
            Err(e) => eprintln!("读取日志设置失败，沿用上次配置 ({:?})", e.kind()),
            _ => {}
        }
    }

    fn run(mut self, rx: Receiver<Option<Box<Record>>>) {
        let mut next_refresh = Instant::now() + REFRESH;
        let mut rows = Vec::with_capacity(BATCH + 1);
        loop {
            if Instant::now() >= next_refresh {
                self.refresh();
                next_refresh = Instant::now() + REFRESH;
            }
            let stopping = self.health.stopping.load(Ordering::Acquire);
            let timeout = if stopping {
                Duration::ZERO
            } else {
                next_refresh.saturating_duration_since(Instant::now())
            };
            let first = rx.recv_timeout(timeout);
            let empty = first.is_err();
            let closed = matches!(first, Err(mpsc::RecvTimeoutError::Disconnected));
            rows.clear();
            rows.extend(first.ok().flatten().map(|record| *record));
            rows.extend(rx.try_iter().take(BATCH - 1).flatten().map(|record| *record));
            let finish = closed || (stopping && empty && rows.is_empty());
            let count = rows.len() as u64;
            let lost = self.health.lost.swap(0, Ordering::Relaxed);
            if lost > 0 {
                rows.push(Record::loss(self.role, lost));
            }
            if !rows.is_empty() {
                if let Err(e) =
                    storage::append(&self.dir, self.role.file(), &rows, storage::LIMIT, false)
                {
                    self.health.lost.fetch_add(count + lost, Ordering::Relaxed);
                    if lost == 0 || finish {
                        eprintln!("日志写入失败，丢失 {} 条 ({:?})", count + lost, e.kind());
                    }
                }
            }
            if finish {
                if let Err(error) = storage::sync_current(&self.dir, self.role) {
                    eprintln!("退出时同步日志失败 ({:?})", error.kind());
                }
                break;
            }
        }
    }
}

/// 每个进程只安装一次订阅器。初始化失败时明确告警，允许业务继续启动。
#[must_use]
pub(crate) fn init_logging(dir: &Path, role: Role) -> Option<LogGuard> {
    if matches!(role, Role::Confirm | Role::Mirror) {
        Trace::receive_child();
    }
    let settings = Settings::read(dir).unwrap_or_else(|e| {
        eprintln!("日志配置无效，使用默认值 ({:?})", e.kind());
        Settings::default()
    });
    let (filter, handle) = reload::Layer::new(settings.filter());
    let (tx, rx) = mpsc::sync_channel(2048);
    let (done_tx, done) = mpsc::channel();
    let health = Arc::<Health>::default();
    let layer = LogLayer {
        role,
        tx: tx.clone(),
        health: health.clone(),
    };
    let worker = Worker {
        dir: dir.to_owned(),
        role,
        settings,
        filter: handle,
        health: health.clone(),
    };
    if std::thread::Builder::new()
        .name(format!("log-writer-{}", role.file()))
        .stack_size(512 * 1024)
        .spawn(move || {
            worker.run(rx);
            let _ = done_tx.send(());
        })
        .is_err()
    {
        eprintln!("启动日志线程失败");
        return None;
    }
    let guard = LogGuard { tx, health, done };
    if tracing_subscriber::registry()
        .with(filter)
        .with(layer)
        .try_init()
        .is_err()
    {
        eprintln!("安装日志订阅器失败");
        return None;
    }
    let previous = std::panic::take_hook();
    let dir = dir.to_owned();
    std::panic::set_hook(Box::new(move |info| {
        storage::crash(&dir, role, info.location().map_or(0, |loc| loc.line()));
        previous(info);
    }));
    tracing::info!("进程日志已启动");
    Some(guard)
}
