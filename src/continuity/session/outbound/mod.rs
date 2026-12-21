//! 同账号小米实时出站会话管理器。
//!
//! 发现同账号小米手机和平板，为每台设备保持经过认证的 KCP/MessageCenter
//! 会话，并通过 `universalClipboard` 逻辑通道发布剪贴板更新。`probe_main`
//! 另外提供单次 AccountPair/DeviceAuth 协议验证。诊断不得输出账号或设备标识、
//! 地址、证书、密钥、原始报文、设备名或剪贴板正文。

use crate::continuity::session::bindings::*;
use crate::continuity::session::service_events::{
    XiaomiServiceCommand, XiaomiServiceCommandBus,
    XiaomiServiceConnectionGuard, XiaomiServiceConnectionTracker
};
use crate::{
    continuity::{
        auth::{
            adv_key_store::AdvKeyStore,
            chain::{
                SameAccountClientHandshake, SameAccountClientPhase, SameAccountServerHandshake,
            },
            d2d_cipher::DirectionalD2dKeys,
            d2d_store::D2dKeyStore,
            key_agree::{HandshakeFrame, HandshakeMessageType},
            peer_store::TrustedPeerStore,
            trusted_auth::TrustedPeerCredential,
        },
        channel_rpc::{
            ChannelRpcClient,
            ChannelRpcServer,
            ClipboardTopicAction,
        },
        discovery::{lan_ip as lan_address, mdns as discovery},
        identity::{
            bootstrap::BootstrapPaths,
            cert_enrol::DeviceIdentity,
            profile::LinuxDeviceProfile,
            x509::VerifiedXiaomiPeer,
        },
        wire::{
            kcp::XiaomiKcpSession,
            logical_channel::{
                decode_connected_payload, decode_connected_payload_v2,
                decode_connected_raw_payload_v2, decode_protocol_logical_frame,
                decode_typed_module_payload, encode_connected_module_payload_v2,
                encode_protocol_miconnect_frame, encode_typed_module_payload, PayloadModule,
            },
            netbus_frame::{
                auth_handshake_inner_frame, build_miconnect_logical_frame,
                build_miconnect_physical_disconnect_response,
                build_miconnect_physical_keep_alive_request,
                build_miconnect_physical_keep_alive_response, build_miconnect_physical_sync_request,
                decode_logi_conn_inner_frame, decode_miconnect_frame, decode_phys_reuse_payload,
                decode_phys_reuse_payload_v2, decode_sync_info_embedded_frame,
                disconnect_inner_frame, encode_logi_conn_inner_frame, logi_conn_inner_frame,
                phys_conn_frame, request_inner_frame,
                response_inner_frame, sync_info_inner_frame, AuthHandshakeFrame,
                DeviceInfo, LogiConnDisconnectFrame, LogiConnFrame, LogiConnInnerType,
                LogiConnRequestFrame, LogiConnResponseFrame,
                LogiConnSyncInfoFrame, NetworkInfo, OptionalBool,
                PhysConnExtOptions, PhysConnFrameType, PhysConnKeepAliveRequestFrame,
                PhysConnSyncDeviceInfoRequestFrame, UidFeatureInfo, WifiCapabilites,
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL, TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
            },
            sync_frame::{
                build_adv_key_reply, build_adv_key_sync, build_device_info_reply,
                build_device_info_sync, build_device_offline_notify,
                parse_adv_key_exchange, parse_device_info_exchange, AdvKeyExchange, DeviceInfoExchange,
                TrustedDeviceInfoFrame, ADV_KEY_LEN,
            },
            trans_packet::{decode_trans_packet, encode_trans_packet},
        },
    },
    continuity::sdk::{config::EngineConfig, host_adapter::PublishedDeviceInfo},
};
use anyhow::{bail, Context};
use prost::Message;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    fs::OpenOptions,
    io::{Cursor, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(super) const WIFI_LAN1_MEDIUM_TYPE: u32 = 0x100;
pub(super) const WIFI_LAN_MEDIUM_GROUP: u32 = 0x80;
pub(super) const MESSAGE_CENTER_SYNC_SERVICE: &str = "00150323";
pub(super) const SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
pub(super) const LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;
pub(super) const ADV_KEY_REPLY_GRACE: Duration = Duration::from_secs(2);
pub(super) const REALTIME_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
pub(super) const REALTIME_IDLE_TIMEOUT: Duration = Duration::from_secs(8);
pub(super) const REALTIME_DISCOVERY_INTERVAL: Duration = Duration::from_secs(2);
pub(super) const REALTIME_RETRY_INTERVAL: Duration = Duration::from_secs(3);
pub(super) const REALTIME_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_BUFFERED_REMOTE_CLIPBOARDS: usize = 64;
pub(super) const UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str = "pcmanager:universalClipboard";
pub(super) const MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE: &str = "com.milink.service:universalClipboard";
static REALTIME_CAPTURE_SESSION_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static REALTIME_CAPTURE_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

mod clipboard_routes;
mod client_state;
mod endpoint;
mod helpers;
mod manager;
mod message_center_route;
mod peer_routes;
mod protocol;
mod types;

#[cfg(test)]
mod tests;


use endpoint::*;
use helpers::*;
pub use manager::spawn_realtime_outbound_manager;
use protocol::*;
use types::*;
