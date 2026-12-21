//! Distributed KV sync wire protocol (`com.xiaomi.dist.data.proto.DistServiceMetaData`).
//!
//! A [`Packet`] wraps a list of [`SyncData`] metadata rows; each row carries
//! a list of [`KvData`] entries. Used by `SyncDataController` /
//! `DistServiceMetaDataProto` for incremental pull/push synchronization.

use anyhow::{Context, Result};
use prost::Message;

/// `Packet.version` written by `DistServiceMetaDataProto.convert`
/// (`com.xiaomi.dist.data.BuildConfig.VERSION_CODE`).
pub const DIST_DATA_VERSION: i32 = 1001003001;

/// `DistServiceMetaData.ActionType` values.
pub mod action_type {
    pub const PULL_REQUEST: i32 = 1;
    pub const PULL_RESPONSE: i32 = 2;
    pub const PUSH_REQUEST: i32 = 3;
    pub const PUSH_RESPONSE: i32 = 4;
    pub const PULL_BY_KEYS_REQUEST: i32 = 5;
    pub const PULL_BY_KEYS_RESPONSE: i32 = 6;
}

/// `DistServiceMetaData.DataFlag` values.
pub mod data_flag {
    /// Normal value.
    pub const DEFAULT: i32 = 0;
    /// Tombstone — key was removed on the writer side.
    pub const REMOVE: i32 = 1;
    /// New/updated value.
    pub const UPDATE: i32 = 2;
}

/// `DistServiceMetaData.KvData` — single key/value row with write version.
#[derive(Clone, PartialEq, Message)]
pub struct KvData {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
    #[prost(int64, tag = "3")]
    pub write_version: i64,
    #[prost(int32, tag = "4")]
    pub flag: i32,
}

/// `DistServiceMetaData.SyncData` — per-service sync metadata + entries.
#[derive(Clone, PartialEq, Message)]
pub struct SyncData {
    #[prost(string, tag = "1")]
    pub service_id: String,
    #[prost(string, tag = "2")]
    pub device_id: String,
    #[prost(int64, tag = "3")]
    pub max_version: i64,
    #[prost(int32, tag = "4")]
    pub seq_num: i32,
    #[prost(int32, tag = "5")]
    pub flag: i32,
    #[prost(message, repeated, tag = "6")]
    pub kv_data: Vec<KvData>,
    #[prost(int32, tag = "7")]
    pub reset_count: i32,
    #[prost(string, tag = "8")]
    pub remote_device_id: String,
    /// Watermark: max version the writer knows the *remote* side holds.
    #[prost(int64, tag = "9")]
    pub remote_max_version: i64,
}

/// `DistServiceMetaData.Packet` — top-level sync frame.
#[derive(Clone, PartialEq, Message)]
pub struct Packet {
    #[prost(int32, tag = "1")]
    pub version: i32,
    #[prost(int64, tag = "2")]
    pub session_id: i64,
    #[prost(int32, tag = "3")]
    pub action_type: i32,
    #[prost(message, repeated, tag = "4")]
    pub sync_data: Vec<SyncData>,
    /// Bitmask of `netbus_medium` types the sender is online on.
    #[prost(int32, tag = "5")]
    pub medium_types: i32,
    #[prost(int64, tag = "6")]
    pub version_sum: i64,
}

impl Packet {
    /// Build a packet mirroring `DistServiceMetaDataProto.convert`.
    pub fn build(
        action_type: i32,
        session_id: i64,
        medium_types: i32,
        version_sum: i64,
        sync_data: Vec<SyncData>,
    ) -> Self {
        Self {
            version: DIST_DATA_VERSION,
            session_id,
            action_type,
            sync_data,
            medium_types,
            version_sum,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        <Self as Message>::encode_to_vec(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        <Self as Message>::decode(bytes)
            .context("failed to decode DistServiceMetaData.Packet")
    }
}

