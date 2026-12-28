//! 分布式 KV 同步服务（`DistDatabaseService` 通道）。
//!
//! 在内存 [`KvStore`] 之上实现 `SyncDataController` / `NetworkSyncController` 状态机：
//! - `PULL_REQUEST` → 返回比对端 `max_version` 更新的条目（对应 `getAllKvDataOverVersion`）；
//!   若对端水位线超前于本端，则递增 `reset_count` 并全量返回。
//! - `PUSH_REQUEST` → 当 `remote_max_version` 与本端水位线一致时直接应用；
//!   水位线校验失败时触发一次全量拉取。
//! - `PULL_RESPONSE` / `PUSH_RESPONSE` → 合并远端条目（`REMOVE` 墓碑删除本地键，
//!   按 `write_version` 执行 last-write-wins）并完结对应会话。

pub mod proto;

use crate::host::lock_policy::{CriticalMutex, LatchMutex};
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tracing::{debug, warn};

use crate::services::{service_mask, InterconnectService};

pub use proto::{action_type, data_flag, KvData, Packet, SyncData};

/// 远端变更合并到本地存储后触发的监听回调（对应 `SubscribeManager.notifyChange`）。
pub trait KvChangeListener: Send + Sync {
    fn on_change(&self, service_id: &str, remote_device: &str, merged: &[KvData]);
}

/// 内存分布式 KV 存储，按 `(service_id, remote_device_id) → key → KvData` 分片
/// （对应 `DBController.getAllKvData(serviceId, deviceId)`）。
#[derive(Default)]
pub struct KvStore {
    /// `(service, device)` → `key` → `KvData`
    entries: HashMap<(String, String), HashMap<String, KvData>>,
    /// `(service, device)` → 最大写入版本水位线
    max_version: HashMap<(String, String), i64>,
    /// `device` → 最近收到的 `seq_num`
    seq_num: HashMap<String, i32>,
    /// `(service, device)` → 重置计数
    reset_count: HashMap<(String, String), i32>,
}

impl KvStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 本地写入：按指定写入版本写入或更新条目。
    pub fn put(&mut self, service: &str, device: &str, key: &str, value: Vec<u8>, write_version: i64) {
        self.apply_entry(
            service,
            device,
            KvData {
                key: key.to_string(),
                value,
                write_version,
                flag: data_flag::UPDATE,
            },
        );
    }

    /// 本地删除：写入 `REMOVE` 墓碑并移除本地条目。
#[cfg(target_os = "linux")]
    pub fn delete(&mut self, service: &str, device: &str, key: &str, write_version: i64) {
        self.apply_entry(
            service,
            device,
            KvData {
                key: key.to_string(),
                value: Vec::new(),
                write_version,
                flag: data_flag::REMOVE,
            },
        );
    }

    /// 合并远端条目：按 `write_version` 执行 last-write-wins，`REMOVE` 墓碑会删除本地键。
    pub fn apply_entry(&mut self, service: &str, device: &str, entry: KvData) -> bool {
        let bucket = self
            .entries
            .entry((service.to_string(), device.to_string()))
            .or_default();
        let wins = bucket
            .get(&entry.key)
            .map(|old| entry.write_version >= old.write_version)
            .unwrap_or(true);
        if !wins {
            return false;
        }
        let wm = self
            .max_version
            .entry((service.to_string(), device.to_string()))
            .or_insert(0);
        if entry.write_version > *wm {
            *wm = entry.write_version;
        }
        if entry.flag == data_flag::REMOVE {
            bucket.remove(&entry.key);
        } else {
            bucket.insert(entry.key.clone(), entry);
        }
        true
    }

    /// 返回 `(service, device)` 下写入版本大于 `version` 的全部存活条目（对应 `getAllKvDataOverVersion`）。
    pub fn entries_over_version(
        &self,
        service: &str,
        device: &str,
        version: i64,
    ) -> Vec<KvData> {
        self.entries
            .get(&(service.to_string(), device.to_string()))
            .map(|bucket| {
                bucket
                    .values()
                    .filter(|e| e.write_version > version)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 返回 `(service, device)` 下的全部存活条目（对应 `getAllKvData`）。
    pub fn all_entries(&self, service: &str, device: &str) -> Vec<KvData> {
        self.entries
            .get(&(service.to_string(), device.to_string()))
            .map(|b| b.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn get(&self, service: &str, device: &str, key: &str) -> Option<&KvData> {
        self.entries
            .get(&(service.to_string(), device.to_string()))
            .and_then(|b| b.get(key))
    }

    pub fn max_version(&self, service: &str, device: &str) -> i64 {
        self.max_version
            .get(&(service.to_string(), device.to_string()))
            .copied()
            .unwrap_or(0)
    }

    pub fn seq_num(&self, device: &str) -> i32 {
        self.seq_num.get(device).copied().unwrap_or(0)
    }

    pub fn update_seq_num(&mut self, device: &str, seq: i32) {
        self.seq_num.insert(device.to_string(), seq);
    }

    pub fn reset_count(&self, service: &str, device: &str) -> i32 {
        self.reset_count
            .get(&(service.to_string(), device.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// 递增重置计数使对端能够检测到重置分歧（上游使用随机整数 `SecureRandom`）。
    pub fn bump_reset_count(&mut self, service: &str, device: &str) {
        let key = (service.to_string(), device.to_string());
        let cur = self.reset_count.entry(key).or_insert(0);
        *cur = cur.wrapping_add(1);
    }
}

/// `DistDatabaseService`：增量 KV 同步服务端点。
pub struct KvSyncService {
    local_device_id: LatchMutex<String>,
    store: Arc<CriticalMutex<KvStore>>,
    listener: LatchMutex<Option<Arc<dyn KvChangeListener>>>,
    session_ids: LatchMutex<HashSet<i64>>,
    session_seed: AtomicI64,
    outbound: LatchMutex<HashMap<String, VecDeque<Packet>>>,
    /// 本地写入的单调版本计数器（对应 `MetaData.maxVersion`）。
    local_version: AtomicI64,
}

impl KvSyncService {
    pub fn new(local_device_id: impl Into<String>) -> Self {
        Self {
            local_device_id: LatchMutex::new(local_device_id.into()),
            store: Arc::new(CriticalMutex::new(KvStore::new(), "键值同步存储")),
            listener: LatchMutex::new(None),
            session_ids: LatchMutex::new(HashSet::new()),
            session_seed: AtomicI64::new(1),
            outbound: LatchMutex::default(),
            local_version: AtomicI64::new(0),
        }
    }

    /// 本地写入归属的设备 ID（对应 `DeviceInfo.deviceId`）。
    pub fn local_device_id(&self) -> String {
        self.local_device_id.with(|id| id.clone())
    }

    /// 旧代次结束后同时撤销条目、水位和未确认的请求，避免向新账号推送历史内容。
    pub(crate) fn replace_local_id(&self, id: &str) {
        self.session_ids.with(|ids| ids.clear());
        self.outbound.with(|outbound| outbound.clear());
        self.store.teardown(|store| *store = KvStore::new());
        self.local_device_id.with(|local| *local = id.to_owned());
    }

    pub fn store(&self) -> Arc<CriticalMutex<KvStore>> {
        Arc::clone(&self.store)
    }

    fn enqueue(&self, peer: &str, packet: Packet) {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            outbound.entry(peer).or_default().push_back(packet);
        });
    }

    /// 取出待发往指定对端的已编码出站报文。
    pub fn drain_outbound_for(&self, peer: &str) -> Vec<Vec<u8>> {
        self.take_pending_for(peer).into_iter().map(|packet| packet.encode_to_vec()).collect()
    }

    pub(crate) fn take_pending_for(&self, peer: &str) -> Vec<Packet> {
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            outbound
                .remove(&peer)
                .map_or_else(Vec::new, |queue| queue.into_iter().collect())
        })
    }

    pub(crate) fn requeue_pending_for(&self, peer: &str, packets: Vec<Packet>) {
        if packets.is_empty() { return; }
        let peer = crate::continuity::netbus::peer::canonical_peer_key(peer);
        self.outbound.with(|outbound| {
            let queue = outbound.entry(peer).or_default();
            for packet in packets.into_iter().rev() {
                queue.push_front(packet);
            }
        });
    }

    fn next_session_id(&self) -> i64 {
        self.session_seed.fetch_add(1, Ordering::Relaxed)
    }

    /// 本地写入并向对端推送（对应 `PutAction` 的 `PUSH` 同步模式）。
    pub fn put_and_push(&self, service_id: &str, remote_device: &str, key: &str, value: Vec<u8>) {
        let version = self.local_version.fetch_add(1, Ordering::Relaxed) + 1;
        let Ok(mut store) = self.store.lock() else {
            return;
        };
        store.put(service_id, &self.local_device_id(), key, value.clone(), version);
        drop(store);
        if remote_device.trim().is_empty() { return; }
        self.push_entries(service_id, remote_device, vec![KvData {
            key: key.to_string(),
            value,
            write_version: version,
            flag: data_flag::UPDATE,
        }]);
    }

    /// 为已构造的 KV 条目入队 `PUSH_REQUEST`。
    fn push_entries(&self, service_id: &str, remote_device: &str, entries: Vec<KvData>) {
        let session_id = self.next_session_id();
        let local = self.local_device_id();
        let (remote_max, seq, reset) = {
            let Ok(store) = self.store.lock() else {
                return;
            };
            (
                store.max_version(service_id, remote_device),
                store.seq_num(remote_device),
                store.reset_count(service_id, &local),
            )
        };
        let sync = SyncData {
            service_id: service_id.to_string(),
            device_id: local,
            max_version: entries
                .iter()
                .map(|e| e.write_version)
                .max()
                .unwrap_or(0),
            seq_num: seq,
            flag: data_flag::DEFAULT,
            kv_data: entries,
            reset_count: reset,
            remote_device_id: remote_device.to_string(),
            remote_max_version: remote_max,
        };
        let packet = Packet::build(action_type::PUSH_REQUEST, session_id, 0, 0, vec![sync]);
        self.session_ids.with(|ids| {
            ids.insert(session_id);
        });
        self.enqueue(remote_device, packet);
    }

    /// 发起 `PULL` 同步请求：向 `remote_device` 拉取高于本端水位线的 `service_id` 条目。
    pub fn request_pull(&self, service_id: &str, remote_device: &str) -> i64 {
        let session_id = self.next_session_id();
        let (max_version, seq, reset) = {
            let Ok(store) = self.store.lock() else {
                return session_id;
            };
            (
                store.max_version(service_id, remote_device),
                store.seq_num(remote_device),
                store.reset_count(service_id, remote_device),
            )
        };
        let sync = SyncData {
            service_id: service_id.to_string(),
            device_id: self.local_device_id(),
            max_version,
            seq_num: seq,
            flag: data_flag::DEFAULT,
            kv_data: Vec::new(),
            reset_count: reset,
            remote_device_id: remote_device.to_string(),
            remote_max_version: 0,
        };
        let packet = Packet::build(action_type::PULL_REQUEST, session_id, 0, 0, vec![sync]);
        self.session_ids.with(|ids| {
            ids.insert(session_id);
        });
        self.enqueue(remote_device, packet);
        session_id
    }

    fn handle_pull_request(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        let local = self.local_device_id();
        // 构造 PULL_RESPONSE，返回比对端 max_version 更新的条目。
        let mut response_rows = Vec::new();
        let Ok(mut store) = self.store.lock() else {
            return;
        };
        for req in list {
            let local_max = store.max_version(&req.service_id, &local);
            let data = if req.max_version > local_max {
                // 对端水位线超前于本端：触发重置计数递增并全量下发。
                store.bump_reset_count(&req.service_id, &local);
                store.all_entries(&req.service_id, &local)
            } else {
                store.entries_over_version(
                    &req.service_id,
                    &local,
                    req.max_version,
                )
            };
            response_rows.push(SyncData {
                service_id: req.service_id.clone(),
                device_id: local.clone(),
                max_version: local_max,
                seq_num: store.seq_num(&local),
                flag: data_flag::DEFAULT,
                kv_data: data,
                reset_count: store.reset_count(&req.service_id, &local),
                remote_device_id: peer_id.to_string(),
                remote_max_version: req.max_version,
            });
        }
        drop(store);
        self.enqueue(peer_id, Packet::build(
            action_type::PULL_RESPONSE,
            session_id,
            0,
            0,
            response_rows,
        ));
    }

    /// 应用单条远端 `SyncData`，返回实际合并变更的条目列表。
    fn merge_sync_row(&self, peer_id: &str, row: &SyncData) -> Vec<KvData> {
        let Ok(mut store) = self.store.lock() else {
            return Vec::new();
        };
        let mut merged = Vec::new();
        // reset_count 发生分歧时清空本地对应 (service, peer) 桶。
        if row.reset_count != 0 && row.reset_count != store.reset_count(&row.service_id, peer_id) {
            if let Some(bucket) = store
                .entries
                .get_mut(&(row.service_id.clone(), peer_id.to_string()))
            {
                bucket.clear();
            }
        }
        for kv in &row.kv_data {
            if store.apply_entry(&row.service_id, peer_id, kv.clone()) {
                merged.push(kv.clone());
            }
        }
        store.update_seq_num(peer_id, row.seq_num);
        merged
    }

    fn handle_push_request(&self, peer_id: &str, _session_id: i64, list: &[SyncData]) {
        let Some(row) = list.first() else { return };
        // 水位线校验：对端视角中的我方 max_version 必须与本端一致。
        let Ok(store) = self.store.lock() else {
            return;
        };
        let our_max = store.max_version(&row.service_id, peer_id);
        drop(store);
        if row.remote_max_version != our_max {
            debug!(
                peer_id,
                service = %row.service_id,
                remote_max = row.remote_max_version,
                our_max,
                "push watermark mismatch, issuing full pull"
            );
            self.request_pull(&row.service_id, peer_id);
            return;
        }
        for row in list {
            let merged = self.merge_sync_row(peer_id, row);
            if !merged.is_empty() {
                if let Some(l) = self.listener.with(|slot| slot.clone()) {
                    l.on_change(&row.service_id, peer_id, &merged);
                }
            }
        }
    }

    fn handle_pull_response(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        self.session_ids.with(|ids| {
            ids.remove(&session_id);
        });
        for row in list {
            let merged = self.merge_sync_row(peer_id, row);
            if !merged.is_empty() {
                if let Some(l) = self.listener.with(|slot| slot.clone()) {
                    l.on_change(&row.service_id, peer_id, &merged);
                }
            }
        }
    }

    fn handle_push_response(&self, session_id: i64) {
        // 我方发送请求的 ACK 确认：直接移除对应挂起会话。
        self.session_ids.with(|ids| {
            ids.remove(&session_id);
        });
    }

    fn handle_pull_by_keys_request(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        let local = self.local_device_id();
        // 对应 `SyncDataController`：按请求键过滤本地条目，并以 `PULL_RESPONSE (2)` 返回。
        let mut response_rows = Vec::new();
        let Ok(store) = self.store.lock() else {
            return;
        };
        for req in list {
            let local_max = store.max_version(&req.service_id, &local);
            let wanted: HashSet<&str> =
                req.kv_data.iter().map(|k| k.key.as_str()).collect();
            let data = store
                .all_entries(&req.service_id, &local)
                .into_iter()
                .filter(|e| wanted.contains(e.key.as_str()))
                .collect();
            response_rows.push(SyncData {
                service_id: req.service_id.clone(),
                device_id: local.clone(),
                max_version: local_max,
                seq_num: store.seq_num(&local),
                flag: data_flag::DEFAULT,
                kv_data: data,
                reset_count: store.reset_count(&req.service_id, &local),
                remote_device_id: peer_id.to_string(),
                remote_max_version: req.max_version,
            });
        }
        drop(store);
        self.enqueue(peer_id, Packet::build(
            action_type::PULL_RESPONSE,
            session_id,
            0,
            0,
            response_rows,
        ));
        debug!(peer_id, session_id, "handled pull_by_keys request");
    }

    /// 会话分派器调用的同步入站入口。
    pub fn handle_payload(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        let packet = Packet::decode(payload)?;
        self.dispatch(peer_id, packet)
    }

    fn dispatch(&self, peer_id: &str, packet: Packet) -> Result<()> {
        match packet.action_type {
            action_type::PULL_REQUEST => {
                self.handle_pull_request(peer_id, packet.session_id, &packet.sync_data)
            }
            action_type::PUSH_REQUEST => {
                self.handle_push_request(peer_id, packet.session_id, &packet.sync_data)
            }
            action_type::PULL_RESPONSE => {
                self.handle_pull_response(peer_id, packet.session_id, &packet.sync_data)
            }
            action_type::PUSH_RESPONSE => self.handle_push_response(packet.session_id),
            action_type::PULL_BY_KEYS_REQUEST => {
                self.handle_pull_by_keys_request(peer_id, packet.session_id, &packet.sync_data)
            }
            action_type::PULL_BY_KEYS_RESPONSE => {
                self.session_ids.with(|ids| {
                    ids.remove(&packet.session_id);
                });
            }
            other => {
                warn!(other, "unknown kv sync action type");
                bail!("unknown kv sync action type {other}");
            }
        }
        if packet.medium_types > 0 {
            debug!(
                peer_id,
                medium_types = packet.medium_types,
                "peer online mediums advertised"
            );
        }
        Ok(())
    }
}

impl InterconnectService for KvSyncService {
    /// 对应 `com.xiaomi.dist.data.communicate.lyrasdk.ContinuityConstant.SERVICE_NAME`。
    fn service_name(&self) -> &'static str {
        "DistDatabaseService"
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }





}

#[cfg(test)]
mod outbound_tests {
    use super::*;

    #[test]
    fn pending_pushes_are_drained_only_by_their_target_peer() {
        let service = KvSyncService::new("ABCDEF00");
        service.put_and_push("example", "ABCDEF01", "first", vec![1]);
        service.put_and_push("example", "ABCDEF02", "second", vec![2]);
        let a = service.drain_outbound_for("abcdef01");
        let b = service.drain_outbound_for("ABCDEF02");
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(Packet::decode(&a[0]).unwrap().sync_data[0].remote_device_id, "ABCDEF01");
        assert_eq!(Packet::decode(&b[0]).unwrap().sync_data[0].remote_device_id, "ABCDEF02");
    }
}

