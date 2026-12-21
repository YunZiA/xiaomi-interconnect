//! 账号云快照及相册缩略图缓存。

use super::*;

fn cloud_snapshot_cache_path(data_dir: &Path, user_id: &str) -> PathBuf {
    data_dir
        .join("xiaomi")
        .join(format!("micloud_snapshot_{user_id}.json"))
}

pub fn micloud_thumbs_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("xiaomi").join("micloud_thumbs");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn load_cached_cloud_snapshot(data_dir: &Path, user_id: &str) -> Option<CloudSnapshot> {
    if user_id.trim().is_empty() || user_id == "未登录" {
        return None;
    }
    let raw = fs::read_to_string(cloud_snapshot_cache_path(data_dir, user_id)).ok()?;
    let snap: CloudSnapshot = serde_json::from_str(&raw).ok()?;
    (snap.user_id == user_id).then_some(snap)
}

pub fn save_cached_cloud_snapshot(data_dir: &Path, snap: &CloudSnapshot) {
    if snap.user_id.trim().is_empty() {
        return;
    }
    let write = || {
        let path = cloud_snapshot_cache_path(data_dir, &snap.user_id);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(snap) {
            let _ = crate::host::atomic_file::write(&path, text.as_bytes());
        }
    };
    write();
}

pub fn clear_cached_cloud_snapshot(data_dir: &Path, user_id: &str) {
    if !user_id.is_empty() {
        let _ = fs::remove_file(cloud_snapshot_cache_path(data_dir, user_id));
    }
}
