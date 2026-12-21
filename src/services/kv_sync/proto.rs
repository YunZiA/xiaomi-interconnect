//! 分布式 KV 同步线缆协议（对应 `com.xiaomi.dist.data.proto.DistServiceMetaData`）。
//!
//! 顶层 [`Packet`] 封装一组 [`SyncData`] 元数据行，每行携带若干 [`KvData`] 条目，
//! 由 `SyncDataController` / `DistServiceMetaDataProto` 用于增量 pull/push 同步。

use anyhow::{Context, Result};
use prost::Message;

/// `DistServiceMetaDataProto.convert` 写入的协议版本号（对应 `com.xiaomi.dist.data.BuildConfig.VERSION_CODE`）。
pub const DIST_DATA_VERSION: i32 = 1001003001;

/// `DistServiceMetaData.ActionType` 动作类型常量。
pub mod action_type {
    pub const PULL_REQUEST: i32 = 1;
    pub const PULL_RESPONSE: i32 = 2;
    pub const PUSH_REQUEST: i32 = 3;
    pub const PUSH_RESPONSE: i32 = 4;
    pub const PULL_BY_KEYS_REQUEST: i32 = 5;
    pub const PULL_BY_KEYS_RESPONSE: i32 = 6;
}

/// `DistServiceMetaData.DataFlag` 条目标记常量。
pub mod data_flag {
    /// 常规数据值。
    pub const DEFAULT: i32 = 0;
    /// 墓碑标记：写入端已删除该键。
    pub const REMOVE: i32 = 1;
    /// 新增或更新的数据值。
    pub const UPDATE: i32 = 2;
}

/// 单条带写入版本号的键值记录（对应 `DistServiceMetaData.KvData`）。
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

/// 按服务维度组织的同步元数据与条目集合（对应 `DistServiceMetaData.SyncData`）。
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
    /// 水位线：写入端已知*对端*持有的最大版本号。
    #[prost(int64, tag = "9")]
    pub remote_max_version: i64,
}

/// 顶层同步帧（对应 `DistServiceMetaData.Packet`）。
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
    /// 发送端当前在线的 `netbus_medium` 介质位掩码。
    #[prost(int32, tag = "5")]
    pub medium_types: i32,
    #[prost(int64, tag = "6")]
    pub version_sum: i64,
}

impl Packet {
    /// 构造同步报文（对应 `DistServiceMetaDataProto.convert`）。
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

