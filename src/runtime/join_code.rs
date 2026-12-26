//! 扫码只提供当前已认证 WLAN 监听的发现信息。发起连接后仍须经标准同账号认证和业务准入。

use super::Runtime;
use crate::continuity::sdk::host_adapter::HostAdapter;
use crate::host::device_profile::{DeviceJoinCode, DeviceMode};
use anyhow::{ensure, Context, Result};
use qrcode::{Color, EcLevel, QrCode};
use sha2::{Digest, Sha256};
use std::{io::Cursor, net::Ipv4Addr};

pub(super) struct JoinAdvertisement {
    pub(super) payload: String,
    pub(super) scope: [u8; 32],
}

impl JoinAdvertisement {
    pub(super) fn png(&self) -> Result<Vec<u8>> {
        let code = QrCode::with_error_correction_level(self.payload.as_bytes(), EcLevel::M)?;
        let modules = code.width() as u32;
        const BORDER: u32 = 4;
        const SCALE: u32 = 6;
        let size = (modules + BORDER * 2) * SCALE;
        let image = image::GrayImage::from_fn(size, size, |x, y| {
            let (x, y) = (x / SCALE, y / SCALE);
            let inside = BORDER..BORDER + modules;
            let black = inside.contains(&x) && inside.contains(&y)
                && code[((x - BORDER) as usize, (y - BORDER) as usize)] == Color::Dark;
            image::Luma([if black { 0 } else { 255 }])
        });
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png)?;
        Ok(png.into_inner())
    }
}

impl Runtime {
    pub(super) fn join_advertisement(&self, address: Ipv4Addr) -> Result<JoinAdvertisement> {
        let local_interfaces = self.sdk_host.local_interfaces();
        let address_on_lan = interconnect_core::sdk::protocol::p2p::endpoint_on_local_lan(
            std::net::SocketAddr::new(std::net::IpAddr::V4(address), 1),
            &local_interfaces,
        );
        ensure!(address_on_lan && self.cross_device_flow_enabled(), "需要可用的局域网");
        let host = self.sdk_host.snapshot();
        let account = host.account.context("请先登录账号")?;
        let kind = host.local_device.device_type;
        ensure!(kind == DeviceMode::MacBook.device_type() && self.sdk_host.identity_enrolled(),
            "MacBook 身份尚未就绪");
        let state = self.engine.snapshot();
        ensure!(state.local_identity_ready && state.identity_revision == host.identity_revision
            && state.state == interconnect_core::sdk::EngineState::Running,
            "本机认证会话已变化");
        let port = state.wlan_endpoint.context("本机未监听 WLAN")?.port();
        ensure!(port > 0, "本机未监听 WLAN");
        let id = host.local_device.local_ble_short_id;
        // Mac 4.0.5 buildAddDeviceQrUrl 的地址字段为紧凑 JSON，UID 仅取 Lyra 用户标识前四位。
        // 暂按可信设备帧 account_id 的前四位构造，区域入口和大小写仍需手机互操作验证。
        let uid = hex::encode(account.account_hash);
        let base = crate::services::micloud::HOST_RELOCATION;
        let payload = format!(
            r#"{base}/mic/redirect/v1/milink/joinNetworking?deviceId={id}&UID={uid}&address=[{{"t":"ip","ip":"{address}","port":{port}}}]&deviceType={kind}&as=1"#
        );
        let mut hash = Sha256::new();
        hash.update(state.generation.to_be_bytes());
        hash.update(host.identity_revision.to_be_bytes());
        hash.update(payload.as_bytes());
        let scope = hash.finalize().into();
        Ok(JoinAdvertisement { payload, scope })
    }

    fn current_join_advertisement(&self) -> Result<JoinAdvertisement> {
        let address = crate::continuity::discovery::lan_ip::preferred_lan_ipv4()
            .context("没有可用的局域网地址")?.parse()?;
        self.join_advertisement(address)
    }

    /// 由本机用户显式请求后生成，不缓存图片或原文。生成期间换号、换网或重启均作废。
    pub(crate) fn device_join_code(&self) -> Result<DeviceJoinCode> {
        let current = self.current_join_advertisement()?;
        let png = current.png()?;
        ensure!(self.is_join_code_current(current.scope), "当前组网信息已变化");
        Ok(DeviceJoinCode { png, scope: current.scope })
    }

    pub(crate) fn is_join_code_current(&self, scope: [u8; 32]) -> bool {
        self.current_join_advertisement().is_ok_and(|ad| ad.scope == scope)
    }
}
