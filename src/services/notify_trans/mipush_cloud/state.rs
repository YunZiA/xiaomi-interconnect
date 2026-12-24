//! MiPush 账号代次、订阅队列、密钥缓存和工作者生命周期。

use super::{PersistedMiPushState, PersistedPeerKeyEntry, mipush_cloud_worker_loop};
#[cfg(test)]
use super::NotifyTransService;
use std::{collections::{HashSet, BTreeMap}, path::{Path, PathBuf}, net::TcpStream, sync::{Arc, Mutex}};
use anyhow::Context;
use base64::Engine;

/// 云端通知订阅所需的最小账号凭据快照，由 Runtime 内存态提供，不接触磁盘或系统钥匙串。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloudAccountCredential {
    pub(crate) user_id: String,
    pub(crate) c_user_id: String,
    pub(crate) pass_token: String,
}

/// 账号凭据只读内存提供器：由 `Runtime` 激活会话时注入，自动反映刷新后的最新内存凭据。
pub(crate) type CloudCredentialProvider =
    Arc<dyn Fn() -> Option<CloudAccountCredential> + Send + Sync>;

/// 每个通知服务实例独占云连接、订阅队列与账号代次。工作者仅持有该状态，不持有 Runtime。
#[derive(Default)]
pub(crate) struct MiPushCloud {
    pub(super) pending_peers: Mutex<HashSet<String>>,
    pub(super) worker_started: Mutex<bool>,
    pub(super) subscribed_peers: Mutex<HashSet<String>>,
    pub(super) account: Mutex<CloudAccountSession>,
    // 投递可能锁定通知服务的 peers；不能持有 account 锁执行投递。
    pub(super) delivery_gate: Mutex<()>,
}

impl MiPushCloud {
    /// 云会话与任务租约任一受损均不能继续认证、持久化或投递；只能撤销当前会话。
    pub(super) fn healthy(&self) -> bool {
        !self.account.is_poisoned()
            && !self.delivery_gate.is_poisoned()
            && !self.pending_peers.is_poisoned()
            && !self.subscribed_peers.is_poisoned()
            && !self.worker_started.is_poisoned()
    }
}

#[derive(Default)]
pub(super) struct CloudAccountSession {
    pub(super) generation: u64,
    pub(super) user_id: Option<String>,
    pub(super) data_dir: Option<PathBuf>,
    pub(super) stream: Option<TcpStream>,
    pub(super) service: std::sync::Weak<super::NotifyTransService>,
    pub(super) credential_provider: Option<CloudCredentialProvider>,
}

impl CloudAccountSession {
    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.user_id.is_some()
    }

    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.user_id = None;
        self.data_dir = None;
        self.service = std::sync::Weak::new();
        self.credential_provider = None;
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

pub(crate) fn activate_account_session(
    cloud: &MiPushCloud,
    data_dir: &Path,
    user_id: &str,
    service: &std::sync::Arc<super::NotifyTransService>,
    credential_provider: CloudCredentialProvider,
) {
    if !cloud.healthy() { return; }
    let Ok(_delivery) = crate::host::lock_policy::lock_required(&cloud.delivery_gate, "云通知投递门禁") else { return; };
    let Ok(mut session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
    if session.user_id.as_deref() != Some(user_id) || session.data_dir.as_deref() != Some(data_dir)
    {
        session.invalidate();
        let Ok(mut pending) = crate::host::lock_policy::lock_required(&cloud.pending_peers, "云通知待订阅队列") else { return; };
        let Ok(mut subscribed) = crate::host::lock_policy::lock_required(&cloud.subscribed_peers, "云通知订阅状态") else { return; };
        pending.clear();
        subscribed.clear();
    }
    session.user_id = Some(user_id.to_string());
    session.data_dir = Some(data_dir.to_path_buf());
    session.service = std::sync::Arc::downgrade(service);
    session.credential_provider = Some(credential_provider);
}

/// 从 `Runtime` 注入的只读内存提供器获取当前代次的账号凭据，先释放会话锁再回调外部提供器。
pub(super) fn load_session_credential(
    cloud: &MiPushCloud,
    generation: u64,
) -> anyhow::Result<CloudAccountCredential> {
    anyhow::ensure!(cloud.healthy(), "云通知状态锁已毒化");
    let (expected_user, provider) = {
        let session = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")?;
        anyhow::ensure!(session.generation == generation, "云通知账号会话已变化");
        let user_id = session.user_id.clone().context("云通知账号已退出")?;
        let provider = session
            .credential_provider
            .clone()
            .context("云通知内存账号凭据提供器未初始化")?;
        (user_id, provider)
    };
    let cred = provider().context("云通知内存账号凭据不可用")?;
    anyhow::ensure!(cred.user_id == expected_user, "云通知账号会话已变化");
    anyhow::ensure!(!cred.pass_token.is_empty(), "云通知内存 passToken 不可用");
    Ok(cred)
}

/// 使旧会话的所有回调立即失效，并关闭阻塞在读取上的长连接。
pub(crate) fn deactivate_account_session(cloud: &MiPushCloud) {
    // 毒化后仍必须关闭旧流并丢弃任务；仅用于破坏性撤销，保留毒化标记，不允许重新激活。
    let _delivery = cloud.delivery_gate.lock().unwrap_or_else(|e| e.into_inner());
    let mut session = cloud.account.lock().unwrap_or_else(|e| e.into_inner());
    session.invalidate();
    cloud.pending_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    cloud.subscribed_peers.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub(crate) fn clear_account_session(cloud: &MiPushCloud, data_dir: &Path) {
    deactivate_account_session(cloud);
    for path in [
        mipush_state_path(data_dir),
        notify_trans_keys_path(data_dir),
    ] {
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%err, "清理云通知会话缓存失败");
            }
        }
    }
}

pub(super) fn is_current_session(cloud: &MiPushCloud, generation: u64) -> bool {
    cloud.healthy() && crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")
        .is_ok_and(|session| session.is_current(generation))
}

#[cfg(test)]
mod account_session_tests {
    use super::*;

    fn fixture_credential_provider(user_id: &str) -> CloudCredentialProvider {
        let uid = user_id.to_owned();
        Arc::new(move || {
            Some(CloudAccountCredential {
                user_id: uid.clone(),
                c_user_id: format!("c-{uid}"),
                pass_token: format!("pass-{uid}"),
            })
        })
    }

    #[test]
    fn poisoned_cloud_session_denies_access_and_cannot_be_reactivated() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let service = Arc::new(NotifyTransService::new());
        let root = PathBuf::from("fixture-poisoned-account");
        activate_account_session(
            &service.cloud,
            &root,
            "fixture-account",
            &service,
            fixture_credential_provider("fixture-account"),
        );
        let generation = service.cloud.account.lock().unwrap().generation;
        assert!(is_current_session(&service.cloud, generation));

        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _session = service.cloud.account.lock().unwrap();
            panic!("模拟账号会话更新中断");
        })).is_err());
        assert!(!is_current_session(&service.cloud, generation));
        assert!(load_persisted_peer_key_with_number(&service.cloud, "fixture-peer").is_none());
        deactivate_account_session(&service.cloud);
        activate_account_session(
            &service.cloud,
            &root,
            "fixture-next-account",
            &service,
            fixture_credential_provider("fixture-next-account"),
        );
        assert!(service.cloud.account.is_poisoned());
        let session = service.cloud.account.lock().err().expect("账号会话必须保持毒化").into_inner();
        assert!(session.user_id.is_none());
        assert!(session.data_dir.is_none());
    }

    #[test]
    fn logout_and_relogin_invalidate_old_worker_generation() {
        let mut session = CloudAccountSession::default();
        assert!(!session.is_current(0));
        session.user_id = Some("mock-account-a".into());
        session.data_dir = Some(std::path::PathBuf::from("fixture-a"));
        assert!(session.is_current(0));
        session.invalidate();
        assert!(session.data_dir.is_none());
        assert!(!session.is_current(0));
        session.user_id = Some("mock-account-b".into());
        assert!(!session.is_current(0));
        assert!(session.is_current(1));
    }

    #[test]
    fn account_state_and_workers_are_instance_local() {
        let a = Arc::new(NotifyTransService::new());
        let b = Arc::new(NotifyTransService::new());
        let root = std::env::temp_dir().join(format!("mipush-cloud-fixture-{}", uuid::Uuid::new_v4()));
        activate_account_session(
            &a.cloud,
            &root.join("a"),
            "fixture-account-a",
            &a,
            fixture_credential_provider("fixture-account-a"),
        );
        activate_account_session(
            &b.cloud,
            &root.join("b"),
            "fixture-account-b",
            &b,
            fixture_credential_provider("fixture-account-b"),
        );
        persist_peer_encryption_key(&a.cloud, "AABBCCDD", [7; 32], 1);
        persist_peer_encryption_key(&b.cloud, "AABBCCDD", [8; 32], 2);
        assert_eq!(load_persisted_peer_key_with_number(&a.cloud, "AABBCCDD"), Some(([7; 32], 1)));
        assert_eq!(load_persisted_peer_key_with_number(&b.cloud, "AABBCCDD"), Some(([8; 32], 2)));
        deactivate_account_session(&a.cloud);
        assert!(load_persisted_peer_key_with_number(&a.cloud, "AABBCCDD").is_none());
        assert_eq!(load_persisted_peer_key_with_number(&b.cloud, "AABBCCDD"), Some(([8; 32], 2)));
        *a.cloud.worker_started.lock().unwrap() = true;
        mipush_cloud_worker_loop(a.cloud.clone());
        assert!(!*a.cloud.worker_started.lock().unwrap());
        deactivate_account_session(&b.cloud);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn load_session_credential_reads_live_memory_provider_and_rejects_stale_or_mismatched_user() {
        let service = Arc::new(NotifyTransService::new());
        let root = PathBuf::from("fixture-live-cred");
        let live_cred = Arc::new(Mutex::new(Some(CloudAccountCredential {
            user_id: "fixture-user-1".into(),
            c_user_id: "c-user-1".into(),
            pass_token: "pass-v1".into(),
        })));
        let reader_cell = Arc::clone(&live_cred);
        let provider: CloudCredentialProvider =
            Arc::new(move || reader_cell.lock().ok().and_then(|g| g.clone()));

        activate_account_session(&service.cloud, &root, "fixture-user-1", &service, provider);
        let generation = service.cloud.account.lock().unwrap().generation;

        assert_eq!(
            load_session_credential(&service.cloud, generation).unwrap().pass_token,
            "pass-v1"
        );

        // 模拟 Runtime 自动刷新凭据后原地更新内存值，云会话无需重读钥匙串即可看到新 passToken。
        live_cred.lock().unwrap().as_mut().unwrap().pass_token = "pass-v2".into();
        assert_eq!(
            load_session_credential(&service.cloud, generation).unwrap().pass_token,
            "pass-v2"
        );

        // 空 passToken 或不匹配账号必须被拒绝。
        live_cred.lock().unwrap().as_mut().unwrap().pass_token.clear();
        assert!(load_session_credential(&service.cloud, generation).is_err());

        *live_cred.lock().unwrap() = Some(CloudAccountCredential {
            user_id: "fixture-other-user".into(),
            c_user_id: "c-other".into(),
            pass_token: "pass-other".into(),
        });
        assert!(load_session_credential(&service.cloud, generation).is_err());

        // 退出会话后旧代次立刻失效，且提供器被清空。
        *live_cred.lock().unwrap() = Some(CloudAccountCredential {
            user_id: "fixture-user-1".into(),
            c_user_id: "c-user-1".into(),
            pass_token: "pass-v3".into(),
        });
        deactivate_account_session(&service.cloud);
        assert!(load_session_credential(&service.cloud, generation).is_err());
        assert!(service.cloud.account.lock().unwrap().credential_provider.is_none());
    }
}

/// 判断当前是否允许运行云端 MiPush 通知流转（受总开关与通知流转开关控制）。
pub(super) fn is_cloud_relay_enabled(cloud: &MiPushCloud) -> bool {
    if !cloud.healthy() { return false; }
    let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return false; };
    let service = session.service.upgrade();
    service.is_some_and(|service| service.is_relay_enabled())
}

/// 清空云端已订阅设备集合，使通知流转重新开启后能重新向云端注册订阅。
pub(crate) fn clear_subscribed_cloud_peers(cloud: &MiPushCloud) {
    if let Ok(mut peers) = crate::host::lock_policy::lock_required(&cloud.subscribed_peers, "云通知订阅状态") {
        peers.clear();
    }
}

/// 请求将 `peer_device_id`（8 位十六进制短 ID，例如 `"A1B2C3D4"`）向小米云
/// （`mic/interconnect/v1/notification/trans/subscribe`）注册通知订阅，并在未启动时
/// 拉起后台 MiPush 长连接接收线程。
pub(crate) fn ensure_mipush_cloud_subscriber(cloud: &Arc<MiPushCloud>, peer_device_id: &str) {
    if !cloud.healthy() { return; }
    let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
    if !session.service.upgrade().is_some_and(|service| service.is_relay_enabled()) { return; }
    let clean = peer_device_id
        .trim()
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    if clean.len() == 8 && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        let Ok(mut pending) = crate::host::lock_policy::lock_required(&cloud.pending_peers, "云通知待订阅队列") else { return; };
        pending.insert(clean);
    }
    drop(session);
    let Ok(mut started) = crate::host::lock_policy::lock_required(&cloud.worker_started, "云通知工作者租约") else { return; };
    if !*started {
        let owner = cloud.clone();
        match std::thread::Builder::new()
            .name("xiaomi-mipush-cloud".into())
            .spawn(move || mipush_cloud_worker_loop(owner)) {
            Ok(_) => *started = true,
            Err(error) => tracing::warn!(%error, "无法启动云通知工作者"),
        }
    }
}

fn mipush_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("mipush_state.json")
}

pub(super) fn load_mipush_state(data_dir: &Path) -> Option<PersistedMiPushState> {
    let bytes = std::fs::read(mipush_state_path(data_dir)).ok()?;
    let state: PersistedMiPushState = serde_json::from_slice(&bytes).ok()?;
    if state.user_id.is_empty()
        || state.token.is_empty()
        || state.ssecurity.is_empty()
        || !state.xmsf_v2
        || state.resource.is_empty()
    {
        return None;
    }
    Some(state)
}

pub(super) fn save_mipush_state(cloud: &MiPushCloud, data_dir: &Path, state: &PersistedMiPushState, generation: u64) {
    if !cloud.healthy() { return; }
    let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
    if !session.is_current(generation) || session.data_dir.as_deref() != Some(data_dir) {
        return;
    }
    let path = mipush_state_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(state) {
        let _ = crate::host::atomic_file::write(&path, &bytes);
    }
}

fn notify_trans_keys_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("notify_trans_keys.json")
}

pub(crate) fn persist_peer_encryption_key(cloud: &MiPushCloud, peer_id: &str, key: [u8; 32], encryption_number: i32) {
    if !cloud.healthy() { return; }
    let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
    let Some(data_dir) = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())
    else {
        return;
    };
    let path = notify_trans_keys_path(data_dir);
    let mut map: BTreeMap<String, PersistedPeerKeyEntry> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let norm = super::super::client::peer_key(peer_id);
    let new_b64 = base64::engine::general_purpose::STANDARD.encode(key);
    let prev_key_b64 = map
        .get(&norm)
        .map(|old| {
            if old.key_b64 != new_b64 && !old.key_b64.is_empty() {
                old.key_b64.clone()
            } else {
                old.prev_key_b64.clone()
            }
        })
        .unwrap_or_default();
    map.insert(
        norm,
        PersistedPeerKeyEntry {
            key_b64: new_b64,
            encryption_number,
            prev_key_b64,
        },
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&map) {
        let _ = crate::host::atomic_file::write(&path, &bytes);
    }
}

pub(crate) fn load_persisted_peer_key_with_number(cloud: &MiPushCloud, peer_id: &str) -> Option<([u8; 32], i32)> {
    if !cloud.healthy() { return None; }
    let session = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话").ok()?;
    let data_dir = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())?;
    let path = notify_trans_keys_path(data_dir);
    let bytes = std::fs::read(&path).ok()?;
    let map = serde_json::from_slice::<BTreeMap<String, PersistedPeerKeyEntry>>(&bytes).ok()?;
    let norm = super::super::client::peer_key(peer_id);
    let entry = map.get(&norm)?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(entry.key_b64.trim())
        .ok()?;
    let arr = <[u8; 32]>::try_from(raw.as_slice()).ok()?;
    Some((arr, entry.encryption_number))
}

pub(crate) fn load_persisted_peer_keys(cloud: &MiPushCloud, peer_id: &str) -> Vec<[u8; 32]> {
    if !cloud.healthy() { return Vec::new(); }
    let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return Vec::new(); };
    let Some(data_dir) = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())
    else {
        return Vec::new();
    };
    let path = notify_trans_keys_path(data_dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let Ok(map) = serde_json::from_slice::<BTreeMap<String, PersistedPeerKeyEntry>>(&bytes) else {
        return Vec::new();
    };
    let norm = super::super::client::peer_key(peer_id);
    let mut out = Vec::new();
    if let Some(entry) = map.get(&norm) {
        for b64 in [&entry.key_b64, &entry.prev_key_b64] {
            if !b64.trim().is_empty() {
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                    if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
                        if !out.contains(&arr) {
                            out.push(arr);
                        }
                    }
                }
            }
        }
    }
    for (id, entry) in &map {
        if id != &norm {
            for b64 in [&entry.key_b64, &entry.prev_key_b64] {
                if !b64.trim().is_empty() {
                    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                        if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
                            if !out.contains(&arr) {
                                out.push(arr);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}
