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
            p2p::{server_endpoint, P2pDial, P2pOpening},
            sync_frame::TrustedDeviceInfoFrame,
        },
        P2pPolicy,
    },
};
use std::{path::Path, time::Duration};

impl FileTransferEngine {
    /// 业务阶段的错误带有 MishareBusinessPhaseError，禁止切回 BLE 后再次请求手机确认。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_file_via_p2p_kcp_with_progress(
        &self,
        config: &WifiP2pConfig,
        file_path: &Path,
        transfer_id: &str,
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
        mut on_progress: impl FnMut(i64, bool),
    ) -> Result<TransferProgress> {
        stop.check()?;
        let endpoint = server_endpoint(config)?;
        let meta = Self::prepare_outbound_meta(file_path, transfer_id)?;
        ensure!(meta.file_size > 0, "互传不支持空文件");
        self.begin_outbound_progress(&meta);
        let channel = ChannelRpcClient::new();
        let dial = P2pDial {
            opening: P2pOpening::New { networking },
            request: business_request(
                false,
                "com.miui.mishare.connectivity:miShareBasic".into(),
                channel.connection_private_data("com.miui.mishare.connectivity", 2, 2),
                0x30,
                15_000,
                128,
            ),
            channel: &channel,
            identity,
            credential,
            keys,
            peer_key_index,
            fallback_short_id,
            device_name: crate::paths::device_name_or_default(local_device_name),
            device_type: 4,
        };
        let mut connection = dial.connect(
            policy,
            config,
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
        let mut stream = connection.stream();
        let result = self.send_file_on_stream(
            &meta,
            file_path,
            local_device_name,
            &mut stream,
            &mut on_progress,
        );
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
