//! Outbound RingFind (`com.milink.service:shared_channel`) device alert routing (WLAN KCP + BLE GATT).

#![allow(unused_imports)]
//! sync operations on an explicitly owned runtime.

use crate::runtime::Runtime;
use super::{load_peer_d2d_key, peer_did_for_short_id};
use crate::runtime::sync_state::MilinkClient;
use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::Digest;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;


impl Runtime {
    pub(crate) fn send_xiaomi_ringfind(self: &Arc<Self>, target_device_id: &str, start: bool) {
        let dev_id_upper = target_device_id.trim().to_ascii_uppercase();
        let mut sent_to_kcp = false;
        {
            let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
            if self.inbound_process_is_running(&mut slot) {
                if let Some(process) = slot.as_mut() {
                    let payload = serde_json::json!({
                        "target_device_id": target_device_id,
                        "start": start,
                    });
                    if let Ok(bytes) = serde_json::to_vec(&payload) {
                        let encoded = URL_SAFE_NO_PAD.encode(bytes);
                        if writeln!(
                            process.stdin,
                            "{}{encoded}",
                            crate::continuity::session::ipc_bus::XIAOMI_SERVICE_RING_COMMAND_PREFIX
                        )
                        .and_then(|_| process.stdin.flush())
                        .is_ok()
                        {
                            sent_to_kcp = true;
                        }
                    }
                }
            }
        }

        if !start {
            return;
        }
        if sent_to_kcp
            && self
                .transport
                .connected_xiaomi_devices
                .lock()
                .unwrap()
                .contains(&dev_id_upper)
        {
            tracing::info!(%dev_id_upper, "Routed RingFind command over active WLAN KCP session");
            return;
        }
        let ble_addr = self
            .transport
            .ble_device_addresses
            .lock()
            .unwrap()
            .get(&dev_id_upper)
            .copied();
        let adapter = self.transport.ble_adapter.lock().unwrap().clone();
        if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
            let runtime = Arc::clone(self);
            std::thread::Builder::new()
                .name("xiaomi-ble-ringfind".into())
                .spawn(move || {
                    tracing::info!(%addr, %dev_id_upper, start, "Starting BLE GATT RingFind command");
                    let data_dir = runtime.config.data_dir.clone();
                    let live_d2d = runtime
                        .transport
                        .ble_learned_d2d
                        .lock()
                        .unwrap()
                        .get(&dev_id_upper)
                        .copied();
                    let peer_did = peer_did_for_short_id(&data_dir, &dev_id_upper);
                    let d2d = live_d2d.or_else(|| {
                        peer_did
                            .as_deref()
                            .and_then(|did| load_peer_d2d_key(&data_dir, did))
                    });
                    let d2d_keys = d2d.map(|(key, _)| {
                        crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key)
                    });
                    let peer_key_index = d2d.map(|(_, idx)| idx);
                    let identity =
                        crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir)
                            .ok();
                    let raw_cred = identity.as_ref().and_then(|id| {
                        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(id).ok()
                    });
                    let local_cred = identity.as_ref().zip(raw_cred.as_ref()).map(|(id, cred)| {
                        use prost::Message as _;
                        let group_cred = crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                            trusted_types: crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                            same_account_credential: cred.clone(),
                            ..Default::default()
                        }
                        .encode_to_vec();
                        (id.uid.clone(), group_cred)
                    });
                    let local_device_info = identity.as_ref().zip(raw_cred).map(|(id, cred)| {
                        runtime.build_local_trusted_device_info(id, cred)
                    });
                    let ts = chrono::Utc::now().timestamp_millis().to_string();
                    let uid_str = identity
                        .as_ref()
                        .map(|id| id.uid.clone())
                        .unwrap_or_else(|| "Linux".to_string());
                    let ring_pkt = if start {
                        crate::services::ringfind::packet::RingFindPacket::StartRing {
                            user_name: uid_str,
                            device_name: runtime.config.device_name.clone(),
                            timestamp: ts,
                        }
                    } else {
                        crate::services::ringfind::packet::RingFindPacket::StopRing {
                            timestamp: ts,
                        }
                    };
                    let wrapped_pkt =
                        crate::services::shared_channel::protocol::wrap_caller_payload(
                            crate::services::shared_channel::protocol::CALLER_RINGFIND,
                            &ring_pkt.encode(),
                        );
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        let dev_name = runtime.config.device_name.clone();
                        let rf_impl = runtime.plugin_host.ringfind.impl_handle();
                        let res = rt.block_on(async move {
                            crate::bluetooth::gatt_client::GattClient::send_ringfind_command(
                                adapter,
                                addr,
                                &dev_name,
                                wrapped_pkt,
                                d2d_keys,
                                peer_key_index,
                                local_cred,
                                identity,
                                local_device_info,
                                rf_impl,
                            )
                            .await
                        });
                        match &res {
                            Ok(_) => tracing::info!(%addr, %dev_id_upper, start, "BLE GATT RingFind command completed"),
                            Err(err) => tracing::warn!(%addr, %dev_id_upper, ?err, "BLE GATT RingFind command failed"),
                        }
                        if let Ok(Some(new_d2d)) = res {
                            runtime
                                .transport
                                .ble_learned_d2d
                                .lock()
                                .unwrap()
                                .insert(dev_id_upper, new_d2d);
                        }
                    }
                })
                .ok();
        }
    }

}
