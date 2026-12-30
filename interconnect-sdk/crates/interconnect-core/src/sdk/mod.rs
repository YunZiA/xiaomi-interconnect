//! 供宿主与会话管理层使用的 SDK 契约。

pub mod config;
pub mod host_adapter {
    pub use crate::host_api::*;
}
pub use crate::domain::{hardware::HardwareDescriptor, service::BusinessServiceInfo, peer::{PeerIdentity, ShortDeviceId}};
pub use crate::domain::discovery::{DiscoveredDevice, DiscoveryProtocol, TrustState, ConnectionState as DiscoveryConnectionState};
pub use crate::discovery::mdns::ContinuityDiscovery;
pub mod identity_provider;
pub use crate::service_contract::{context, registry};
pub use crate::service_contract::inline::{
    InlineBusinessHandler, InlineBusinessRegistry, InlineRouteContext, InlineTrustPolicy,
};
mod engine;
mod connection;
pub use connection::{ConnectionTask, ConnectionId, ConnectionFailure, ConnectionSnapshot, ConnectionTaskState};
pub use connection::ConnectionTaskState as ConnectionState;
use crate::errors as error;
pub use error::{SdkError, SdkErrorCode, SdkResult};
use crate::events;
mod routing;
pub use routing::EngineRoutes;
pub use engine::{DriverSet, EngineSnapshot, EngineState, InterconnectEngine};
pub use events::{EngineEvent, MessageCenterPeer, PeerMetadata, PeerMetadataSnapshot};
pub use config::{EngineConfig, NetworkConfig};
pub use context::*;
/// 主题消息中心（MessageCenter）路由、序列与处理器契约。
pub mod topic {
    pub use crate::message_center::*;
}
pub use topic::{TopicContext, TopicEnvelope, TopicHandler, TopicKey, TopicRegistry, TopicRouteContext, TopicSequencer};
pub use crate::domain::topic::TopicAudience;
pub use registry::{AdvExtensionRecord, ChannelProfile, LanFallbackProbeStatus, MediumPolicy, RpcChannel, RpcChannelHandler, RpcWorkerPoll, ServiceRegistry, ServiceSpec, TrustPolicy, ServiceChannelKind, StreamChannelHandler, WlanChannelProfile};
pub use crate::channel_rpc::{
    ChannelStreamLiveness, EncryptedChannelStream, OutboundStreamControlAction,
};
pub use crate::driver_api::wifi_p2p::{
    AdapterCompatibilityRecord, AdapterVerificationLevel, CapabilityState, ConnectivityState,
    NetworkAdvancedSettings, NetworkAnomaly, P2pAction, PrimaryNetworkSnapshot, RouteInfo,
    WifiBand, WifiBusType, WifiConcurrencyCapabilities, WifiDirectMode, WifiVendor,
};
pub use crate::transport::p2p::{
    ChannelConcurrency, ChannelPlanRejectReason, ConnectionPath, EffectiveCompatibilityPolicy,
    InboundProtocolVerdict, NetworkProtectionGuard, OutboundRouteContext, P2pPolicy, P2pPreference,
    ProtectionVerdict, SharedPeerLinkGuard, TransferRateCoordinator, WifiChannelPlan,
    ROLE_PAIR_GC_GO, ROLE_PAIR_STA_SOFT_AP,
    WifiCompatibilityRule,
};
pub use crate::netbus::session_registry::RoutePolicy;
pub use crate::domain::failure::ChannelStreamCancelled;

/// BLE 广播编解码、GATT 客户端与角色会话管理原语。
pub mod ble {
    pub use super::engine::ble_extensions::{BleDriverFactory, BleObservation, BleAdvertisementPublisher, BlePeripheralFactory};
    pub use crate::session::ble_central::{connect_authenticated_ble, AuthenticatedBle};
    pub use crate::ble_proto::{
        build_fcc0_service_data, decode_ble_data_formatter, decode_fdaa_payload,
        encode_ble_data_formatter, encode_fdaa_payload, is_gatt_peer_disconnected,
        retry_gatt_transport_error, GattClient, GattFrameReassembler, GattPeerDisconnected,
        XiaomiAdvPayloadBuilder, XiaomiBleAdvertisement,
        continuity_gatt_services, continuity_gatt_notifications,
        BleSessionManager, InteractiveGattGuard,
        BleRoles, RoleResources,
    };
    pub use crate::gatt_wire::ingress::InboundGattPacket;
}

/// 现有协议调用方的线路原语。业务 Handler 收口后逐步缩小暴露范围。
pub mod protocol {
    pub mod session {
        pub use crate::session::*;
    }
    pub use crate::discovery::{lan_ip, mdns, endpoint_cache};
    pub use crate::transport::local_medium;
    pub mod channel_rpc {
        pub use crate::channel_rpc::*;
    }
    /// Wi-Fi Direct 介质能力及专用业务通道。
    pub mod p2p {
        pub use crate::session::p2p::*;
        pub use crate::transport::p2p::*;
    }
    pub use crate::netbus::{options, peer, session_registry, routes};
    pub use crate::session::ble_business as ble_session;
    pub use crate::networking::{property, registry, PropertyValue};
    pub use crate::wire::{adv_crypto, kcp, netbus_frame, trans_packet, sync_frame, logical_channel};
    pub mod auth {
        pub use crate::auth::*;
    }
    pub mod identity {
        pub use crate::identity::*;
    }
    pub mod device_type {
        pub use crate::device_type::*;
    }
}

/// 与宿主共用的基础设施，不包含应用路径或凭据策略。
pub mod util {
    pub use crate::util::{async_rt, atomic_file, clock, framed_io, lock_policy};
    #[cfg(feature = "account-enrol")]
    pub use crate::util::tls;
}
