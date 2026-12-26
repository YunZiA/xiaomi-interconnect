//! 已准入的入站快速连接可在确认前重新认证。只替换当前逻辑路由的密钥，
//! 保留原数据监听器，直至收到新密钥保护的请求或确认。

use super::*;
use crate::{
    auth::{
        chain::{SameAccountServerHandshake, SameAccountServerPhase},
        trusted_auth::TrustedPeerCredential,
    },
    identity::x509::VerifiedXiaomiPeer,
    session::{identity::IdentityStores, protocol::decode_authenticated_request},
    wire::netbus_frame::{auth_handshake_inner_frame, AuthHandshakeFrame},
};

pub(in crate::session) struct InboundAuth {
    handshake: SameAccountServerHandshake,
    local_index: u32,
    // 对端可能到 AccountPair 才提供索引。无索引时密钥仅用于本次会话。
    peer_index: Option<u32>,
}

impl InboundAuth {
    pub(in crate::session) fn new(ctx: &SubrouteAuthContext, peer: &VerifiedXiaomiPeer) -> Result<Self> {
        let handshake = SameAccountServerHandshake::new(
            ctx.identity.clone(),
            Vec::new(),
            Some(TrustedPeerCredential::from_verified(peer)),
        )?;
        Ok(Self {
            handshake,
            local_index: random_nonzero_u32(),
            peer_index: None,
        })
    }

    pub(in crate::session) fn local_index(&self) -> u32 {
        self.local_index
    }

    pub(in crate::session) fn peer_index(&self) -> Option<u32> {
        self.peer_index
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::session) fn advance(
        &mut self,
        auth: &mut AuthenticatedWlan,
        local_id: u8,
        peer_id: u8,
        id: u32,
        service: &str,
        keys_out: &mut DirectionalD2dKeys,
        frame: AuthHandshakeFrame,
    ) -> Result<()> {
        if let Some(code) = super::super::client_auth::handshake_alert(&frame.data) {
            bail!("入站子路由设备认证收到 Alert 帧 ({code:?})");
        }
        if frame.key_index != 0 {
            ensure!(
                self.peer_index.is_none_or(|index| index == frame.key_index)
                    || self.handshake.phase()
                        == SameAccountServerPhase::WaitAccountPairClientNotify,
                "入站设备认证对端密钥索引在同一阶段发生变化"
            );
            self.peer_index = Some(frame.key_index);
        }
        let reply = self.handshake.handle_client_payload(&frame.data)?;
        let inner = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: self.local_index,
            data: reply,
        });
        let outer = encode_protocol_miconnect_frame(local_id, peer_id, id, &inner, None)?;
        send_packet(auth, TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer)?;
        tracing::info!(
            %service,
            phase = ?self.handshake.phase(),
            "WLAN 入站快速连接已回复设备认证帧"
        );
        // Auth 后对端可以直接重发加密 Request，也可继续 AccountPair。
        // 这里只安装下一帧的解密上下文，不能把握手帧当作 ResponseAck。
        if let Some(key) = self
            .handshake
            .session_key()
            .or_else(|| self.handshake.auth_session_key())
        {
            *keys_out = DirectionalD2dKeys::from_shared_session_key(*key);
        }
        Ok(())
    }

    pub(in crate::session) fn finish(
        mut self,
        peer: &VerifiedXiaomiPeer,
        request: &LogiConnRequestFrame,
        ctx: &SubrouteAuthContext,
        stop: &StopToken,
    ) -> Result<()> {
        if self.handshake.phase() == SameAccountServerPhase::WaitAccountPairClientNotify {
            self.handshake.complete_after_auth()?;
        }
        ensure!(
            self.handshake.peer() == Some(peer),
            "入站设备认证未完成或与物理会话身份不符"
        );
        if let Some(data) = self
            .handshake
            .peer_private_data()
            .filter(|data| !data.is_empty())
        {
            let embedded =
                decode_authenticated_request(data, |service| service == request.service_name)?;
            ensure!(&embedded == request, "入站设备认证内嵌请求与原始请求不一致");
        }
        stop.check()?;
        let mut stores =
            IdentityStores::load_for_generation(ctx.paths.clone(), &ctx.identity, stop.clone())?;
        ensure!(
            stores.contains_verified_peer(peer),
            "入站设备认证的对端信任已失效"
        );
        if let Some(peer_index) = self.peer_index {
            let key = self
                .handshake
                .session_key()
                .context("入站设备认证缺少会话密钥")?;
            stores.record_device_auth(&ctx.identity, peer, self.local_index, peer_index, *key)?;
        }
        Ok(())
    }
}
