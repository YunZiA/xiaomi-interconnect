//! Channel SDK 客户端通道协商；不持有任何具体业务数据。

use super::*;

/// Channel SDK 客户端端口协商及独立代理通道密钥，供各业务复用。
#[derive(Clone)]
pub struct ChannelRpcClient {
    pub(crate) client_channel_id: u32,
    pub(crate) transport_key: [u8; 32],
    pub(crate) user_security_key: [u8; 32],
}

impl std::fmt::Debug for ChannelRpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelRpcClient")
            .field("client_channel_id", &self.client_channel_id)
            .finish_non_exhaustive()
    }
}

impl ChannelRpcClient {
    pub fn new() -> Self {
        let mut random = [0_u8; 68];
        rand::rng().fill_bytes(&mut random);
        Self {
            client_channel_id: (u32::from_le_bytes(
                random[..4].try_into().expect("four random bytes"),
            ) & 0x7fff_ffff)
                .max(1),
            transport_key: random[4..36].try_into().expect("32-byte transport key"),
            user_security_key: random[36..].try_into().expect("32-byte user security key"),
        }
    }

    /// 已认证逻辑请求携带的通道协商数据；平台声明与应用标识由业务策略提供。
    pub fn connection_private_data(
        &self,
        app_id: &str,
        platform_type: u32,
        proxy_conn_type: u32,
    ) -> Vec<u8> {
        self.connection_private_data_for_device(app_id, platform_type, proxy_conn_type,
            crate::identity::cert_enrol::XIAOMI_DEVICE_TYPE_PC as u16)
    }

    /// 仅替换系统数据中设备类型的两字节大端值，偏移 7 仍为载荷长度。
    pub fn connection_private_data_for_device(
        &self, app_id: &str, platform_type: u32, proxy_conn_type: u32, device_type: u16,
    ) -> Vec<u8> {
        let [high, low] = device_type.to_be_bytes();
        let request = RequestOfPeerPort {
            client_channel_id: self.client_channel_id,
            field2_unknown: 0,
            field3_unknown: 0,
            trans_key: self.transport_key.to_vec(),
            user_security_key: self.user_security_key.to_vec(),
        };
        let proxy_request = RequestOfCreateProxyChannel {
            client_channel_id: self.client_channel_id,
            proxy_conn_type,
            status: 0,
            user_security_key: self.user_security_key.to_vec(),
        };
        ChannelUserInfo {
            platform_type,
            app_id: app_id.to_string(),
            app_signature: "C9:00:9D:01:EB:F9:F5:D0:30:2B:C7:1B:2F:E9:AA:9A:47:A4:32:BB:A1:73:08:A3:11:1B:75:D7:B2:14:90:25".to_string(),
            sys_data_rtm: vec![0x08, 0x01],
            system_data: vec![
                0x01, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x15, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00,
                high, low, 0x00, 0x00, 0xff, 0x00, 0x00, 0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                0x01,
            ],
            ver: 1,
            peer_port_request: request.encode_to_vec(),
            proxy_channel_request: proxy_request.encode_to_vec(),
        }
        .encode_to_vec()
    }

    /// 为非快速连接的 Socket 通道构造 `RequestOfPeerPort`（类型 2）。
    pub fn peer_port_request_protocol(&self) -> anyhow::Result<Vec<u8>> {
        let request = RequestOfPeerPort {
            client_channel_id: self.client_channel_id,
            field2_unknown: 0,
            field3_unknown: 0,
            trans_key: self.transport_key.to_vec(),
            user_security_key: self.user_security_key.to_vec(),
        };
        encode_channel_protocol(
            CHANNEL_PROTOCOL_REQUEST_PEER_PORT,
            0,
            &request.encode_to_vec(),
        )
    }

    pub fn user_security_key(&self) -> [u8; 32] {
        self.user_security_key
    }

    pub fn transport_key(&self) -> [u8; 32] {
        self.transport_key
    }

    pub fn client_channel_id(&self) -> u32 {
        self.client_channel_id
    }

    /// 严格关联当前代理通道的开通应答和外部数据。缺失的 ID 无法区分重开的通道。
    pub fn matches_proxy_destination(&self, frame: &DecodedChannelProtocol<'_>) -> bool {
        let destination = match frame.protocol_type {
            CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL => {
                ResponseOfCreateProxyChannel::decode(frame.payload).ok().map(|r| r.client_channel_id)
            }
            CHANNEL_PROTOCOL_RESPONSE_PEER_PORT => {
                ResponseOfPeerPort::decode(frame.payload).ok().map(|r| r.client_channel_id)
            }
            CHANNEL_PROTOCOL_EXTERNAL_DATA => frame.payload.get(..4)
                .and_then(|bytes| bytes.try_into().ok()).map(u32::from_be_bytes),
            _ => None,
        };
        destination == Some(self.client_channel_id)
    }

    /// 根据已认证逻辑路由提供的端口响应接入 KCP 数据通道，并完成通道握手。
    pub fn connect_socket(
        &self,
        peer_ip: IpAddr,
        open_payload: &[u8],
    ) -> anyhow::Result<ChannelSocketConnection> {
        let endpoint = self.parse_open_response(peer_ip, open_payload)?;
        let mut session = XiaomiKcpSession::connect(endpoint.address)?;
        session.send_message(&build_negotiation_request(endpoint.channel_id))?;
        let reply = session.receive_message(NEGOTIATION_TIMEOUT)?;
        let negotiated = parse_negotiation_response_info(&reply, endpoint.channel_id)?;
        if negotiated.mtu != DEFAULT_CHANNEL_MTU || negotiated.response_choice != 4 {
            tracing::info!(
                server_channel_id = endpoint.channel_id,
                mtu = negotiated.mtu,
                response_choice = negotiated.response_choice,
                "Xiaomi Channel 数据通道协商使用了非默认参数"
            );
        }
        Ok(ChannelSocketConnection {
            session,
            server_channel_id: endpoint.channel_id,
            transport_key: self.transport_key,
            max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
        })
    }

    /// 旧桌面子路由的兼容端口应答允许缺少用户密钥；该应答必须来自上游已认证的逻辑路由。
    /// 保留原五秒协商窗口与可选次级密钥，不改变原生 Engine 的严格端口应答校验。
    pub fn connect_compatible_socket(
        &self,
        peer_ip: IpAddr,
        open_payload: &[u8],
        active: impl Fn() -> bool,
    ) -> anyhow::Result<(ChannelSocketConnection, Option<[u8; 32]>)> {
        anyhow::ensure!(active(), "逻辑路由已关闭");
        let frame = decode_channel_protocol(open_payload)?;
        anyhow::ensure!(frame.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, "端口应答类型无效");
        let response = ResponseOfPeerPort::decode(frame.payload).context("解析端口应答失败")?;
        anyhow::ensure!(response.status == 0 && response.port > 0 && response.port <= u32::from(u16::MAX), "端口应答状态或端口无效: {}", response.status);
        let fallback = (response.user_security_key.len() == 32).then(|| {
            derive_proxy_channel_secret_key(&self.user_security_key, &response.user_security_key)
        });
        let addr = SocketAddr::new(peer_ip, response.port as u16);
        let mut session = XiaomiKcpSession::connect(addr)?;
        session.send_message(&build_negotiation_request(response.server_channel_id))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let reply = loop {
            anyhow::ensure!(active(), "逻辑路由已关闭");
            anyhow::ensure!(std::time::Instant::now() < deadline, "数据通道协商超时");
            match session.receive_message(Duration::from_millis(50)) {
                Ok(reply) => break reply,
                Err(error) if super::is_kcp_timeout(&error) => continue,
                Err(error) => return Err(error),
            }
        };
        let negotiated = parse_negotiation_response_info(&reply, response.server_channel_id)?;
        if negotiated.mtu != DEFAULT_CHANNEL_MTU || negotiated.response_choice != 4 {
            tracing::info!(
                server_channel_id = response.server_channel_id,
                mtu = negotiated.mtu,
                response_choice = negotiated.response_choice,
                "Xiaomi Channel 数据通道协商使用了非默认参数"
            );
        }
        anyhow::ensure!(active(), "逻辑路由已关闭");
        Ok((
            ChannelSocketConnection {
                session,
                server_channel_id: response.server_channel_id,
                transport_key: self.transport_key,
                max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
            },
            fallback,
        ))
    }

    /// 逻辑通道关闭或运行代次停止时，中止数据通道协商等待。
    pub fn connect_socket_until(
        &self,
        peer_ip: IpAddr,
        open_payload: &[u8],
        stop: &crate::driver_api::StopToken,
        alive: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<ChannelSocketConnection> {
        super::check_negotiation_running(stop, alive)?;
        let endpoint = self.parse_open_response(peer_ip, open_payload)?;
        let mut session = XiaomiKcpSession::connect(endpoint.address)?;
        session.send_message(&build_negotiation_request(endpoint.channel_id))?;
        let reply = super::receive_negotiation_until(
            &mut session, std::time::Instant::now() + NEGOTIATION_TIMEOUT, stop, alive,
        )?;
        let negotiated = parse_negotiation_response_info(&reply, endpoint.channel_id)?;
        if negotiated.mtu != DEFAULT_CHANNEL_MTU || negotiated.response_choice != 4 {
            tracing::info!(
                server_channel_id = endpoint.channel_id,
                mtu = negotiated.mtu,
                response_choice = negotiated.response_choice,
                "Xiaomi Channel 数据通道协商使用了非默认参数"
            );
        }
        super::check_negotiation_running(stop, alive)?;
        Ok(ChannelSocketConnection {
            session,
            server_channel_id: endpoint.channel_id,
            transport_key: self.transport_key,
            max_fragment_plaintext_len: negotiated.max_fragment_plaintext_len(),
        })
    }

    pub fn parse_open_response(
        &self,
        peer_ip: IpAddr,
        bytes: &[u8],
    ) -> anyhow::Result<ChannelSocketEndpoint> {
        let frame = decode_channel_protocol(bytes)?;
        if frame.protocol_type != CHANNEL_PROTOCOL_RESPONSE_PEER_PORT {
            bail!("unexpected Xiaomi Channel peer-port response type");
        }
        let response = ResponseOfPeerPort::decode(frame.payload)
            .context("decode Xiaomi Channel peer-port response")?;
        if response.client_channel_id != self.client_channel_id
            || response.server_channel_id == 0
            || response.port == 0
            || response.port > u32::from(u16::MAX)
            || response.sdk_socket != 1
            || response.status != 0
            || response.user_security_key.len() != 32
        {
            bail!("invalid Xiaomi Channel peer-port response");
        }
        Ok(ChannelSocketEndpoint {
            address: SocketAddr::new(peer_ip, response.port as u16),
            channel_id: response.server_channel_id,
        })
    }

    /// 原生兼容路由仍检查通道归属；旧端省略的字段只允许为默认值。
    pub(crate) fn validate_compatible_open_response(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let frame = decode_channel_protocol(bytes)?;
        anyhow::ensure!(frame.protocol_type == CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, "端口应答类型无效");
        let response = ResponseOfPeerPort::decode(frame.payload)?;
        anyhow::ensure!(
            (response.client_channel_id == 0 || response.client_channel_id == self.client_channel_id)
                && response.server_channel_id != 0
                && response.port > 0 && response.port <= u32::from(u16::MAX)
                && matches!(response.sdk_socket, 0 | 1)
                && response.status == 0
                && matches!(response.user_security_key.len(), 0 | 32),
            "端口兼容应答字段不匹配"
        );
        Ok(())
    }
}

impl Default for ChannelRpcClient {
    fn default() -> Self {
        Self::new()
    }
}
