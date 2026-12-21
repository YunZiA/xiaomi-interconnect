//! 宿主账号、存储路径与剪贴板事件的应用适配；BLE 路由认证位于 SDK。

use crate::continuity::auth::{
    adv_key_store::AdvKeyStore, d2d_store::D2dKeyStore,
    peer_store::TrustedPeerStore,
};
use crate::continuity::identity::{
    bootstrap::{load_enrolled_identity, BootstrapPaths},
    cert_enrol::DeviceIdentity,
};
use crate::runtime::Runtime;
use interconnect_core::sdk::protocol::session::ble_auth;
pub(super) use ble_auth::{AuthenticatedPeer, KeyCandidate};

pub(super) fn current_identity(runtime: &Runtime) -> Option<DeviceIdentity> {
    let token = runtime.current_credential()?;
    if token.sid != crate::continuity::identity::account::XIAOMI_ACCOUNT_SID
        || token.user_id.is_empty()
        || token.service_token.is_empty()
        || token.service_token == "EXPIRED"
    {
        return None;
    }
    let identity = load_enrolled_identity(&runtime.config.data_dir).ok()?;
    (identity.uid == token.user_id).then_some(identity)
}

pub(super) fn trusted_current_peer(runtime: &Runtime, did: &str) -> Option<AuthenticatedPeer> {
    let identity = current_identity(runtime)?;
    let trusted = TrustedPeerStore::load(
        BootstrapPaths::for_data_dir(&runtime.config.data_dir).trusted_peers,
        &identity,
    ).ok()?;
    AuthenticatedPeer::from_credential(trusted.get(did)?.clone())
}

pub(super) fn stored_candidates(runtime: &Runtime, identity: &DeviceIdentity) -> Vec<KeyCandidate> {
    let paths = BootstrapPaths::for_data_dir(&runtime.config.data_dir);
    let Ok(trusted) = TrustedPeerStore::load(&paths.trusted_peers, identity) else {
        return Vec::new();
    };
    let Ok(store) = D2dKeyStore::load(&paths.d2d_keys, identity, &trusted) else {
        return Vec::new();
    };
    ble_auth::stored_candidates(&store, &trusted)
}

pub(super) fn authenticated_adv_keys(runtime: &Runtime) -> Vec<([u8; 32], AuthenticatedPeer)> {
    let Some(identity) = current_identity(runtime) else {
        return Vec::new();
    };
    let paths = BootstrapPaths::for_data_dir(&runtime.config.data_dir);
    if !paths.adv_keys.is_file() { return Vec::new(); }
    let Ok(trusted) = TrustedPeerStore::load(&paths.trusted_peers, &identity) else {
        return Vec::new();
    };
    let Ok(store) = AdvKeyStore::load_or_create(&paths.adv_keys, &identity) else {
        return Vec::new();
    };
    ble_auth::authenticated_adv_keys(&store, &trusted)
}

