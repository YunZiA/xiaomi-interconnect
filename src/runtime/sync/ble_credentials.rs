//! BLE 专用业务线路共享的账号身份及会话密钥装配；不拥有平台连接或业务状态机。

use super::{Runtime, load_peer_d2d_key, select_freshest_d2d};
use interconnect_core::sdk::host_adapter::HostAdapter;
use interconnect_core::sdk::protocol::{
    auth::d2d_cipher::DirectionalD2dKeys,
    identity::cert_enrol::DeviceIdentity,
    sync_frame::TrustedDeviceInfoFrame,
};
use prost::Message;

pub(super) struct BleBusinessCredentials {
    pub(super) d2d_keys: Option<DirectionalD2dKeys>,
    pub(super) peer_key_index: Option<u32>,
    pub(super) identity: Option<DeviceIdentity>,
    pub(super) local_cred: Option<(String, Vec<u8>)>,
    pub(super) local_device_info: Option<TrustedDeviceInfoFrame>,
}

impl Runtime {
    pub(super) fn ble_local_credentials(&self) -> Option<(DeviceIdentity, TrustedDeviceInfoFrame)> {
        self.engine.local_authenticated_identity(self.sdk_host.snapshot().identity_revision)
    }

    pub(super) fn prepare_ble_credentials(&self, device_id: Option<&str>, peer_did: Option<&str>) -> BleBusinessCredentials {
        let live = device_id.and_then(|id| {
            self.transport
                .current_generation()?
                .peers
                .read()
                .ok()?
                .ble_learned_d2d
                .get(&id.trim().to_ascii_uppercase())
                .copied()
        });
        let disk = peer_did.and_then(|did| load_peer_d2d_key(&self.identity_data_dir(), did));
        let d2d = select_freshest_d2d(live, disk);
        let (identity, local_cred, local_device_info) = match self.ble_local_credentials() {
            Some((identity, info)) => {
                let credential = info.trusted_group.as_ref().map(|group| (identity.uid.clone(), group.encode_to_vec()));
                (Some(identity), credential, Some(info))
            }
            None => (None, None, None),
        };
        BleBusinessCredentials {
            d2d_keys: d2d.map(|(key, _)| DirectionalD2dKeys::from_shared_session_key(key)),
            peer_key_index: d2d.map(|(_, index)| index),
            identity, local_cred, local_device_info,
        }
    }
}
