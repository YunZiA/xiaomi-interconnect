//! 显式绑定到 [`Runtime`] 的出站小米互传（MiShare）文件传输路由（WLAN KCP -> ExpressChannel TCP -> BLE GATT）。

use crate::runtime::Runtime;
use super::{
    fallback_persisted_kcp_addr, load_peer_d2d_key,
    select_freshest_d2d,
};
use super::devices::peer_did_for_short_id_in_account;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};


impl Runtime {
    pub(crate) fn send_mishare_to_device(
        self: &Arc<Self>,
        file_path: &Path,
        transfer_id: &str,
        target: &str,
    ) -> anyhow::Result<(String, &'static str)> {
        let account_generation = self.account_session_generation();
        if self.file_transfer.is_cancelled(transfer_id) {
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        let devices = self.current_visible_discovered_devices();
        let matched_device = super::select_mishare_target(&devices, target)?.cloned();
        if target.trim().is_empty() && matched_device.is_none() { anyhow::bail!("没有可自动选择的手机或平板"); }

        let target_name = matched_device
            .as_ref()
            .map(|d| d.device_name.clone())
            .unwrap_or_else(|| target.to_string());
        let data_dir = self.config.data_dir.clone();
        let account = self.current_credential();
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
            .and_then(|d| account.as_ref().and_then(|account| {
                peer_did_for_short_id_in_account(&data_dir, &d.device_id, &account.user_id)
            }));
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

        // WLAN 一律由 SDK 认证、建连及数据通道协商。只有认证线路尚不可建立时才选择其他介质；
        // 已发送业务请求后的拒绝或失败不会触发另一条线路的重复确认。
        if let Some(dev) = matched_device.as_ref() {
            let stop = self.engine.stop_token();
            let known_pin = peer_did.as_deref().and_then(interconnect_core::sdk::protocol::peer::ShortDeviceId::from_cert_did);
            let wlan_peer = || {
                let resolved = known_pin.or_else(|| self.resolve_sdk_peer(&dev.device_id))?;
                self.engine.snapshot().message_center_peers.iter().any(|entry| {
                    entry.peer.short_id == resolved && entry.medium == interconnect_core::sdk::MediumKind::Wlan
                }).then_some(resolved)
            };
            let mut ready = wlan_peer();
            if ready.is_none() && stop.as_ref().is_some_and(|token| !token.is_stopped()) {
                let requested = self.engine.connect_discovered_peer_with_pin(&dev.device_id, known_pin)
                    .or_else(|error| {
                        let pinned = known_pin.ok_or(error)?;
                        let endpoint = fallback_persisted_kcp_addr(&data_dir, &dev.device_id, account.as_ref().map(|account| account.user_id.as_str()))
                            .ok_or_else(|| anyhow::anyhow!("没有当前账号可信的 WLAN 端点"))?;
                        self.engine.connect_verified_endpoint(pinned, endpoint)
                    });
                if requested.is_ok() {
                    let deadline = Instant::now() + Duration::from_secs(25);
                    while Instant::now() < deadline && ready.is_none() {
                        anyhow::ensure!(!self.file_transfer.is_cancelled(transfer_id)
                            && self.account_session_generation() == account_generation
                            && self.cross_device_flow_enabled()
                            && stop.as_ref().is_some_and(|token| !token.is_stopped()), "互传认证等待已取消");
                        std::thread::sleep(Duration::from_millis(100));
                        ready = wlan_peer();
                    }
                    if ready.is_none() {
                        last_err = Some(anyhow::anyhow!("等待 SDK WLAN 认证线路就绪超时"));
                    }
                } else if let Err(error) = requested {
                    last_err = Some(error);
                }
            }
            anyhow::ensure!(self.account_session_generation() == account_generation
                && self.cross_device_flow_enabled() && !self.file_transfer.is_cancelled(transfer_id), "互传认证等待已取消");
            if let (Some(peer), Some(routes)) = (ready, self.engine.routing_handle()) {
                    self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                    self.file_transfer.send_file_via_native_wlan(&routes, peer, file_path, transfer_id, &self.device_name())?;
                    self.file_transfer.set_transfer_context(transfer_id, &target_name, "Wi-Fi", Some(file_path));
                    return Ok((target_name, "continuity_kcp"));
            }
        }

        // 2. 若已知明确 IP 地址，尝试 ExpressChannel TCP 直连通道
        let target_ip: Option<std::net::IpAddr> = target.parse().ok();
        if self.file_transfer.is_cancelled(transfer_id) || self.account_session_generation() != account_generation || !self.cross_device_flow_enabled() {
            anyhow::bail!("MiShare transfer cancelled by user");
        }
        if let Some(ip) = target_ip {
            let ft = Arc::clone(&self.file_transfer);
            let path_buf = file_path.to_path_buf();
            let addr = std::net::SocketAddr::new(
                ip,
                crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT,
            );
            if crate::host::async_rt::block_on(async move {
                ft.send_file_via_express_channel(addr, &path_buf, None).await
            })
            .is_ok()
            {
                return Ok((target_name, "express_channel"));
            }
        }

        // 3. 回退尝试 BLE GATT 互联通道（`com.miui.mishare.connectivity:miShareBasic`）
        if let Some(dev) = matched_device.as_ref() {
            let ble_addr = self.admitted_ble_route_address(&dev.device_id);
            let adapter = self.ble_central();
            if self.file_transfer.is_cancelled(transfer_id) {
                anyhow::bail!("MiShare transfer cancelled by user");
            }
            if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
                anyhow::ensure!(self.account_session_generation() == account_generation, "互传所属账号已变化");
                let p2p = self.session_bindings()?.p2p;
                let p2p_stop = p2p.stop.clone();
                let cancel_stop = p2p_stop.clone();
                let cancel_runtime = Arc::downgrade(self);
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
                    Arc::new(move || cancel_handle.is_cancelled(&cancel_tid) || cancel_stop.is_stopped()
                        || cancel_runtime.upgrade().is_none_or(|runtime| runtime.account_session_generation() != account_generation || !runtime.cross_device_flow_enabled()));
                let tid = transfer_id.to_string();
                let dev_name = self.device_name();
                let path_buf = file_path.to_path_buf();
                let local_device_info = local_device_info.clone();
                let route_runtime = Arc::clone(self);
                let route_id = dev.device_id.clone();
                let res = crate::host::async_rt::block_on(async move {
                    let can_connect = || !p2p_stop.is_stopped() && route_runtime.account_session_generation() == account_generation
                        && route_runtime.cross_device_flow_enabled() && route_runtime.admitted_ble_route_address(&route_id) == Some(addr);
                    crate::services::file_transfer::ble_gatt::MiShareGattSession::send_mishare_file(
                        adapter,
                        ft.clone(),
                        addr,
                        route_runtime.local_ble_short_id(),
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
                        &can_connect,
                        p2p,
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
                            if interconnect_core::sdk::ble::is_gatt_peer_disconnected(&err) { return Err(err); }
                            tracing::warn!(%addr, ?err, "MiShare BLE GATT transfer attempt failed");
                            last_err = Some(err);
                        }
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到可连接的隔空互传目标设备")))
    }

}
