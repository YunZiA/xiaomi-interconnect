//! 每台设备一个 Dokan 虚拟盘的挂载状态与生命周期管理。

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::host::lock_policy::CriticalMutex;
use crate::services::remote_file::backend::RemoteFsBackend;

use super::dokan::DokanMount;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveMountState {
    Starting,
    Mounted {
        drive_letter: char,
        mount_path: String,
    },
    Stopping,
    Failed {
        reason: String,
    },
    Unavailable,
}

struct MountRecord {
    state: DriveMountState,
    _backend: Arc<dyn RemoteFsBackend>,
    dokan: Option<DokanMount>,
    _generation: u64,
}

/// 虚拟盘管理器。所有状态变更在互斥锁内串行化，账号切换或断连时可一次性卸载全部盘符。
pub struct VirtualDriveManager {
    mounts: CriticalMutex<HashMap<String, MountRecord>>,
    next_generation: AtomicU64,
}

impl Default for VirtualDriveManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualDriveManager {
    pub fn new() -> Self {
        Self {
            mounts: CriticalMutex::new(HashMap::new(), "Windows 虚拟盘状态表"),
            next_generation: AtomicU64::new(1),
        }
    }

    pub fn mount_device(
        &self,
        device_id: impl Into<String>,
        drive_letter: char,
        backend: Arc<dyn RemoteFsBackend>,
    ) -> io::Result<DriveMountState> {
        let device_id = device_id.into();
        let drive_letter = normalize_drive_letter(drive_letter)?;
        let mount_path = format!("{drive_letter}:\\");
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let mut mounts = self.mounts.lock().map_err(lock_error)?;

        if mounts.values().any(|record| {
            matches!(
                &record.state,
                DriveMountState::Mounted { drive_letter: letter, .. } if *letter == drive_letter
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "盘符已被其他远程设备占用",
            ));
        }
        if let Some(record) = mounts.get(&device_id) {
            // 失败或驱动不可用的记录仅用于最近一次状态回显，重连时允许覆盖重建。
            if matches!(
                record.state,
                DriveMountState::Failed { .. } | DriveMountState::Unavailable
            ) {
                mounts.remove(&device_id);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "设备已经挂载虚拟盘",
                ));
            }
        }

        mounts.insert(
            device_id.clone(),
            MountRecord {
                state: DriveMountState::Starting,
                _backend: backend.clone(),
                dokan: None,
                _generation: generation,
            },
        );
        let dokan = match DokanMount::start(&mount_path, backend, generation) {
            Ok(dokan) => dokan,
            Err(error) => {
                if let Some(record) = mounts.get_mut(&device_id) {
                    record.state = if error.kind() == io::ErrorKind::Unsupported {
                        DriveMountState::Unavailable
                    } else {
                        DriveMountState::Failed {
                            reason: error.to_string(),
                        }
                    };
                }
                return Err(error);
            }
        };
        if !dokan.is_running() {
            if let Some(record) = mounts.get_mut(&device_id) {
                record.state = DriveMountState::Unavailable;
            }
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Dokan 原生挂载句柄未运行，无法建立虚拟盘",
            ));
        }
        let state = DriveMountState::Mounted {
            drive_letter,
            mount_path,
        };
        if let Some(record) = mounts.get_mut(&device_id) {
            record.state = state.clone();
            record.dokan = Some(dokan);
        }
        Ok(state)
    }

    /// 从保留盘符范围 `Z..=R` 中挑选首个空闲且未被系统占用的盘符并挂载设备。
    pub fn mount_device_auto(
        &self,
        device_id: impl Into<String>,
        backend: Arc<dyn RemoteFsBackend>,
    ) -> io::Result<DriveMountState> {
        let candidate = {
            let mounts = self.mounts.lock().map_err(lock_error)?;
            ('R'..='Z').rev().find(|&drive_letter| {
                let in_table = mounts.values().any(|record| {
                    matches!(
                        &record.state,
                        DriveMountState::Mounted { drive_letter: letter, .. } if *letter == drive_letter
                    )
                });
                let drive_root = format!("{drive_letter}:\\");
                !in_table && !Path::new(&drive_root).exists()
            })
        };
        let Some(drive_letter) = candidate else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "没有可用的远程文件盘符（R–Z 均已占用）",
            ));
        };
        self.mount_device(device_id, drive_letter, backend)
    }

    pub fn unmount_device(&self, device_id: &str) -> io::Result<bool> {
        // 先在锁内摘除记录并释放互斥锁，避免 `DokanCloseHandle` 同步等待卸载完成期间阻塞其他状态查询。
        let mut record = {
            let mut mounts = self.mounts.lock().map_err(lock_error)?;
            let Some(record) = mounts.remove(device_id) else {
                return Ok(false);
            };
            record
        };
        record.state = DriveMountState::Stopping;
        if let Some(mut dokan) = record.dokan.take() {
            dokan.stop()?;
        }
        Ok(true)
    }

    pub fn state(&self, device_id: &str) -> io::Result<Option<DriveMountState>> {
        Ok(self
            .mounts
            .lock()
            .map_err(lock_error)?
            .get(device_id)
            .map(|record| record.state.clone()))
    }

    pub fn clear(&self) -> io::Result<()> {
        let ids = self
            .mounts
            .lock()
            .map_err(lock_error)?
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            self.unmount_device(&id)?;
        }
        Ok(())
    }
}

fn normalize_drive_letter(letter: char) -> io::Result<char> {
    let letter = letter.to_ascii_uppercase();
    if letter.is_ascii_alphabetic() {
        Ok(letter)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "盘符必须是 A-Z",
        ))
    }
}

fn lock_error(err: anyhow::Error) -> io::Error {
    io::Error::other(err.to_string())
}
