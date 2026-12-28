//! 更新包可以跨进程保留，但只有与当前安装环境和清单匹配的文件才能复用。

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::host::lock_policy::CacheMutex;
use crate::host::updater::installer::PlatformInstallMode;
use crate::host::updater::{staging_dir, AvailableUpdate, StagedUpdateMeta, UpdaterPhase};

use super::UpdaterInner;

#[cfg(test)]
mod tests;

/// 数据目录可能从另一台机器迁入。路径必须仍指向本实例暂存目录内的同名普通文件。
pub(super) fn restore(
    data_dir: &Path,
    current_build_id: &str,
    platform: &str,
    mode: &PlatformInstallMode,
) -> Option<UpdaterPhase> {
    let dir = staging_dir(data_dir);
    let raw = std::fs::read(dir.join("staged-meta.json")).ok()?;
    let StagedUpdateMeta {
        target,
        staged_path,
        ..
    } = serde_json::from_slice(&raw).ok()?;
    if target.build_id == current_build_id
        || target.capability != mode.capability()
        || !mode.accepts_asset(platform, &target.asset_name)
        || staged_path.parent() != Some(dir.as_path())
        || staged_path.file_name()? != target.asset_name.as_str()
        || !staged_path.symlink_metadata().ok()?.is_file()
    {
        return None;
    }
    Some(UpdaterPhase::ReadyToInstall {
        target,
        install_command_hint: mode.install_command_hint(&staged_path),
        staged_path,
    })
}

/// 同一次发布的各架构和格式共享构建标识，重发的同名包也可能有不同的摘要。
pub(super) fn can_reuse(phase: &UpdaterPhase, selected: &AvailableUpdate) -> bool {
    matches!(
        phase,
        UpdaterPhase::ReadyToInstall { target, staged_path, .. }
            if target.build_id == selected.build_id
                && target.asset_name == selected.asset_name
                && target.asset_sha256.eq_ignore_ascii_case(&selected.asset_sha256)
                && staged_path.is_file()
    )
}

/// 在更新器状态锁内只撤销恢复记录，保留安装包文件，避免误删正在使用的文件。
pub(super) fn invalidate(data_dir: &Path) {
    if let Err(err) = std::fs::remove_file(staging_dir(data_dir).join("staged-meta.json")) {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%err, "无法清除已失效的更新包暂存记录");
        }
    }
}

/// 在状态锁外校验磁盘内容。校验期间若切换了通道或目标，旧结果不得安装或清除新包。
pub(super) fn verified_path(inner: &CacheMutex<UpdaterInner>, data_dir: &Path) -> Result<PathBuf> {
    let snapshot = inner.lock().phase.clone();
    let UpdaterPhase::ReadyToInstall {
        target,
        staged_path,
        ..
    } = &snapshot
    else {
        bail!("尚未下载并校验就绪的更新包");
    };
    let result = verify_digest(staged_path, &target.asset_sha256);
    let mut guard = inner.lock();
    ensure!(guard.phase == snapshot, "更新目标已变更，请重新检查更新");
    if let Err(err) = result {
        invalidate(data_dir);
        guard.phase = UpdaterPhase::Available(target.clone());
        return Err(err);
    }
    Ok(staged_path.clone())
}

fn verify_digest(path: &Path, expected: &str) -> Result<()> {
    let mut file = std::fs::File::open(path).context("打开暂存更新包失败")?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        digest.update(&buffer[..len]);
    }
    ensure!(
        hex::encode(digest.finalize()).eq_ignore_ascii_case(expected.trim()),
        "暂存更新包的 SHA-256 校验失败，请重新下载"
    );
    Ok(())
}

/// 元数据仅用于跨进程恢复，写入失败不影响当前进程使用已完成的下载。
pub(super) fn persist(data_dir: &Path, meta: &StagedUpdateMeta) {
    let dir = staging_dir(data_dir);
    if std::fs::create_dir_all(&dir).is_ok() {
        if let Ok(bytes) = serde_json::to_vec_pretty(meta) {
            let _ = crate::host::atomic_file::write(&dir.join("staged-meta.json"), &bytes);
        }
    }
}
