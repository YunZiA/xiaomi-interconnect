//! Outbound MiShare file transfer routing (WLAN KCP -> ExpressChannel TCP -> BLE GATT).

//! sync operations on an explicitly owned runtime.

use crate::runtime::Runtime;
use super::{
    fallback_persisted_kcp_addr, load_peer_d2d_key, peer_did_for_short_id, select_freshest_d2d,
};
use std::path::Path;
use std::sync::Arc;


impl Runtime {
    pub(crate) fn send_mishare_to_device(
        self: &Arc<Self>,
        file_path: &Path,
        transfer_id: &str,
        target: &str,
    ) -> anyhow::Result<(String, &'static str)> {
        if self.file_transfer.is_cancelled(transfer_id) {
            self.file_transfer.clear_cancel(transfer_id);
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        let devices = self.current_visible_discovered_devices();
        let matched_device = if !target.is_empty() {
            devices.into_iter().find(|d| {
                d.device_id.eq_ignore_ascii_case(target)
                    || d.device_name.eq_ignore_ascii_case(target)
                    || d.ip_addresses.iter().any(|ip| ip.eq_ignore_ascii_case(target))
            })
        } else {
            devices
                .iter()
                .find(|d| !d.ip_addresses.is_empty() && d.kcp_port.is_some())
                .cloned()
                .or_else(|| {
                    devices.into_iter().find(|d| {
                        d.trust_state
                            == crate::continuity::discovery::mdns::TrustState::Authenticated
                            || d.connection_state
                                == crate::continuity::discovery::mdns::ConnectionState::Connected
                            || !d.ip_addresses.is_empty()
                            || d.has_ble()
                    })
                })
        };

        let target_name = matched_device
            .as_ref()
            .map(|d| d.device_name.clone())
            .unwrap_or_else(|| target.to_string());
        let data_dir = self.config.data_dir.clone();
        let live_d2d = matched_device.as_ref().and_then(|d| {
            self.transport
                .ble_learned_d2d
                .lock()
                .unwrap()
                .get(&d.device_id.to_ascii_uppercase())
                .copied()
        });
        let peer_did = matched_device
            .as_ref()
            .and_then(|d| peer_did_for_short_id(&data_dir, &d.device_id));
        let disk_d2d = peer_did
            .as_deref()
            .and_then(|did| load_peer_d2d_key(&data_dir, did));
        let d2d = select_freshest_d2d(live_d2d, disk_d2d);
        let d2d_keys = d2d.map(|(key, _)| {
            crate::continuity::auth::d2d_cipher::DirectionalD2dKeys::from_shared_session_key(key)
        });
        let peer_key_index = d2d.map(|(_, idx)| idx);
        let identity =
            crate::continuity::identity::bootstrap::load_enrolled_identity(&data_dir).ok();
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
            self.build_local_trusted_device_info(id, cred)
        });

        let mut last_err: Option<anyhow::Error> = None;

        // 1. 优先尝试高速局域网 KCP Continuity 通道（`com.miui.mishare.connectivity:miShareBasic`）
        if let Some(dev) = matched_device.as_ref() {
            let mut kcp_addrs = dev.kcp_socket_addresses();
            if kcp_addrs.is_empty() {
                if let Some(addr) = fallback_persisted_kcp_addr(&data_dir, &dev.device_id) {
                    kcp_addrs.push(addr);
                }
            }
            if !kcp_addrs.is_empty() {
                if let Ok(meta) =
                    crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
                        file_path,
                        transfer_id,
                    )
                {
                    self.file_transfer.begin_outbound_progress(&meta);
                    self.file_transfer.set_transfer_context(
                        transfer_id,
                        &target_name,
                        "Wi-Fi",
                        Some(file_path),
                    );
                }
            }
            for kcp_addr in kcp_addrs {
                if self.file_transfer.is_cancelled(transfer_id) {
                    self.file_transfer.clear_cancel(transfer_id);
                    anyhow::bail!("MiShare transfer cancelled by user");
                }
                match self.file_transfer.send_file_via_continuity_kcp(
                    kcp_addr,
                    file_path,
                    transfer_id,
                    &self.device_name(),
                    d2d_keys.clone(),
                    peer_key_index,
                    local_cred.clone(),
                    identity.clone(),
                    local_device_info.clone(),
                ) {
                    Ok(_) => {
                        self.file_transfer.set_transfer_context(
                            transfer_id,
                            &target_name,
                            "Wi-Fi",
                            Some(file_path),
                        );
                        return Ok((target_name, "continuity_kcp"));
                    }
                    Err(err) => {
                        tracing::warn!(%kcp_addr, ?err, "MiShare Continuity KCP transfer attempt failed");
                        last_err = Some(err);
                    }
                }
            }
        }

        // 2. Try ExpressChannel TCP if an explicit IP address is known
        let target_ip: Option<std::net::IpAddr> = target.parse().ok();
        if self.file_transfer.is_cancelled(transfer_id) {
            self.file_transfer.clear_cancel(transfer_id);
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        if let Some(ip) = target_ip {
            let ft = Arc::clone(&self.file_transfer);
            let path_buf = file_path.to_path_buf();
            let addr = std::net::SocketAddr::new(
                ip,
                crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
            );
            if crate::runtime::async_rt::block_on(async move {
                ft.send_file_via_express_channel(addr, &path_buf, None).await
            })
            .is_ok()
            {
                return Ok((target_name, "express_channel"));
            }
        }

        // 3. Try BLE GATT Continuity Channel (`com.miui.mishare.connectivity:miShareBasic`)
        if let Some(dev) = matched_device.as_ref() {
            let ble_addr = self
                .transport
                .ble_device_addresses
                .lock()
                .unwrap()
                .get(&dev.device_id.to_ascii_uppercase())
                .copied();
            let adapter = self.ble_adapter();
            if self.file_transfer.is_cancelled(transfer_id) {
                self.file_transfer.clear_cancel(transfer_id);
                anyhow::bail!("MiShare transfer cancelled by user");
            }
            if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
                let meta =
                    crate::services::file_transfer::FileTransferEngine::prepare_outbound_meta(
                        file_path,
                        transfer_id,
                    )?;
                self.file_transfer.begin_outbound_progress(&meta);
                self.file_transfer.set_transfer_context(
                    transfer_id,
                    &target_name,
                    "蓝牙",
                    Some(file_path),
                );
                let ft = Arc::clone(&self.file_transfer);
                let cancel_handle = Arc::clone(&self.file_transfer);
                let cancel_tid = transfer_id.to_string();
                let cancel: Arc<dyn Fn() -> bool + Send + Sync> =
                    Arc::new(move || cancel_handle.is_cancelled(&cancel_tid));
                let tid = transfer_id.to_string();
                let dev_name = self.device_name();
                let path_buf = file_path.to_path_buf();
                let local_device_info = local_device_info.clone();
                let res = crate::runtime::async_rt::block_on(async move {
                    crate::bluetooth::gatt_client::GattClient::send_mishare_file(
                        adapter,
                        addr,
                        &path_buf,
                        &tid,
                        &dev_name,
                        d2d_keys,
                        peer_key_index,
                        local_cred,
                        identity,
                        local_device_info,
                        |transferred, done| {
                            ft.update_outbound_progress(&tid, transferred, done);
                        },
                        cancel,
                    )
                    .await
                });
                {
                    match res {
                        Ok(channel_desc) => {
                            self.file_transfer.set_transfer_context(
                                transfer_id,
                                &target_name,
                                &channel_desc,
                                Some(file_path),
                            );
                            let tag = if channel_desc == "Wi-Fi 直连" {
                                "continuity_p2p_kcp"
                            } else {
                                "continuity_ble_gatt"
                            };
                            return Ok((target_name, tag));
                        }
                        Err(err) => {
                            tracing::warn!(%addr, ?err, "MiShare BLE GATT transfer attempt failed");
                            last_err = Some(err);
                        }
                    }
                }
            }
        }

        self.file_transfer.remove_progress(transfer_id);
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可连接的隔空互传目标设备")))
    }

}
