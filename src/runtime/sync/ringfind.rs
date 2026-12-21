//! 显式绑定到 [`Runtime`] 的出站查找响铃（RingFind，`com.milink.service:shared_channel`）路由（WLAN KCP + BLE GATT）。

use crate::runtime::Runtime;
use super::{load_peer_d2d_key, peer_did_for_short_id, select_freshest_d2d};
use std::sync::Arc;


impl Runtime {
    pub(crate) fn send_xiaomi_ringfind(self: &Arc<Self>, target_device_id: &str, start: bool) {
        let dev_id_upper = target_device_id.trim().to_ascii_uppercase();
        let kcp_route_available = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .contains(&dev_id_upper);
        let mut sent_to_kcp = false;
        if kcp_route_available {
            // 账号切换先停总线再替换凭据，构造和入队须处于同一个宿主账号上下文。
            let _account = self.account.credential_update.lock().unwrap();
            let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
            if self.inbound_service_is_running(&mut slot) {
                if let Some(credential) = self.current_credential() {
                    let payload = crate::services::ringfind::packet::shared_command(
                        &credential.user_id, &self.device_name(), crate::host::clock::unix_ms().to_string(), start,
                    );
                    sent_to_kcp = self.service_bus.send(
                        crate::runtime::service_bus::XiaomiServiceCommand::OpenLogicalChannel {
                            target_device_id: target_device_id.to_string(),
                            service_name: "com.milink.service:shared_channel".into(),
                            trust_level: 0x30,
                            payload,
                        },
                    );
                }
            }
        }

        // `service_bus.send` 仅确认指令入队，跳过 BLE 前需再次校验路由在线状态。
        let kcp_route_still_available = self
            .transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .contains(&dev_id_upper);
        if sent_to_kcp && kcp_route_still_available {
            tracing::info!(%dev_id_upper, "Queued RingFind command over live WLAN KCP session");
            return;
        }
        if kcp_route_available {
            tracing::warn!(
                %dev_id_upper,
                sent_to_kcp,
                kcp_route_still_available,
                "RingFind KCP enqueue failed or route closed before confirmation; trying BLE"
            );
        }
        // KCP 路由或命令总线不可用时，start 与 stop 都尝试走 BLE。
        let ble_addr = self.admitted_ble_route_address(&dev_id_upper);
        let adapter = self.ble_central();
        let has_adapter = adapter.is_some();
        if let (Some(addr), Some(adapter)) = (ble_addr, adapter) {
            let runtime = Arc::clone(self);
            let account_generation = self.account_session_generation();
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
                    let disk_d2d = peer_did
                        .as_deref()
                        .and_then(|did| load_peer_d2d_key(&data_dir, did));
                    let d2d = select_freshest_d2d(live_d2d, disk_d2d);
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
                        .unwrap_or_else(|| crate::paths::platform_name().to_string());
                    let dev_name = runtime.device_name();
                    let wrapped_pkt = crate::services::ringfind::packet::shared_command(&uid_str, &dev_name, ts, start);
                    let rf_impl = runtime.plugin_host.ringfind.impl_handle();
                    let route_runtime = Arc::clone(&runtime);
                    let route_id = dev_id_upper.clone();
                    let res = crate::host::async_rt::block_on(async move {
                        let can_connect = || route_runtime.account_session_generation() == account_generation && route_runtime.admitted_ble_route_address(&route_id) == Some(addr);
                        crate::services::ringfind::ble_gatt::RingfindGattSession::send_ringfind_command(
                            adapter,
                            addr,
                            route_runtime.local_ble_short_id(),
                            &dev_name,
                            wrapped_pkt,
                            d2d_keys,
                            peer_key_index,
                            local_cred,
                            identity,
                            local_device_info,
                            rf_impl,
                            &can_connect,
                            &route_runtime.p2p_policy,
                        )
                        .await
                    });
                    {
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
        } else {
            tracing::warn!(
                %dev_id_upper,
                has_address = ble_addr.is_some(),
                has_adapter,
                "RingFind 没有可用的 BLE 路由（设备尚未被广播观测到或 BLE 运行时未启动）"
            );
        }
    }
}
