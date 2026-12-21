//! Distributed KV sync service (`DistDatabaseService` channel).
//!
//! Implements the `SyncDataController`/`NetworkSyncController` state machine
//! on top of an in-memory [`KvStore`]:
//! - `PULL_REQUEST` → reply `PULL_RESPONSE` with entries newer than the
//!   remote's `max_version` (`getAllKvDataOverVersion`), or all entries when
//!   the remote's watermark is ahead of ours (reset-count bump semantics).
//! - `PUSH_REQUEST` → apply entries when `remote_max_version` matches our
//!   watermark; otherwise trigger a full pull (watermark 校验失败).
//! - `PULL_RESPONSE` / `PUSH_RESPONSE` → merge remote entries
//!   (REMOVE tombstones delete keys; last-write-wins by `write_version`)
//!   and complete the tracked session.

pub mod proto;

use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::services::{service_mask, InterconnectService};
use crate::transport::TransportConnection;

pub use proto::{action_type, data_flag, KvData, Packet, SyncData};

/// Callback invoked when remote changes were applied to the local store
/// (`SubscribeManager.notifyChange`).
pub trait KvChangeListener: Send + Sync {
    fn on_change(&self, service_id: &str, remote_device: &str, merged: &[KvData]);
}

/// In-memory distributed KV store.
///
/// Data is sharded as `(service_id, remote_device_id) → key → entry`,
/// mirroring `DBController.getAllKvData(serviceId, deviceId)`.
#[derive(Default)]
pub struct KvStore {
    /// (service, device) → key → KvData
    entries: HashMap<(String, String), HashMap<String, KvData>>,
    /// (service, device) → max write version watermark
    max_version: HashMap<(String, String), i64>,
    /// device → last seen seq_num
    seq_num: HashMap<String, i32>,
    /// (service, device) → reset count
    reset_count: HashMap<(String, String), i32>,
}

impl KvStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Local write: assign a new write version and store the entry.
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

    /// Local delete: write a tombstone.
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

    /// Merge a remote entry; last write version wins. REMOVE tombstones
    /// delete the local row.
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

    /// All live entries for `(service, device)` newer than `version`
    /// (`getAllKvDataOverVersion`).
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

    /// Every live entry for `(service, device)` (`getAllKvData`).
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

    /// `metaData.setResetCount(new SecureRandom().nextInt())` equivalent:
    /// deterministic enough for our store — bump a monotonically random-ish
    /// counter so peers detect reset divergence.
    pub fn bump_reset_count(&mut self, service: &str, device: &str) {
        let key = (service.to_string(), device.to_string());
        let cur = self.reset_count.entry(key).or_insert(0);
        *cur = cur.wrapping_add(1);
    }
}

/// `DistDatabaseService`: incremental KV sync endpoint.
pub struct KvSyncService {
    local_device_id: String,
    store: Arc<Mutex<KvStore>>,
    listener: Mutex<Option<Arc<dyn KvChangeListener>>>,
    session_ids: Mutex<HashSet<i64>>,
    session_seed: AtomicI64,
    outbound_tx: mpsc::UnboundedSender<Packet>,
    outbound_rx: Mutex<mpsc::UnboundedReceiver<Packet>>,
    /// Version counter for local writes (`MetaData.maxVersion` analogue).
    local_version: AtomicI64,
}

impl KvSyncService {
    pub fn new(local_device_id: impl Into<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            local_device_id: local_device_id.into(),
            store: Arc::new(Mutex::new(KvStore::new())),
            listener: Mutex::new(None),
            session_ids: Mutex::new(HashSet::new()),
            session_seed: AtomicI64::new(1),
            outbound_tx: tx,
            outbound_rx: Mutex::new(rx),
            local_version: AtomicI64::new(0),
        }
    }

    /// Device id local writes are stored under (`DeviceInfo.deviceId`).
    pub fn local_device_id(&self) -> &str {
        &self.local_device_id
    }

    pub fn store(&self) -> Arc<Mutex<KvStore>> {
        Arc::clone(&self.store)
    }

    pub fn set_listener(&self, listener: Arc<dyn KvChangeListener>) {
        *self.listener.lock().unwrap() = Some(listener);
    }

    fn enqueue(&self, packet: Packet) {
        if let Err(err) = self.outbound_tx.send(packet) {
            warn!(?err, "kv sync outbound queue closed");
        }
    }

    /// Drain encoded packets queued for the transport layer.
    pub fn drain_outbound(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut rx = self.outbound_rx.lock().unwrap();
        while let Ok(pkt) = rx.try_recv() {
            out.push(pkt.encode_to_vec());
        }
        out
    }

    fn next_session_id(&self) -> i64 {
        self.session_seed.fetch_add(1, Ordering::Relaxed)
    }

    /// `PutAction`: apply locally and PUSH to the peer (syncMode PUSH).
    pub fn put_and_push(&self, service_id: &str, remote_device: &str, key: &str, value: Vec<u8>) {
        let version = self.local_version.fetch_add(1, Ordering::Relaxed) + 1;
        self.store
            .lock()
            .unwrap()
            .put(service_id, &self.local_device_id, key, value.clone(), version);
        self.push_entries(service_id, remote_device, vec![KvData {
            key: key.to_string(),
            value,
            write_version: version,
            flag: data_flag::UPDATE,
        }]);
    }

    /// `DeleteAction`: tombstone locally and PUSH to the peer.
    pub fn delete_and_push(&self, service_id: &str, remote_device: &str, key: &str) {
        let version = self.local_version.fetch_add(1, Ordering::Relaxed) + 1;
        self.store
            .lock()
            .unwrap()
            .delete(service_id, &self.local_device_id, key, version);
        self.push_entries(service_id, remote_device, vec![KvData {
            key: key.to_string(),
            value: Vec::new(),
            write_version: version,
            flag: data_flag::REMOVE,
        }]);
    }

    /// Queue a PUSH_REQUEST for already-built entries.
    fn push_entries(&self, service_id: &str, remote_device: &str, entries: Vec<KvData>) {
        let session_id = self.next_session_id();
        let (remote_max, seq, reset) = {
            let store = self.store.lock().unwrap();
            (
                store.max_version(service_id, remote_device),
                store.seq_num(remote_device),
                store.reset_count(service_id, &self.local_device_id),
            )
        };
        let sync = SyncData {
            service_id: service_id.to_string(),
            device_id: self.local_device_id.clone(),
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
        self.session_ids.lock().unwrap().insert(session_id);
        self.enqueue(packet);
    }

    /// `SyncAction` syncMode PULL: ask `remote_device` for entries newer than
    /// our watermark for `service_id`.
    pub fn request_pull(&self, service_id: &str, remote_device: &str) -> i64 {
        let session_id = self.next_session_id();
        let (max_version, seq, reset) = {
            let store = self.store.lock().unwrap();
            (
                store.max_version(service_id, remote_device),
                store.seq_num(remote_device),
                store.reset_count(service_id, remote_device),
            )
        };
        let sync = SyncData {
            service_id: service_id.to_string(),
            device_id: self.local_device_id.clone(),
            max_version,
            seq_num: seq,
            flag: data_flag::DEFAULT,
            kv_data: Vec::new(),
            reset_count: reset,
            remote_device_id: remote_device.to_string(),
            remote_max_version: 0,
        };
        let packet = Packet::build(action_type::PULL_REQUEST, session_id, 0, 0, vec![sync]);
        self.session_ids.lock().unwrap().insert(session_id);
        self.enqueue(packet);
        session_id
    }

    fn handle_pull_request(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        // Build PULL_RESPONSE with our entries newer than their max_version.
        let mut response_rows = Vec::new();
        let mut store = self.store.lock().unwrap();
        for req in list {
            let local_max = store.max_version(&req.service_id, &self.local_device_id);
            let data = if req.max_version > local_max {
                // Remote watermark ahead of ours: reset + send everything.
                store.bump_reset_count(&req.service_id, &self.local_device_id);
                store.all_entries(&req.service_id, &self.local_device_id)
            } else {
                store.entries_over_version(
                    &req.service_id,
                    &self.local_device_id,
                    req.max_version,
                )
            };
            response_rows.push(SyncData {
                service_id: req.service_id.clone(),
                device_id: self.local_device_id.clone(),
                max_version: local_max,
                seq_num: store.seq_num(&self.local_device_id),
                flag: data_flag::DEFAULT,
                kv_data: data,
                reset_count: store.reset_count(&req.service_id, &self.local_device_id),
                remote_device_id: peer_id.to_string(),
                remote_max_version: req.max_version,
            });
        }
        drop(store);
        self.enqueue(Packet::build(
            action_type::PULL_RESPONSE,
            session_id,
            0,
            0,
            response_rows,
        ));
    }

    /// Apply a remote SyncData row; returns merged (changed) entries.
    fn merge_sync_row(&self, peer_id: &str, row: &SyncData) -> Vec<KvData> {
        let mut store = self.store.lock().unwrap();
        let mut merged = Vec::new();
        // Reset-count divergence: drop all local rows for this (service, peer).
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
        // Watermark check: peer's view of our max version must match ours.
        let our_max = self
            .store
            .lock()
            .unwrap()
            .max_version(&row.service_id, peer_id);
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
                if let Some(l) = self.listener.lock().unwrap().as_ref() {
                    l.on_change(&row.service_id, peer_id, &merged);
                }
            }
        }
    }

    fn handle_pull_response(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        self.session_ids.lock().unwrap().remove(&session_id);
        for row in list {
            let merged = self.merge_sync_row(peer_id, row);
            if !merged.is_empty() {
                if let Some(l) = self.listener.lock().unwrap().as_ref() {
                    l.on_change(&row.service_id, peer_id, &merged);
                }
            }
        }
    }

    fn handle_push_response(&self, session_id: i64) {
        // Ack to a request we sent; just close out the session.
        self.session_ids.lock().unwrap().remove(&session_id);
    }

    fn handle_pull_by_keys_request(&self, peer_id: &str, session_id: i64, list: &[SyncData]) {
        // `SyncDataController.java:196-216`: filter requested keys from our
        // local store and emit `ActionType::PULL_RESPONSE (2)` with local metadata.
        let mut response_rows = Vec::new();
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        for req in list {
            let local_max = store.max_version(&req.service_id, &self.local_device_id);
            let wanted: HashSet<&str> =
                req.kv_data.iter().map(|k| k.key.as_str()).collect();
            let data = store
                .all_entries(&req.service_id, &self.local_device_id)
                .into_iter()
                .filter(|e| wanted.contains(e.key.as_str()))
                .collect();
            response_rows.push(SyncData {
                service_id: req.service_id.clone(),
                device_id: self.local_device_id.clone(),
                max_version: local_max,
                seq_num: store.seq_num(&self.local_device_id),
                flag: data_flag::DEFAULT,
                kv_data: data,
                reset_count: store.reset_count(&req.service_id, &self.local_device_id),
                remote_device_id: peer_id.to_string(),
                remote_max_version: req.max_version,
            });
        }
        drop(store);
        self.enqueue(Packet::build(
            action_type::PULL_RESPONSE,
            session_id,
            0,
            0,
            response_rows,
        ));
        debug!(peer_id, session_id, "handled pull_by_keys request");
    }

    /// Synchronous inbound entry used by the session dispatcher.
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
                self.session_ids.lock().unwrap().remove(&packet.session_id);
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
    /// `com.xiaomi.dist.data.communicate.lyrasdk.ContinuityConstant.SERVICE_NAME`.
    fn service_name(&self) -> &'static str {
        "DistDatabaseService"
    }

    fn service_mask(&self) -> u32 {
        service_mask::SHARED_CHANNEL
    }

    async fn on_start(&self) -> Result<()> {
        info!("DistDatabaseService (KV sync) started");
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        peer_id: &str,
        _transport: &dyn TransportConnection,
    ) -> Result<()> {
        debug!(peer_id, "Transport ready for KV sync channel");
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> Result<()> {
        let packet = Packet::decode(payload)?;
        debug!(
            peer_id,
            action = packet.action_type,
            rows = packet.sync_data.len(),
            "KV sync packet received"
        );
        self.dispatch(peer_id, packet)
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        debug!(peer_id, "KV sync peer connection closed");
    }

    async fn on_stop(&self) -> Result<()> {
        info!("DistDatabaseService (KV sync) stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_put_delete_and_over_version() {
        let mut store = KvStore::new();
        store.put("svc", "devL", "a", b"1".to_vec(), 5);
        store.put("svc", "devL", "b", b"2".to_vec(), 7);
        assert_eq!(store.max_version("svc", "devL"), 7);
        let over = store.entries_over_version("svc", "devL", 5);
        assert_eq!(over.len(), 1);
        assert_eq!(over[0].key, "b");

        store.delete("svc", "devL", "a", 8);
        assert!(store.get("svc", "devL", "a").is_none());
        // Tombstone still advances watermark.
        assert_eq!(store.max_version("svc", "devL"), 8);
    }

    #[test]
    fn store_last_write_wins() {
        let mut store = KvStore::new();
        store.put("svc", "devL", "k", b"new".to_vec(), 10);
        // Older write loses.
        let applied = store.apply_entry(
            "svc",
            "devL",
            KvData {
                key: "k".into(),
                value: b"old".to_vec(),
                write_version: 3,
                flag: data_flag::UPDATE,
            },
        );
        assert!(!applied);
        assert_eq!(store.get("svc", "devL", "k").unwrap().value, b"new".to_vec());
    }

    #[tokio::test]
    async fn pull_request_yields_incremental_response() {
        let svc = KvSyncService::new("local-1");
        let store_handle = svc.store();
        {
            let mut store = store_handle.lock().unwrap();
            store.put("clip", "local-1", "x", b"1".to_vec(), 10);
            store.put("clip", "local-1", "y", b"2".to_vec(), 20);
        }
        let req = Packet::build(
            action_type::PULL_REQUEST,
            55,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                device_id: "peer-2".into(),
                max_version: 15, // peer only knows up to v15
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &req.encode_to_vec())
            .await
            .unwrap();

        let frames = svc.drain_outbound();
        assert_eq!(frames.len(), 1);
        let resp = Packet::decode(&frames[0]).unwrap();
        assert_eq!(resp.action_type, action_type::PULL_RESPONSE);
        assert_eq!(resp.session_id, 55);
        let row = &resp.sync_data[0];
        assert_eq!(row.kv_data.len(), 1);
        assert_eq!(row.kv_data[0].key, "y");
        assert_eq!(row.kv_data[0].write_version, 20);
    }

    #[tokio::test]
    async fn pull_request_remote_ahead_sends_all() {
        let svc = KvSyncService::new("local-1");
        svc.store()
            .lock()
            .unwrap()
            .put("clip", "local-1", "x", b"1".to_vec(), 10);
        let req = Packet::build(
            action_type::PULL_REQUEST,
            56,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                max_version: 999, // remote claims newer watermark
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &req.encode_to_vec())
            .await
            .unwrap();
        let resp = Packet::decode(&svc.drain_outbound()[0]).unwrap();
        assert_eq!(resp.sync_data[0].kv_data.len(), 1); // full snapshot
    }

    #[tokio::test]
    async fn push_request_applies_and_notifies() {
        struct Rec(Mutex<Vec<String>>);
        impl KvChangeListener for Rec {
            fn on_change(&self, _s: &str, _d: &str, merged: &[KvData]) {
                self.0
                    .lock()
                    .unwrap()
                    .extend(merged.iter().map(|k| k.key.clone()));
            }
        }
        let svc = KvSyncService::new("local-1");
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        svc.set_listener(rec.clone());

        let req = Packet::build(
            action_type::PUSH_REQUEST,
            60,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                device_id: "peer-2".into(),
                remote_max_version: 0, // our watermark for peer-2 rows is 0
                kv_data: vec![
                    KvData {
                        key: "a".into(),
                        value: b"va".to_vec(),
                        write_version: 5,
                        flag: data_flag::UPDATE,
                    },
                    KvData {
                        key: "b".into(),
                        value: vec![],
                        write_version: 6,
                        flag: data_flag::REMOVE,
                    },
                ],
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &req.encode_to_vec())
            .await
            .unwrap();
        let store_handle = svc.store();
        let store = store_handle.lock().unwrap();
        assert_eq!(store.get("clip", "peer-2", "a").unwrap().value, b"va".to_vec());
        drop(store);
        assert_eq!(rec.0.lock().unwrap().as_slice(), ["a", "b"]);
    }

    #[tokio::test]
    async fn push_request_watermark_mismatch_triggers_pull() {
        let svc = KvSyncService::new("local-1");
        svc.store()
            .lock()
            .unwrap()
            .put("clip", "peer-2", "a", b"va".to_vec(), 9);
        let req = Packet::build(
            action_type::PUSH_REQUEST,
            61,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                remote_max_version: 3, // stale view of our watermark (9)
                kv_data: vec![],
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &req.encode_to_vec())
            .await
            .unwrap();
        let frames = svc.drain_outbound();
        let pull = Packet::decode(&frames[0]).unwrap();
        assert_eq!(pull.action_type, action_type::PULL_REQUEST);
        assert_eq!(pull.sync_data[0].service_id, "clip");
    }

    #[tokio::test]
    async fn pull_response_merges_and_closes_session() {
        let svc = KvSyncService::new("local-1");
        let session = svc.request_pull("clip", "peer-2");
        assert!(!svc.drain_outbound().is_empty());

        let resp = Packet::build(
            action_type::PULL_RESPONSE,
            session,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                seq_num: 4,
                kv_data: vec![KvData {
                    key: "k".into(),
                    value: b"from-peer".to_vec(),
                    write_version: 100,
                    flag: data_flag::UPDATE,
                }],
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &resp.encode_to_vec())
            .await
            .unwrap();
        let store_handle = svc.store();
        let store = store_handle.lock().unwrap();
        assert_eq!(
            store.get("clip", "peer-2", "k").unwrap().value,
            b"from-peer".to_vec()
        );
        assert_eq!(store.seq_num("peer-2"), 4);
    }

    #[tokio::test]
    async fn pull_by_keys_filters_requested_keys() {
        let svc = KvSyncService::new("local-1");
        let store_handle = svc.store();
        {
            let mut store = store_handle.lock().unwrap();
            store.put("clip", "local-1", "want", b"yes".to_vec(), 1);
            store.put("clip", "local-1", "other", b"no".to_vec(), 2);
        }
        let req = Packet::build(
            action_type::PULL_BY_KEYS_REQUEST,
            70,
            0,
            0,
            vec![SyncData {
                service_id: "clip".into(),
                kv_data: vec![KvData {
                    key: "want".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        );
        svc.on_payload_received("peer-2", &req.encode_to_vec())
            .await
            .unwrap();
        let resp = Packet::decode(&svc.drain_outbound()[0]).unwrap();
        assert_eq!(resp.action_type, action_type::PULL_RESPONSE);
        assert_eq!(resp.sync_data[0].device_id, "local-1");
        assert_eq!(resp.sync_data[0].kv_data.len(), 1);
        assert_eq!(resp.sync_data[0].kv_data[0].key, "want");
    }
}
