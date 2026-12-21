//! 入站与出站 KCP 会话共用的子路由协议、验证与业务 worker。

use super::{bindings::SessionBindings, client_handlers::ClientChannel};
pub(crate) use crate::continuity::channel_rpc::ClipboardFetchTarget;
use crate::continuity::{
    auth::d2d_cipher::DirectionalD2dKeys,
    channel_rpc::{
        clipboard_file_receive_diagnostic_code, persist_received_clipboard_file, ChannelRpcClient,
    },
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::encode_protocol_miconnect_frame,
        netbus_frame::{
            disconnect_inner_frame, response_inner_frame, sync_info_inner_frame,
            LogiConnDisconnectFrame, LogiConnResponseFrame, LogiConnSyncInfoFrame, UidFeatureInfo,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        trans_packet::encode_trans_packet,
    },
};
use anyhow::{bail, Context};
use prost::Message;
use std::{
    net::IpAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

pub const SHARED_LOGICAL_SYNC_TIMEOUT_MS: u32 = 10_000;
pub const SHARED_SAME_ACCOUNT_TRUST_LEVEL: u32 = 0x10;
/// 跨设备共享信任级别（对应 `TrustLevel.TRUST_SHARED = 40`），新版 `DistributedFile` 客户端会协商该级别。
pub const SHARED_TRUST_SHARED_LEVEL: u32 = 0x28;

pub(super) use interconnect_core::sdk::protocol::session::protocol::random_nonzero_u32;
pub use interconnect_core::sdk::protocol::session::shared_routes::{
    encode_client_subroute_open, is_accepted_subroute_trust_level,
};

pub use interconnect_core::sdk::protocol::session::shared_routes::{
    encode_auth_reciprocal_sync_info, encode_quick_reciprocal_sync_info,
    send_subroute_accept_response_with_upgrade, send_subroute_disconnect,
};

/// 入站与出站共用的客户端子路由 KCP 数据通道工作线程。
///
/// 统一完成端口协商，再由注册的业务处理器或通用邮箱接管已连接的数据通道。
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_client_subroute_kcp_worker(
    thread_name: &str,
    log_side: &'static str,
    channel: ChannelRpcClient,
    peer_ip: IpAddr,
    plaintext: Vec<u8>,
    sc_payload: Vec<u8>,
    source_device_id: &str,
    svc_name: String,
    generic_sender: Option<crate::continuity::netbus::session_registry::PluginRouteGuard>,
    done: Arc<AtomicBool>,
    route_alive: Arc<AtomicBool>,
    bindings: &SessionBindings,
) -> anyhow::Result<()> {
    let handlers = bindings.client_channels.clone();
    let dispatch = bindings.dispatch.clone();
    let sessions = bindings.sessions.clone();
    let stop = bindings.p2p.stop.clone();
    let Some(dev_id) = sessions.resolve_authenticated_peer(source_device_id).map(|peer| peer.short_id.to_string()) else {
        done.store(true, Ordering::Release);
        handlers.report_open_error(&svc_name, source_device_id, "客户端数据通道缺少已认证对端");
        anyhow::bail!("客户端数据通道缺少已认证对端");
    };
    thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                use crate::continuity::channel_rpc::{send_encrypted_packet, wrap_packet_bytes};
                let active = || sessions.is_active() && !stop.is_stopped() && route_alive.load(Ordering::Acquire) && dispatch.service_enabled(&svc_name)
                    && generic_sender.as_ref().is_none_or(|sender| sender.is_current());
                let (mut connection, fallback_key) = channel.connect_compatible_socket(peer_ip, &plaintext, &active)?;
                let handler = handlers.select(&svc_name, &sc_payload, generic_sender.is_some());
                let initial_payload = if let Some(handler) = &handler {
                    handler.initial_payload(&dev_id, sc_payload)
                } else { sc_payload };
                anyhow::ensure!(active(), "数据通道所属代次或服务已失效");
                if !initial_payload.is_empty() {
                    send_encrypted_packet(&mut connection.session, &connection.transport_key, &wrap_packet_bytes(&initial_payload)?)?;
                    connection.session.wait_send_drained(std::time::Duration::from_secs(3))?;
                }
                anyhow::ensure!(active(), "数据通道所属代次或服务已失效");
                if let Some(handler) = handler {
                    handler.run(ClientChannel {
                        socket: &mut connection.session, transport_key: &connection.transport_key,
                        fallback_key: fallback_key.as_ref(), peer_id: &dev_id, peer_ip,
                        service_name: &svc_name, channel_id: connection.server_channel_id, log_side,
                        stop: &stop, route_alive: &route_alive,
                    });
                } else if let Some(sender) = generic_sender {
                    crate::continuity::channel_rpc::run_plugin_channel(
                        &mut connection.session, &connection.transport_key, fallback_key.as_ref(),
                        &dev_id, &svc_name, connection.server_channel_id, sender, dispatch.as_ref(),
                    )?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                tracing::warn!(%dev_id, svc = %svc_name, %error, "{log_side} Channel 数据通道未建立或结束");
                handlers.report_open_error(&svc_name, &dev_id, &format!("{svc_name}: {error:#}"));
            }
            done.store(true, Ordering::Release);
        })
        .context("start Xiaomi subroute KCP worker")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_reverse_clipboard_receiver(
    thread_name: &str,
    channel: ChannelRpcClient,
    peer_ip: IpAddr,
    open_plaintext: Vec<u8>,
    target: ClipboardFetchTarget,
    data_dir: PathBuf,
    source_device_id: String,
    source_device_name: String,
    source_device_type: String,
    transfer_done: Arc<AtomicBool>,
    route_alive: Arc<AtomicBool>,
    bindings: &SessionBindings,
) -> anyhow::Result<()> {
    let events = bindings.events.clone();
    let stop = bindings.p2p.stop.clone();
    let dispatch = bindings.dispatch.clone();
    let sessions = bindings.sessions.clone();
    thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let active = || !stop.is_stopped() && route_alive.load(Ordering::Acquire)
                && sessions.is_active() && dispatch.service_enabled("universalClipboard");
            if !active() {
                transfer_done.store(true, Ordering::Release);
                return;
            }
            match target {
                ClipboardFetchTarget::File(advertisement) => {
                    let files = channel.fetch_all_files(
                        peer_ip,
                        &open_plaintext,
                        advertisement.sequence_id,
                        &advertisement.file_name,
                        &advertisement.mime_type,
                        &stop,
                        &route_alive,
                        &active,
                    );
                    match files {
                        Ok(file_list) => {
                            let mut any_success = false;
                            for file in file_list {
                                let commit = stop.with_running(|| {
                                    anyhow::ensure!(active(), "剪贴板反向路由已关闭");
                                    let (path, file_name, mime_type) = persist_received_clipboard_file(&data_dir, file)?;
                                    let result = if active() { events.emit_xiaomi_clipboard_file_event(
                                        &path,
                                        &file_name,
                                        &mime_type,
                                        &source_device_id,
                                        &source_device_name,
                                        &source_device_type,
                                    ) } else { Err(anyhow::anyhow!("剪贴板反向路由已关闭")) };
                                    if result.is_err() {
                                        let _ = std::fs::remove_file(&path);
                                    }
                                    result
                                });
                                if commit.is_ok() {
                                    any_success = true;
                                }
                            }
                            if !active() {
                                transfer_done.store(true, Ordering::Release);
                                return;
                            } else if any_success {
                                events.emit_xiaomi_service_diagnostic("clipboard_file_received");
                            } else {
                                events.emit_xiaomi_service_diagnostic(
                                    "clipboard_file_persist_failed",
                                );
                            }
                        }
                        Err(error) => {
                            if active() { events.emit_xiaomi_service_diagnostic(
                                clipboard_file_receive_diagnostic_code(&error),
                            ); }
                        }
                    }
                }
                ClipboardFetchTarget::Text {
                    sequence_id,
                    item_id,
                    mime_code,
                } => {
                    let result = channel
                        .fetch_text_item(peer_ip, &open_plaintext, sequence_id, item_id, mime_code, &stop, &route_alive, &active)
                        .and_then(|text| {
                            tracing::info!(
                                bytes = text.len(),
                                sequence_id,
                                item_id,
                                mime_code = mime_code as i32,
                                "小米长文本剪贴板已通过通道拉取完成"
                            );
                            stop.with_running(|| {
                                anyhow::ensure!(active(), "剪贴板反向路由已关闭");
                                events.emit_xiaomi_clipboard_event(
                                &text,
                                &source_device_id,
                                &source_device_name,
                                &source_device_type,
                                )
                            })
                        });
                    if let Err(error) = result {
                        if !active() {
                            transfer_done.store(true, Ordering::Release);
                            return;
                        }
                        tracing::warn!(?error, sequence_id, item_id, "拉取小米长文本剪贴板失败");
                        events.emit_xiaomi_service_diagnostic(
                            clipboard_file_receive_diagnostic_code(&error),
                        );
                    }
                }
            }
            transfer_done.store(true, Ordering::Release);
        })
        .context("start Xiaomi reverse clipboard receiver")?;
    Ok(())
}

pub fn validate_quick_device_credential(bytes: &[u8]) -> anyhow::Result<()> {
    super::route_validation::validate_quick_credential(bytes, false).map_err(|_| {
        anyhow::anyhow!("Xiaomi quick-connect credential is not a same-account credential")
    })
}

#[cfg(test)]
mod tests {
    use super::{is_accepted_subroute_trust_level, SHARED_TRUST_SHARED_LEVEL};

    #[test]
    fn subroute_trust_level_accepts_same_account_and_trust_shared() {
        assert_eq!(SHARED_TRUST_SHARED_LEVEL, 0x28);
        assert!(is_accepted_subroute_trust_level(0x10, 0x10));
        assert!(is_accepted_subroute_trust_level(0x20, 0x10));
        assert!(is_accepted_subroute_trust_level(0x28, 0x10));
        assert!(is_accepted_subroute_trust_level(0x30, 0x10));
        assert!(is_accepted_subroute_trust_level(0x28, 0x28));
        assert!(!is_accepted_subroute_trust_level(0x00, 0x10));
        assert!(!is_accepted_subroute_trust_level(0x99, 0x10));
    }

    #[test]
    fn reverse_clipboard_stream_stops_before_old_route_can_persist_a_file() {
        use super::*;
        use crate::continuity::channel_rpc::*;
        use super::super::service_events::ServiceEventSink;
        use std::{sync::mpsc, time::{Duration, Instant}};
        let client = ChannelRpcClient::new();
        let mut server = interconnect_core::sdk::protocol::channel_rpc::ChannelRpcServer::from_connection_private_data(
            &client.connection_private_data(),
        ).unwrap();
        let open = server.open_response().unwrap();
        let socket = server.take_socket_job().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let done = Arc::new(AtomicBool::new(false));
        let server_alive = alive.clone();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server_worker = std::thread::spawn(move || {
            let mut connection = socket.accept().unwrap();
            let key = connection.transport_key;
            let info_request = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            assert_eq!(ChannelMessage::decode(unwrap_packet_bytes(&info_request).unwrap()).unwrap().message_type,
                MessageType::RequestFileInfo as i32);
            let info_reply = ChannelMessage {
                message_type: MessageType::ResponseFileInfo as i32,
                body: Some(channel_message::Body::ResponseFileInfo(ResponseFileInfo {
                    sequence_id: 7, response_status: 0, file_info_map: Default::default(),
                })),
            };
            send_encrypted_packet(&mut connection.session, &key, &wrap_packet_bytes(&info_reply.encode_to_vec()).unwrap()).unwrap();
            let file_request = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            assert_eq!(ChannelMessage::decode(unwrap_packet_bytes(&file_request).unwrap()).unwrap().message_type,
                MessageType::RequestFileContent as i32);
            send_encrypted_packet(&mut connection.session, &key, &wrap_packet_file_metadata(1024, "application/octet-stream", "fixture.bin").unwrap()).unwrap();
            let permission = receive_encrypted_business_packet(&mut connection.session, &key, Duration::from_secs(3)).unwrap();
            parse_file_stream_accept(&permission).unwrap();
            accepted_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while server_alive.load(Ordering::Acquire) && Instant::now() < deadline {
                let _ = connection.session.pump_keepalive();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let root = std::env::temp_dir().join(format!("reverse-clipboard-fixture-{}", uuid::Uuid::new_v4()));
        let (events_tx, events_rx) = mpsc::channel();
        let bindings = SessionBindings {
            dispatch: Arc::new(()),
            events: ServiceEventSink::new(
                events_tx, root.clone(), Some("fixture-account".into()),
                Arc::new(|_| Vec::new()), Default::default(),
            ),
            ..Default::default()
        };
        spawn_reverse_clipboard_receiver(
            "fixture-reverse", client, "127.0.0.1".parse().unwrap(), open,
            ClipboardFetchTarget::File(ClipboardFileOffer {
                sequence_id: 7, mime_type: "application/octet-stream".into(), file_name: "fixture.bin".into(),
            }),
            root.clone(), "F1F2F3F4".into(), "fixture".into(), "fixture".into(),
            done.clone(), alive.clone(), &bindings,
        ).unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        alive.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !done.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "已关闭的反向路由仍在等待十分钟流超时");
            std::thread::sleep(Duration::from_millis(5));
        }
        server_worker.join().unwrap();
        assert!(!root.join("xiaomi-inbound").exists());
        assert!(events_rx.try_recv().is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
