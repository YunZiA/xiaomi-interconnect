//! 互传 BLE 升级后的出站业务。SDK 开通数据线路，互传引擎决定何时进入不可重试的阶段。

use super::{FileTransferEngine, MishareBusinessPhaseError, TransferProgress};
use anyhow::{ensure, Context, Result};
use interconnect_core::{
    driver_api::StopToken,
    sdk::{
        protocol::{
            auth::d2d_cipher::DirectionalD2dKeys,
            ble_session::business_request,
            channel_rpc::{wrap_packet_bytes, ChannelRpcClient},
            identity::cert_enrol::DeviceIdentity,
            netbus_frame::WifiP2pConfig,
            p2p::{server_endpoint, P2pDial, P2pOpening, PreparedOutboundLocalGo},
            sync_frame::TrustedDeviceInfoFrame,
        },
        P2pPolicy,
    },
};
use std::{path::Path, time::Duration};

impl FileTransferEngine {
    /// 业务阶段的错误带有 MishareBusinessPhaseError，禁止切回 BLE 后再次请求手机确认。
    #[allow(clippy::too_many_arguments)]
    pub(in crate::services::file_transfer) fn send_file_via_p2p_kcp_with_progress(
        &self,
        config: &WifiP2pConfig,
        role_pair_type: i32,
        file_path: &Path,
        meta: &super::protocol::FileTransferMetaRequest,
        approval: Option<super::super::ble_upgrade::Approval>,
        local_device_name: &str,
        fallback_short_id: [u8; 4],
        keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        credential: Option<&(String, Vec<u8>)>,
        identity: Option<&DeviceIdentity>,
        networking: Option<&TrustedDeviceInfoFrame>,
        policy: &P2pPolicy,
        stop: &StopToken,
        cancel: &(dyn Fn() -> bool + Send + Sync),
        on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        stop.check()?;
        let endpoint = server_endpoint(config)?;
        let transfer_id = &meta.transfer_id;
        ensure!(meta.file_size > 0, "互传不支持空文件");
        self.begin_outbound_progress(meta);
        let identity = identity.context("互传直连缺少本机认证身份")?;
        let mode = crate::host::device_profile::DeviceMode::from_device_type(identity.device_type)
            .context("未知互传设备身份")?;
        ensure!(mode != crate::host::device_profile::DeviceMode::MacBook || approval.is_some(),
            "异网直连之前需要手机确认接收");
        let wire = mode.mishare();
        let (channel, request, opening) = if let Some(approved) = &approval {
            (approved.channel.clone(), approved.request.clone(), approved.opening())
        } else {
            let channel = ChannelRpcClient::new();
            let request = business_request(
                false,
                wire.target.into(),
                channel.connection_private_data_for_device(wire.app_id, wire.platform_type, 2, identity.device_type.try_into()?),
                0x30,
                15_000,
                128,
            );
            (channel, request, P2pOpening::New { networking })
        };
        let dial = P2pDial {
            opening,
            request,
            channel: &channel,
            identity: Some(identity),
            credential,
            keys,
            peer_key_index,
            fallback_short_id,
            device_name: crate::paths::device_name_or_default(local_device_name),
            device_type: identity.device_type,
        };
        let mut connection = dial.connect_with_role(
            policy,
            config,
            role_pair_type,
            endpoint,
            stop,
            || {
                ensure!(
                    !cancel() && !self.is_cancelled(transfer_id),
                    "互传发送已取消"
                );
                Ok(())
            },
            |_| Ok(()),
        )?;
        self.finish_outbound_p2p_transfer(
            &mut connection,
            file_path,
            meta,
            approval,
            local_device_name,
            on_progress,
        )
    }

    /// 通过本机已建好的 Autonomous GO 接收手机连入并完成出站文件发送。
    #[allow(clippy::too_many_arguments)]
    pub(in crate::services::file_transfer) fn send_file_via_hosted_p2p_kcp_with_progress(
        &self,
        hosted: PreparedOutboundLocalGo,
        file_path: &Path,
        meta: &super::protocol::FileTransferMetaRequest,
        approval: Option<super::super::ble_upgrade::Approval>,
        local_device_name: &str,
        fallback_short_id: [u8; 4],
        keys: Option<&DirectionalD2dKeys>,
        peer_key_index: Option<u32>,
        credential: Option<&(String, Vec<u8>)>,
        identity: Option<&DeviceIdentity>,
        networking: Option<&TrustedDeviceInfoFrame>,
        policy: &P2pPolicy,
        stop: &StopToken,
        cancel: &(dyn Fn() -> bool + Send + Sync),
        on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        stop.check()?;
        let transfer_id = &meta.transfer_id;
        ensure!(meta.file_size > 0, "互传不支持空文件");
        self.begin_outbound_progress(meta);
        let identity = identity.context("互传直连缺少本机认证身份")?;
        let mode = crate::host::device_profile::DeviceMode::from_device_type(identity.device_type)
            .context("未知互传设备身份")?;
        ensure!(
            mode != crate::host::device_profile::DeviceMode::MacBook || approval.is_some(),
            "异网直连之前需要手机确认接收"
        );
        let wire = mode.mishare();
        let (channel, request, opening) = if let Some(approved) = &approval {
            (
                approved.channel.clone(),
                approved.request.clone(),
                approved.opening(),
            )
        } else {
            let channel = ChannelRpcClient::new();
            let request = business_request(
                false,
                wire.target.into(),
                channel.connection_private_data_for_device(
                    wire.app_id,
                    wire.platform_type,
                    2,
                    identity.device_type.try_into()?,
                ),
                0x30,
                15_000,
                128,
            );
            (channel, request, P2pOpening::New { networking })
        };
        let dial = P2pDial {
            opening,
            request,
            channel: &channel,
            identity: Some(identity),
            credential,
            keys,
            peer_key_index,
            fallback_short_id,
            device_name: crate::paths::device_name_or_default(local_device_name),
            device_type: identity.device_type,
        };
        let mut connection = dial.accept_hosted(
            policy,
            hosted,
            stop,
            || {
                ensure!(
                    !cancel() && !self.is_cancelled(transfer_id),
                    "互传发送已取消"
                );
                Ok(())
            },
            |_| Ok(()),
        )?;
        self.finish_outbound_p2p_transfer(
            &mut connection,
            file_path,
            meta,
            approval,
            local_device_name,
            on_progress,
        )
    }

    fn finish_outbound_p2p_transfer(
        &self,
        connection: &mut interconnect_core::sdk::protocol::p2p::P2pDataChannel,
        file_path: &Path,
        meta: &super::protocol::FileTransferMetaRequest,
        approval: Option<super::super::ble_upgrade::Approval>,
        local_device_name: &str,
        mut on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        let transfer_id = &meta.transfer_id;
        let mut stream = connection.stream();
        let result = match approval {
            Some(approval) => self.send_accepted_file(
                meta,
                file_path,
                approval.peer_task_id.as_deref(),
                &mut stream,
                super::outbound_native::COMPLETE_RESPONSE_TIMEOUT,
                &mut on_progress,
            ),
            None => self.send_file_on_stream(
                meta,
                file_path,
                local_device_name,
                &mut stream,
                &mut on_progress,
            ),
        };
        if result.is_err() && self.is_cancelled(transfer_id) {
            if let Ok(cancel) =
                wrap_packet_bytes(&super::protocol::encode_mishare_cancel_frame(transfer_id))
            {
                let _ = stream.send_control_packet(&cancel);
                let _ = stream.flush_packets(Duration::from_millis(500));
            }
        }
        result.context(MishareBusinessPhaseError)
    }
}
