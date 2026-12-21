//! Xiaomi IDM (Intelligent Device Management) API layer.
//!
//! Mirrors `com.xiaomi.idm.*` from `com.xiaomi.mi_connect_service`:
//! - `proto`: prost models aligned with `idm/api/proto/IDMServiceProto.java`.
//! - `response_code`: the full `constant/ResponseCode$*` result-code tables.
//! - `EventBus`: clientId-keyed event routing plus `IDMBlock` fragment reassembly.

pub mod coap;
pub mod proto;
pub mod rmi;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// `com.xiaomi.idm.constant.AppRpcChannel` — RPC transport selection.
pub mod app_rpc_channel {
    pub const RPC_CHANNEL_TYPE_NONE: i32 = 0;
    pub const RPC_CHANNEL_TYPE_TCP: i32 = 1;
    pub const RPC_CHANNEL_TYPE_MPP: i32 = 2;
    pub const RPC_CHANNEL_TYPE_COAP: i32 = 3;
}

/// `com.xiaomi.idm.constant.AppCommDataType` — negotiated comm channel shape.
pub mod app_comm_data_type {
    pub const MC_COMM_DATA_NONE: i32 = 0;
    pub const MC_COMM_DATA_BULK_BYTES: i32 = 1;
    pub const MC_COMM_DATA_STREAM: i32 = 2;
    pub const MC_COMM_DATA_BYTES: i32 = 4;
    pub const MC_COMM_DATA_DEFAULT: i32 = MC_COMM_DATA_BYTES;
}

/// `com.xiaomi.idm.constant.ConnectModel` — how the link is established.
pub mod connect_model {
    pub const AUTO: i32 = 0;
    pub const SUPPORT_PAIR: i32 = 1;
    pub const FULL: i32 = 2;
}

/// `com.xiaomi.idm.constant.AppConnLevel` — connection level request.
pub mod app_conn_level {
    pub const CONN_LEVEL_AUTO: i32 = 0;
    pub const CONN_LEVEL_BASIC: i32 = 1;
    pub const CONN_LEVEL_ADVANCED: i32 = 2;
    pub const CONN_LEVEL_ADVANCED_DIRECT: i32 = 3;
}

/// `com.xiaomi.idm.constant.ResponseCode$*` result-code tables.
///
/// Each Java inner enum stores `(code, msg)`; we keep the numeric table and a
/// `code_to_str` mapper for logging, plus the catch-all `*_UNKNOWN` value.
pub mod response_code {
    /// `ResponseCode$AccountChangedCode`.
    pub mod account_changed {
        pub const ACCOUNT_CHANGED_LOGIN: i32 = 0;
        pub const ACCOUNT_CHANGED_LOGOUT: i32 = 1;
        pub const ACCOUNT_CHANGED_ACCOUNT_CHANGED: i32 = 2;
        pub const ACCOUNT_CHANGED_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$AccountType`.
    pub mod account_type {
        pub const ACCOUNT_TYPE_UNKNOWN: i32 = 0;
        pub const ACCOUNT_TYPE_NONE: i32 = 1;
        pub const ACCOUNT_TYPE_ACCOUNT: i32 = 2;
        pub const ACCOUNT_TYPE_OFFLINE_ACCOUNT: i32 = 3;
    }

    /// `ResponseCode$AdvertisingCode`.
    pub mod advertising {
        pub const START_ADVERTISING_SUCCESS: i32 = 3;
        pub const STOP_ADVERTISING_SUCCESS: i32 = 4;
        pub const ADV_ADVERTISING_CHECK_SUCCESS: i32 = 1;
        pub const UPDATE_ADVERTISING_SUCCESS: i32 = 20;
        pub const ALREADY_ADVERTISING: i32 = -5;
        pub const START_ADVERTISING_ERROR: i32 = -7;
        pub const STOP_ADVERTISING_ERROR: i32 = -8;
        pub const NOT_IN_ADVERTISING: i32 = -12;
        pub const REGISTER_SERVICE_FAILED: i32 = -69;
        pub const UPDATE_SERVICE_PARAM_ILLEGAL: i32 = -157;
        pub const UPDATE_SERVICE_UNNECESSARY: i32 = -158;
        pub const UPDATE_SERVICE_OPERATION_DENIED: i32 = -159;
        pub const ADVERTISING_PERMISSION_DENIED: i32 = -9000;
        pub const ADV_ERR_REPEATED_REQUEST: i32 = -9001;
        pub const ADV_ERR_PERSISTENT_SERVICE_ALREADY_BOUND: i32 = -9002;
        pub const ADV_ERR_PERSISTENT_SERVICE_CLIENT_ID: i32 = -9003;
        pub const ADV_ERR_SERVICE_NOT_AVAILABLE: i32 = -9004;
        pub const ADV_ERR_SERVICE_ID_REPEATED: i32 = -9005;
        pub const ADV_ERR_SERVICE_INSTANCE_REPEATED: i32 = -9006;
        pub const ADV_ERR_SERVICE_ID_EMPTY: i32 = -9007;
        pub const ADV_ERR_SERVICE_NOT_REGISTERED: i32 = -9008;
        pub const ADV_ERR_NOT_SUPPORT_OFFLINE_ACCOUNT: i32 = -9009;
        pub const ADV_ERR_NOT_SUPPORT_UPDATE_SERVICE: i32 = -9010;
        pub const ERROR_CODE_START_DISC_NOT_SUPPORTED: i32 = -26;
        pub const ERROR_CODE_COMMTYPE_NOT_SUPPORTED: i32 = -27;
        pub const ADV_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$ConnectCode`.
    pub mod connect {
        pub const CONN_STAT_CONNECTED: i32 = 0;
        pub const CONN_STAT_TO_BE_CONFIRM: i32 = 13;
        pub const CONN_STAT_LOCAL_REJECTED: i32 = 7;
        pub const CONN_STAT_DISCONNECT: i32 = 8;
        pub const CONN_STAT_INVITED: i32 = 14;
        pub const CONN_STAT_PHYSICAL_LINK_CONNECTED: i32 = 15;
        pub const INVITE_CONNECTION_SUCCESS: i32 = 16;
        pub const CONN_STAT_WLAN_SERVER_STARTED: i32 = 18;
        pub const CONN_STAT_WLAN_SERVER_STOPPED: i32 = 19;
        pub const CONN_STAT_CONNECTION_RESOURCES_RELEASED: i32 = 23;
        pub const CONN_STAT_SERVICE_RPC_CHANNEL_UP: i32 = 25;
        pub const CONN_STAT_ERR_SERVICE_RPC_CHANNEL_DOWN: i32 = 26;
        pub const CONN_STAT_GENERAL_ERROR: i32 = -1;
        pub const CONN_STAT_ERR_ILLEGAL_PARAMETER: i32 = -2;
        pub const CONN_STAT_ERR_SERVICE_NOT_FOUND: i32 = -14;
        pub const SERVICE_INCOMPATIBLE: i32 = -16;
        pub const SERVER_OCCUPIED: i32 = -17;
        pub const SERVER_NOT_EXIST: i32 = -19;
        pub const CONN_STAT_REMOTE_REJECTED: i32 = -20;
        pub const COMMUNICATION_ERROR: i32 = -21;
        pub const REMOTE_CLIENT_NOT_EXIST: i32 = -22;
        pub const ERROR_CODE_COMMTYPE_NOT_SUPPORTED: i32 = -27;
        pub const PHYSICAL_LINK_ERROR: i32 = -129;
        pub const SA_NOT_VERIFIED: i32 = -126;
        pub const SA_VERIFIED_UNKNOWN: i32 = -127;
        /// `Constant.ERR_CODE_DEFAULT` = -128.
        pub const SA_VERIFIED_FAILED: i32 = -128;
        pub const CONN_STAT_ENDPOINT_NOT_PAIRED: i32 = -131;
        pub const CONN_STAT_WLAN_SERVER_CREATE_ERROR: i32 = -132;
        pub const CONN_STAT_ERR_WLAN_CLIENT_DISCONNECTED: i32 = -133;
        pub const CONN_STAT_ERR_CONNECTION_BUSY: i32 = -141;
        pub const CONN_STAT_ERR_WLAN_CHANNEL_OCCUPIED: i32 = -143;
        pub const CONN_STAT_CONNECT_TYPE_NOT_SUPPORTED_BY_SERVER: i32 = -144;
        pub const CONN_STAT_ERR_REMOTE_DISCONNECT_PASSIVE: i32 = -145;
        pub const CONN_STAT_ERR_WLAN_WFD_NOT_SUPPORT: i32 = -146;
        pub const CONN_STAT_ERR_SAME_ACCOUNT_NOT_LOGGED: i32 = -148;
        pub const CONN_STAT_ERR_SAME_ACCOUNT_CONNECTION_FAILED: i32 = -149;
        pub const CONN_STAT_ERR_WLAN_CLIENT_CREATE_ERROR: i32 = -150;
        pub const CONN_STAT_ERR_NO_ADVANCED_WO_BASIC: i32 = -151;
        pub const CONN_STAT_ERR_DIFF_TYPE_ADVANCED_ALREADY_UP: i32 = -152;
        pub const CONN_STAT_ERR_WLAN_CHANNEL_NOT_SUPPORT: i32 = -153;
        pub const CONN_STAT_ERR_COMM_DATA_TYPE_NOT_SUPPORTED: i32 = -154;
        pub const CONN_STAT_ERR_WLAN_SSID_PWD_ERROR: i32 = -156;
        pub const CONN_STAT_TIMIE_OUT_ERROR: i32 = -163;
        pub const CONN_STAT_ERR_PERMISSION_DENIED: i32 = -9000;
        pub const CONN_STAT_ERR_NOT_SUPPORT_OFFLINE_ACCOUNT: i32 = -9009;
        /// `BleErrorCode.ERROR_CODE_BACKGROUND_SCANNER_NULL` = -5000.
        pub const CONN_STAT_ERR_LOCAL_ONLY_NOT_READY: i32 = -5000;
        pub const CONN_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$DiscoveryCode`.
    pub mod discovery {
        pub const START_DISCOVERY_SUCCESS: i32 = 1;
        pub const STOP_DISCOVERY_SUCCESS: i32 = 2;
        pub const DISC_CHECK_SUCCESS: i32 = 3;
        pub const DISCOVERY_END: i32 = 10;
        pub const ALREADY_DISCOVERY: i32 = -6;
        pub const START_DISCOVERY_ERROR: i32 = -9;
        pub const STOP_DISCOVERY_ERROR: i32 = -10;
        pub const NOT_IN_DISCOVERY: i32 = -13;
        pub const DISC_ERR_DISC_TYPE_NOT_SUPPORTED: i32 = -26;
        pub const DISCOVERY_INTERRUPTED: i32 = -139;
        pub const DISCOVERY_PERMISSION_DENIED: i32 = -9000;
        pub const DISCOVERY_PERMISSION_BLOCKED: i32 = -9001;
        pub const DISC_ERR_NOT_SUPPORT_OFFLINE_ACCOUNT: i32 = -9009;
        pub const DISC_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$EventCode`.
    pub mod event {
        pub const EVENT_SUCCESS: i32 = 0;
        pub const EVENT_REQUEST_SENT: i32 = 1;
        pub const EVENT_ERR_REQUEST_SENDING_FAILED: i32 = -1;
        pub const EVENT_ERR_NOT_SUBSCRIBED: i32 = -2;
        pub const EVENT_ERR_PARSE_RESPONSE_ERR: i32 = -3;
        pub const EVENT_ERR_PARSE_REQUEST_ERR: i32 = -4;
        pub const EVENT_ERR_PROTO_PARSE_ERR: i32 = -5;
        pub const EVENT_ERR_CANCELED: i32 = -6;
        pub const EVENT_ERR_LOCAL_MC_VERSION_TOO_LOW: i32 = -7;
        pub const EVENT_ERR_PEER_MC_VERSION_TOO_LOW: i32 = -8;
        pub const EVENT_ERR_EVENT_CALLBACK_NOT_SET_YET: i32 = -9;
        pub const EVENT_ERR_EVENT_NOT_ENABLED: i32 = -10;
        pub const EVENT_ERR_SERVER_NOT_REGISTERED: i32 = -11;
        pub const EVENT_ERR_NULL_CLIENT_ID: i32 = -12;
        pub const EVENT_ERR_NOTIFYEVENT_TIMEOUT: i32 = -13;
        pub const EVENT_ERR_CLASSTYPE_INVALID: i32 = -14;
        pub const EVENT_ERR_BT_INTERCEPTED: i32 = -19;
        pub const EVENT_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$InvitationCode`.
    pub mod invitation {
        pub const INVITE_CONNECTION_SUCCESS: i32 = 16;
        pub const ABORT_INVITATION_SUCCESS: i32 = 17;
        pub const ACCEPT_INVITATION_SUCCESS: i32 = 20;
        pub const DENY_INVITATION_SUCCESS: i32 = 21;
        pub const RECEIVE_INVITATION_SUCCESS: i32 = 22;
        pub const INV_CONNECTION_RESOURCES_RELEASED: i32 = 23;
        pub const WLAN_SERVER_STARTED: i32 = 18;
        pub const WLAN_SERVER_STOPPED: i32 = 19;
        pub const INVITE_ERR_WLAN_SERVER_CREATE_ERROR: i32 = -132;
        pub const INVITE_CONNECTION_ERROR: i32 = -134;
        pub const INVITE_CONNECTION_TIMEOUT: i32 = -135;
        pub const ABORT_INVITATION_ERROR: i32 = -136;
        pub const INVITE_BUSY: i32 = -137;
        pub const NOT_IN_INVITING: i32 = -138;
        pub const INV_ERR_WLAN_CHANNEL_OCCUPIED: i32 = -143;
        pub const INV_ERR_WLAN_WFD_NOT_SUPPORT: i32 = -146;
        pub const INVITE_ERR_WLAN_CHANNEL_NOT_SUPPORT: i32 = -153;
        pub const INV_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$MiConnectCode`.
    pub mod mi_connect {
        pub const MI_CONNECT_CONNECTED: i32 = 0;
        pub const MI_CONNECT_DISCONNECTED: i32 = 1;
        pub const MI_CONNECT_ERR_ON_BINDING_DIED: i32 = -9001;
        pub const MI_CONNECT_ERR_ON_NULL_BINDING: i32 = -9002;
        pub const MI_CONNECT_ERR_VERSION_TOO_LOW: i32 = -9003;
        pub const MI_CONNECT_ERR_NOT_FOUND: i32 = -9004;
        pub const MI_CONNECT_ERR_REMOTE_EXCEPTION: i32 = -9005;
        pub const MI_CONNECT_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$OobCode`.
    pub mod oob {
        pub const OOB_STAT_CREATE_OOB_SUCCESS: i32 = 0;
        pub const OOB_ERR_NOT_SUPPORT: i32 = -153;
        pub const OOB_ERR_SDK_TIMEOUT: i32 = -9000;
        pub const OOB_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$PropertyStatusCode`.
    pub mod property_status {
        pub const PROPERTY_STATUS_NOT_SET: i32 = 0;
        pub const PROPERTY_STATUS_SUCCESS: i32 = 1;
        pub const PROPERTY_STATUS_FAILED: i32 = -1;
        pub const PROPERTY_STATUS_FAILED_NO_ACCESS: i32 = -2;
        pub const PROPERTY_STATUS_SET_FAILED_PROPERTY_VALUE_PARSE_ERR: i32 = -3;
        pub const PROPERTY_STATUS_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$RequestCode`.
    pub mod request {
        pub const REQUEST_SUCCEED: i32 = 0;
        pub const READY_FOR_LOCAL_REQUEST: i32 = 1;
        pub const READY_FOR_RPC_REQUEST: i32 = 2;
        pub const ERR_REQUEST_NULL: i32 = -1;
        pub const ERR_REQUEST_PARSE: i32 = -2;
        pub const ERR_RESPONSE_NULL: i32 = -3;
        pub const ERR_RESPONSE_PARSE: i32 = -4;
        pub const ERR_INVALID_SERVICE_ID: i32 = -5;
        pub const ERR_SERVICE_NOT_FOUND: i32 = -6;
        pub const ERR_ACTION_NOT_FOUND: i32 = -7;
        pub const ERR_RESPONSE_PARSE_IN_ACTION: i32 = -8;
        pub const ERR_RMI_TIME_OUT: i32 = -9;
        pub const ERR_RMI_THREAD_INTERRUPTED: i32 = -10;
        pub const ERR_RMI_CANCELED: i32 = -11;
        pub const ERR_SERVICE_LOST: i32 = -12;
        pub const ERR_CLIENT_DESTROYED: i32 = -13;
        pub const ERR_REMOTE_UNREACHABLE: i32 = -14;
        pub const ERR_SERVICE_NOT_CONNECTED: i32 = -15;
        pub const ERR_SERVICE_DISCONNECTING: i32 = -16;
        pub const ERR_REQUEST_RPC: i32 = -17;
        pub const ERR_CLASSTYPE_INVALID: i32 = -18;
        pub const ERR_REQUEST_BT_INTERCEPTED: i32 = -19;
        pub const REQ_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$SendBlockCode`.
    pub mod send_block {
        pub const SEND_BLOCK_SUCCESS: i32 = 0;
        pub const SEND_BLOCK_ERR_GENERAL_ERROR: i32 = -1;
        pub const SEND_BLOCK_ERR_PARAM_ILLEGAL: i32 = -2;
        pub const SEND_BLOCK_ERR_TIMEOUT: i32 = -3;
        pub const SEND_BLOCK_ERR_UNSUPPORTED: i32 = -4;
        pub const SEND_BLOCK_ERR_MEM_EXCEED: i32 = -5;
        pub const SEND_BLOCK_ERR_UNREACHABLE: i32 = -14;
        pub const SEND_BLOCK_ERR_NOT_CONNECTED: i32 = -15;
        pub const SEND_BLOCK_ERR_REMOTE_UNSUPPORTED: i32 = -16;
        pub const SEND_BLOCK_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$SubsEventCode`.
    pub mod subs_event {
        pub const SUBS_EVENT_SUBSCRIBE_SUCCESS: i32 = 0;
        pub const SUBS_EVENT_UNSUBSCRIBE_SUCCESS: i32 = 1;
        pub const SUBS_EVENT_ERR_SERVICE_NOT_FOUND: i32 = -1;
        pub const SUBS_EVENT_ERR_NETWORK_UNREACHABLE: i32 = -2;
        pub const SUBS_EVENT_ERR_SERVICE_NOT_CONNECTED: i32 = -3;
        pub const SUBS_EVENT_ERR_EVENT_NOT_FOUND: i32 = -4;
        pub const SUBS_EVENT_ERR_CLIENT_NOT_SUBSCRIBED: i32 = -5;
        pub const SUBS_EVENT_ERR_LOCAL_SERVICE_NOT_AVAILABLE: i32 = -6;
        pub const SUBS_EVENT_ERR_CLIENT_NOT_REGISTERED: i32 = -15;
        pub const SUBS_EVENT_ERR_CONCURRENT_ERROR: i32 = -16;
        pub const SUBS_EVENT_ERR_OUT_OF_MEMORY: i32 = -17;
        pub const SUBS_EVENT_ERR_CLIENT_DESTROYED: i32 = -18;
        pub const SUBS_EVENT_ERR_REPEATED_REQUEST: i32 = -19;
        pub const SUBS_EVENT_ERR_CANCELED: i32 = -20;
        pub const SUBS_EVENT_ERR_SERVICE_LOST: i32 = -23;
        pub const SUBS_EVENT_ERR_PROTO_PARSE_ERR: i32 = -24;
        pub const SUBS_EVENT_ERR_FUTURE_EXCEPTION: i32 = -25;
        pub const SUBS_EVENT_ERR_TIMEOUT: i32 = -26;
        pub const SUBS_EVENT_ERR_CLIENT_NOT_CONNECTED: i32 = -27;
        pub const SUBS_EVENT_ERR_SERVICE_REJECTED: i32 = -28;
        pub const SUBS_EVENT_ERR_WRONG_TARGET: i32 = -29;
        pub const SUBS_EVENT_ERR_EVENT_PROTO_MISSING: i32 = -30;
        pub const SUBS_EVENT_UNKNOWN: i32 = -9999;
    }

    /// `ResponseCode$VerifyStatus`.
    pub mod verify_status {
        pub const NOT_VERIFIED: i32 = -1;
        pub const VERIFIED_UNKNOWN: i32 = 0;
        pub const VERIFIED_SUCCEED: i32 = 1;
        pub const VERIFIED_FAILED: i32 = 2;
        pub const VF_UNKNOWN: i32 = -9999;
    }
}

// ---------------------------------------------------------------------------
// EventBus — clientId-keyed event routing + IDMBlock reassembly
// ---------------------------------------------------------------------------

/// Handler invoked with a decoded [`proto::IdmEvent`] targeted at a clientId.
pub type EventHandler = Arc<dyn Fn(proto::IdmEvent) + Send + Sync>;

/// Per-client subscription key mirroring `clientId + serviceId` routing used by
/// `IIDMClient.onEvent` dispatch on Android.
type RouteKey = (String, String);

fn route_key(client_id: &str, service_id: &str) -> RouteKey {
    (client_id.to_string(), service_id.to_string())
}

/// Result of pushing one [`proto::IdmBlock`] fragment into [`EventBus::notify_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockAssembly {
    /// Fragment buffered; more fragments expected for this serial number.
    Pending,
    /// A fragment was delivered for a clientId that has no open sequence —
    /// passed straight through (native treats a lone block as complete).
    Complete(Vec<u8>),
    /// Fragment rejected (`data` exceeds the native RFCOMM max payload window).
    Rejected,
}

/// Upper bound for a single reassembled block (16 MiB), accommodating large
/// `SendBlockTask` / `RecvBlockTask` transfers (`RecvBlockTask.java:55-96`).
pub const BLOCK_MAX_REASSEMBLED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct OffsetBlockState {
    data: Vec<u8>,
    received: usize,
}

/// In-memory event subscription table and `IDMBlock` / `BlockFragment` reassembler.
///
/// Android routes events strictly by `clientId` (each `IDMClient` owns one); the
/// serviceId is kept in the key so two clients of the same service do not clash.
pub struct EventBus {
    handlers: Mutex<HashMap<RouteKey, EventHandler>>,
    /// (clientId, serviceId, sn) -> accumulated fragment bytes.
    pending_blocks: Mutex<HashMap<(String, String, i32), Vec<u8>>>,
    /// (hostId, blockId) -> offset-based `RecvBlockTask` buffer.
    offset_blocks: Mutex<HashMap<(String, i32), OffsetBlockState>>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            handlers: Mutex::new(HashMap::new()),
            pending_blocks: Mutex::new(HashMap::new()),
            offset_blocks: Mutex::new(HashMap::new()),
        }
    }

    /// `IIDMClient.subscribeEvent` equivalent — register the handler invoked by
    /// [`Self::notify_event`] for `(client_id, service_id)`. Replaces any prior
    /// handler for the same route (native `Repeated request` semantics).
    pub fn subscribe(&self, client_id: &str, service_id: &str, handler: EventHandler) {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(route_key(client_id, service_id), handler);
    }

    /// `IIDMClient.unsubscribeEvent` equivalent — drop the handler, if any.
    pub fn unsubscribe(&self, client_id: &str, service_id: &str) {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&route_key(client_id, service_id));
    }

    /// Route an inbound decoded event to its registered client handler.
    ///
    /// Returns `true` when a handler consumed the event; `false` mirrors
    /// `EVENT_ERR_NOT_SUBSCRIBED` when no route exists.
    pub fn notify_event(&self, event: proto::IdmEvent) -> bool {
        let handler = self
            .handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&route_key(&event.client_id, &event.service_id))
            .cloned();
        match handler {
            Some(handler) => {
                handler(event);
                true
            }
            None => {
                tracing::debug!(
                    service_id = %event.service_id,
                    eid = event.eid,
                    "IDM EventBus: no subscriber for event route"
                );
                false
            }
        }
    }

    /// Accumulate an `IDMBlock` fragment.
    ///
    /// Fragments of one logical block share `(clientId, serviceId, sn)`; the
    /// caller marks the last fragment via [`Self::finish_block`] once the native
    /// layer reports completion, or calls [`Self::notify_block`] with
    /// `is_last = true` to assemble-and-dispatch in one step.
    pub fn notify_block(&self, block: &proto::IdmBlock, is_last: bool) -> BlockAssembly {
        let key = (
            block.client_id.clone(),
            block.service_id.clone(),
            block.sn,
        );
        let mut pending = self.pending_blocks.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(key.clone()).or_default();
        if entry.len() + block.data.len() > BLOCK_MAX_REASSEMBLED_BYTES {
            pending.remove(&key);
            tracing::warn!(
                service_id = %block.service_id,
                sn = block.sn,
                "IDM block reassembly exceeded size bound; dropping"
            );
            return BlockAssembly::Rejected;
        }
        entry.extend_from_slice(&block.data);
        if is_last {
            let data = pending.remove(&key).unwrap_or_default();
            BlockAssembly::Complete(data)
        } else {
            BlockAssembly::Pending
        }
    }

    /// Force-complete an open sequence, returning the accumulated bytes.
    pub fn finish_block(&self, client_id: &str, service_id: &str, sn: i32) -> Option<Vec<u8>> {
        self.pending_blocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(client_id.to_string(), service_id.to_string(), sn))
    }

    /// Offset-based `IPCParam.BlockFragment` reassembly mirroring
    /// `RecvBlockTask.receive(offset, len, fragment)` (`RecvBlockTask.java:55-96`).
    pub fn notify_block_fragment(
        &self,
        host_id: &str,
        fragment: &proto::BlockFragment,
        payload: &[u8],
    ) -> BlockAssembly {
        if fragment.block_size <= 0
            || fragment.fragment_offset < 0
            || fragment.fragment_size < 0
            || payload.len() != fragment.fragment_size as usize
        {
            return BlockAssembly::Rejected;
        }
        let total_size = fragment.block_size as usize;
        let offset = fragment.fragment_offset as usize;
        let len = fragment.fragment_size as usize;
        if total_size > BLOCK_MAX_REASSEMBLED_BYTES || offset + len > total_size {
            self.offset_blocks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(host_id.to_string(), fragment.block_id));
            return BlockAssembly::Rejected;
        }
        let key = (host_id.to_string(), fragment.block_id);
        let mut blocks = self.offset_blocks.lock().unwrap_or_else(|e| e.into_inner());
        let state = blocks.entry(key.clone()).or_insert_with(|| OffsetBlockState {
            data: vec![0u8; total_size],
            received: 0,
        });
        if state.data.len() != total_size || state.received + len > total_size {
            blocks.remove(&key);
            return BlockAssembly::Rejected;
        }
        state.data[offset..offset + len].copy_from_slice(payload);
        state.received += len;
        if state.received == total_size {
            let done = blocks.remove(&key).unwrap();
            BlockAssembly::Complete(done.data)
        } else {
            BlockAssembly::Pending
        }
    }

    /// Number of currently registered routes (diagnostics / tests).
    pub fn subscriber_count(&self) -> usize {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn event_bus_routes_by_client_and_service() {
        let bus = EventBus::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        bus.subscribe("c1", "s1", Arc::new(move |ev| {
            assert_eq!(ev.eid, 7);
            hits2.fetch_add(1, Ordering::SeqCst);
        }));

        let event = proto::IdmEvent {
            service_id: "s1".into(),
            client_id: "c1".into(),
            eid: 7,
            ..Default::default()
        };
        assert!(bus.notify_event(event));

        // Unrouted event is reported as not-subscribed.
        let stray = proto::IdmEvent {
            service_id: "s1".into(),
            client_id: "nobody".into(),
            ..Default::default()
        };
        assert!(!bus.notify_event(stray));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        bus.unsubscribe("c1", "s1");
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn block_reassembly_concatenates_fragments() {
        let bus = EventBus::new();
        let mk = |data: &[u8]| proto::IdmBlock {
            client_id: "c".into(),
            service_id: "s".into(),
            sn: 9,
            data: data.to_vec(),
        };
        assert_eq!(
            bus.notify_block(&mk(&[1, 2]), false),
            BlockAssembly::Pending
        );
        assert_eq!(
            bus.notify_block(&mk(&[3, 4, 5]), true),
            BlockAssembly::Complete(vec![1, 2, 3, 4, 5])
        );
        // Sequence finished: state must be cleared.
        assert!(bus.finish_block("c", "s", 9).is_none());
    }

    #[test]
    fn offset_block_fragment_reassembles_out_of_order_chunks() {
        let bus = EventBus::new();
        let f2 = proto::BlockFragment {
            block_id: 7,
            block_size: 5,
            fragment_offset: 2,
            fragment_size: 3,
        };
        let f1 = proto::BlockFragment {
            block_id: 7,
            block_size: 5,
            fragment_offset: 0,
            fragment_size: 2,
        };
        assert_eq!(
            bus.notify_block_fragment("peer-1", &f2, &[30, 40, 50]),
            BlockAssembly::Pending
        );
        assert_eq!(
            bus.notify_block_fragment("peer-1", &f1, &[10, 20]),
            BlockAssembly::Complete(vec![10, 20, 30, 40, 50])
        );
    }

    #[test]
    fn response_code_tables_cover_key_ranges() {
        use response_code::*;
        assert_eq!(connect::CONN_STAT_CONNECTED, 0);
        assert_eq!(connect::CONN_UNKNOWN, -9999);
        assert_eq!(discovery::DISC_CHECK_SUCCESS, 3);
        assert_eq!(event::EVENT_ERR_NOTIFYEVENT_TIMEOUT, -13);
        assert_eq!(subs_event::SUBS_EVENT_ERR_EVENT_PROTO_MISSING, -30);
        assert_eq!(send_block::SEND_BLOCK_SUCCESS, 0);
        assert_eq!(verify_status::VERIFIED_SUCCEED, 1);
        assert_eq!(account_type::ACCOUNT_TYPE_OFFLINE_ACCOUNT, 3);
        assert_eq!(property_status::PROPERTY_STATUS_SUCCESS, 1);
    }
}
