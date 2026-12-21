//! session responsibilities of the Xiaomi inbound service.
use super::authentication::LogicalAuthSession;
use super::connected::ConnectedLogicalSession;
use super::identity::lock_identity_stores;
use super::identity::PeerDisplayInfo;
use super::identity::SharedIdentityStores;
use super::physical::error_chain_contains;
use super::physical::Observation;
use super::protocol::InitialLogicalSync;
use crate::continuity::identity::cert_enrol::DeviceIdentity;
use crate::continuity::wire::kcp::XiaomiKcpSession;
use crate::continuity::wire::netbus_frame::decode_miconnect_frame;
use crate::continuity::wire::sync_frame::TrustedDeviceInfoFrame;
use crate::continuity::channel_rpc::OutboundClipboardHistory;
use anyhow::bail;
use anyhow::Context;

/// Logical state switches permanently from DeviceAuth to an encrypted connected
/// MessageCenter route. The enum has no `Debug` implementation because both
/// variants may own ephemeral or persistent D2D keys.
pub(super) enum InboundLogicalSession {
    Authenticating(LogicalAuthSession),
    Connected(ConnectedLogicalSession),
}

impl InboundLogicalSession {
    pub(super) fn from_initial_sync(
        private_data: &[u8],
        peer_did_candidates: &[String],
        peer_display: PeerDisplayInfo,
        identity: DeviceIdentity,
        stores: &SharedIdentityStores,
    ) -> anyhow::Result<Self> {
        let initial = InitialLogicalSync::decode(private_data, &identity)?;
        let mut stores = lock_identity_stores(stores)?;
        stores.reload_from_disk(&identity);
        let has_quick_key = initial.sync_info.device_key != 0;
        let has_quick_credential = !initial.sync_info.encrypted_cred.is_empty();
        if has_quick_key != has_quick_credential {
            bail!("Xiaomi quick-connect key and credential are incomplete");
        }

        let peer_credentials = stores
            .trusted_peers
            .credentials()
            .cloned()
            .collect::<Vec<_>>();
        if has_quick_key {
            match ConnectedLogicalSession::from_quick(
                initial.clone(),
                peer_did_candidates,
                peer_display.clone(),
                &stores,
            ) {
                Ok(route) => Ok(Self::Connected(route)),
                // The phone reuses a D2D key we do not have yet (it persists
                // its key when its own client Auth completes, before our side
                // records it) or its inbound D2D context is not established
                // yet. Answer with the plaintext DeviceAuth-style reciprocal
                // and let the phone's client fall back to a fresh DeviceAuth
                // on this session instead of aborting.
                Err(error)
                    if error_chain_contains(
                        &error,
                        "no authenticated Xiaomi D2D key matches the quick-connect request",
                    ) =>
                {
                    Ok(Self::Authenticating(
                        LogicalAuthSession::from_quick_rejected(
                            initial,
                            peer_display,
                            identity,
                            peer_credentials,
                        )?,
                    ))
                }
                Err(error) => Err(error),
            }
        } else {
            Ok(Self::Authenticating(LogicalAuthSession::from_initial(
                initial,
                peer_display,
                identity,
                peer_credentials,
            )?))
        }
    }

    pub(super) fn activate_after_physical_response(
        &mut self,
        session: &mut XiaomiKcpSession,
        account_uid: &str,
        local_device_info: &TrustedDeviceInfoFrame,
    ) -> anyhow::Result<()> {
        match self {
            Self::Authenticating(auth) => auth.send_initial_flights(session, account_uid),
            Self::Connected(route) => {
                // The reciprocal SyncInfo lets the phone install the reused
                // D2D context. Its quick-auth path then moves directly to
                // RemoteConfirm and waits for the encrypted Response to the
                // Request embedded in the original SyncInfo. KCP preserves
                // message order, so send that pending Response immediately
                // after the reciprocal frame instead of waiting for a
                // DeviceAuth fallback that successful key reuse never starts.
                route.send_reciprocal_sync(session, account_uid, local_device_info)?;
                route.accept_pending_request(session, local_device_info)?;
                println!("已发送快速连接应答并接受逻辑连接请求。");
                Ok(())
            }
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        matches!(self, Self::Connected(route) if route.connected)
    }

    pub(super) fn send_notify_trans_init(
        &mut self,
        session: &mut XiaomiKcpSession,
        local_device_id: &str,
        fallback_peer_id: &str,
    ) {
        if let Self::Connected(route) = self {
            let dst_id: String = route
                .peer_display
                .device_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_peer_id)
                .chars()
                .take(8)
                .collect();
            for (idx, payload) in
                crate::services::notify_trans::NotifyTransService::build_client_init_packets()
                    .into_iter()
                    .enumerate()
            {
                let rec = crate::services::clipboard::message_center::DynamicTopicRecord {
                    sequence: ((idx + 1) as u8) & 0x0f,
                    topic_name: crate::services::notify_trans::TOPIC.to_string(),
                    extend_data: payload,
                };
                if let Ok(encoded_topic) =
                    crate::services::clipboard::message_center::encode_addressed_dynamic_topic_message(
                        &rec,
                        local_device_id,
                        std::slice::from_ref(&dst_id),
                    )
                {
                    if let Ok(sync_out) =
                        crate::continuity::wire::sync_frame::build_message_center_sync(&encoded_topic)
                    {
                        let _ = route.send_connected_module(
                            session,
                            crate::continuity::wire::logical_channel::PayloadModule::MessageCenter,
                            &sync_out,
                        );
                    }
                }
            }
        }
    }

    pub(super) fn send_clipboard_text(
        &mut self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        text: &str,
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        match self {
            Self::Connected(route) => {
                route.send_clipboard_text(session, command_seq, text, outbound_clipboards)
            }
            Self::Authenticating(_) => {
                bail!("Xiaomi MessageCenter route is still authenticating")
            }
        }
    }

    pub(super) fn send_clipboard_file(
        &mut self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        path: &str,
        file_name: &str,
        mime_type: &str,
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        match self {
            Self::Connected(route) => route.send_clipboard_file(
                session,
                command_seq,
                path,
                file_name,
                mime_type,
                outbound_clipboards,
            ),
            Self::Authenticating(_) => {
                bail!("Xiaomi MessageCenter route is still authenticating")
            }
        }
    }

    pub(super) fn send_clipboard_files(
        &mut self,
        session: &mut XiaomiKcpSession,
        command_seq: u64,
        items: &[crate::continuity::session::ipc_bus::XiaomiClipboardFileItem],
        outbound_clipboards: &mut OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        match self {
            Self::Connected(route) => {
                route.send_clipboard_files(session, command_seq, items, outbound_clipboards)
            }
            Self::Authenticating(_) => {
                bail!("Xiaomi MessageCenter route is still authenticating")
            }
        }
    }

    pub(super) fn handle_logical_protocol(
        &mut self,
        session: &mut XiaomiKcpSession,
        payload: &[u8],
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        let outer = decode_miconnect_frame(payload).context("decode Xiaomi logical wrapper")?;
        let logical_frames = outer
            .frame_v0
            .context("Xiaomi logical wrapper is missing V0")?
            .logi_conn_frames;
        for logical in logical_frames {
            tracing::trace!(
                local_id = logical.local_id,
                remote_id = logical.remote_id,
                logi_conn_id = logical.logi_conn_id,
                encrypt = logical.encrypt,
                data_len = logical.data.len(),
                "handle_logical_protocol"
            );
            observation.logical_outer_frames = observation.logical_outer_frames.saturating_add(1);
            if logical.encrypt {
                observation.encrypted_logical_outer_frames =
                    observation.encrypted_logical_outer_frames.saturating_add(1);
            }

            if let Self::Connected(route) = self {
                let mut stores_guard = lock_identity_stores(stores)?;
                let peer_candidates = stores_guard
                    .trusted_peers
                    .credentials()
                    .cloned()
                    .collect::<Vec<_>>();
                if route.handle_peer_route_protocol(
                    session,
                    &logical,
                    &identity.uid,
                    local_device_info,
                    outbound_clipboards,
                    observation,
                    identity,
                    &mut stores_guard,
                    &peer_candidates,
                )? {
                    continue;
                }
            }

            let transition = match self {
                Self::Authenticating(auth) => {
                    let mut stores = lock_identity_stores(stores)?;
                    auth.handle_frame(session, logical, identity, &mut stores, local_device_info)?
                }
                Self::Connected(route) => {
                    let fallback = route.handle_protocol_frame(
                        session,
                        logical,
                        local_device_info,
                        identity,
                        outbound_clipboards,
                    )?;
                    if let Some(auth_frame) = fallback {
                        let mut auth = LogicalAuthSession::from_quick_fallback(
                            route,
                            auth_frame,
                            identity.clone(),
                        )?;
                        auth.send_initial_auth_response(session)?;
                        *self = Self::Authenticating(auth);
                    }
                    None
                }
            };
            if let Some(route) = transition {
                *self = Self::Connected(route);
            }
        }
        Ok(())
    }

    pub(super) fn handle_connected_payload(
        &mut self,
        session: &mut XiaomiKcpSession,
        trans_data_type: u8,
        payload: &[u8],
        observation: &mut Observation,
        identity: &DeviceIdentity,
        stores: &SharedIdentityStores,
        local_device_info: &TrustedDeviceInfoFrame,
        outbound_clipboards: &OutboundClipboardHistory,
    ) -> anyhow::Result<()> {
        let Self::Connected(route) = self else {
            bail!("Xiaomi application payload arrived before logical authentication completed");
        };
        let mut stores = lock_identity_stores(stores)?;
        route.handle_connected_payload(
            session,
            trans_data_type,
            payload,
            observation,
            identity,
            &mut stores,
            local_device_info,
            outbound_clipboards,
        )
    }
}
