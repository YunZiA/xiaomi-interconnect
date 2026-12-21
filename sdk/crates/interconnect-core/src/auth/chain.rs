//! 小米物理会话的认证阶段编排。
//!
//! 原生 `HandshakeChain` 在存在已保存的对端公钥时先执行 `AuthType4`，随后始终执行
//! 证书背书的 `AccountPairType4`；首次建链时则直接仅执行 `AccountPairType4`。
//! 最终完成的握手持有传输会话密钥，因此本模块刻意仅对外暴露最终的密钥结果。

use anyhow::{anyhow, bail};

use crate::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};
use super::{
    account_pair::{AccountPairClient, AccountPairServer, SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE},
    key_agree::{HandshakeFrame, SESSION_KEY_LEN},
    trusted_auth::{
        AuthClient, AuthServer, TrustedPeerCredential, SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameAccountClientPhase {
    NotStarted,
    WaitAuthServerNotify,
    WaitAuthServerFinished,
    WaitAccountPairServerNotify,
    WaitAccountPairServerFinished,
    Complete,
    Failed,
}

/// 小米有序同账号握手链客户端。
///
/// 本结构包含私钥与临时密钥材料，刻意不实现 `Debug`。
pub struct SameAccountClientHandshake {
    phase: SameAccountClientPhase,
    auth: Option<AuthClient>,
    account_pair: Option<AccountPairClient>,
    expected_peer: Option<TrustedPeerCredential>,
    auth_session_key: Option<[u8; SESSION_KEY_LEN]>,
    d2d_key: Option<[u8; SESSION_KEY_LEN]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    peer: Option<VerifiedXiaomiPeer>,
    peer_private_data: Option<Vec<u8>>,
}

impl SameAccountClientHandshake {
    pub fn new(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        trusted_peer: Option<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        if let Some(peer) = &trusted_peer {
            peer.validate_for_local(&identity)?;
        }
        // 提前构造 AccountPair，使未签发证书或内部不一致的本机身份在发出任何 Auth 消息前即失败。
        let account_pair = AccountPairClient::new(identity.clone(), private_data.clone())?;
        let auth = trusted_peer
            .clone()
            .map(|peer| AuthClient::new(identity, peer, private_data))
            .transpose()?;
        Ok(Self {
            phase: SameAccountClientPhase::NotStarted,
            auth,
            account_pair: Some(account_pair),
            expected_peer: trusted_peer,
            auth_session_key: None,
            d2d_key: None,
            session_key: None,
            peer: None,
            peer_private_data: None,
        })
    }

    pub fn phase(&self) -> SameAccountClientPhase {
        self.phase
    }

    pub fn uses_trusted_auth(&self) -> bool {
        self.expected_peer.is_some()
    }

    /// 生成握手链的首条 `ClientNotify`。
    pub fn start(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != SameAccountClientPhase::NotStarted {
            bail!("Xiaomi same-account client handshake was already started");
        }
        let result = if let Some(auth) = self.auth.as_mut() {
            self.phase = SameAccountClientPhase::WaitAuthServerNotify;
            auth.start()
        } else {
            self.phase = SameAccountClientPhase::WaitAccountPairServerNotify;
            self.account_pair_mut()?.start()
        };
        if result.is_err() {
            self.fail();
        }
        result
    }

    /// 消费一条服务端握手载荷并返回下一条客户端载荷；最终 `AccountPair` `ServerFinished`
    /// 认证通过后返回 `None`。
    pub fn handle_server_payload(&mut self, payload: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        if matches!(
            self.phase,
            SameAccountClientPhase::Complete | SameAccountClientPhase::Failed
        ) {
            bail!("Xiaomi same-account client handshake is not accepting frames");
        }
        let result = self.handle_server_payload_inner(payload);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_server_payload_inner(&mut self, payload: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        match self.phase {
            SameAccountClientPhase::WaitAuthServerNotify => {
                let auth = self
                    .auth
                    .as_mut()
                    .ok_or_else(|| anyhow!("Xiaomi Auth client is missing"))?;
                auth.handle_server_notify(payload)?;
                let finished = auth.build_client_finished()?;
                self.phase = SameAccountClientPhase::WaitAuthServerFinished;
                Ok(Some(finished))
            }
            SameAccountClientPhase::WaitAuthServerFinished => {
                let auth = self
                    .auth
                    .as_mut()
                    .ok_or_else(|| anyhow!("Xiaomi Auth client is missing"))?;
                auth.handle_server_finished(payload)?;
                self.auth_session_key = auth.session_key().copied();
                self.d2d_key = auth.d2d_key().copied();
                if let Some(peer_private) = auth.peer_private_data() {
                    self.peer_private_data = Some(peer_private.to_vec());
                }
                // 当 Auth 不再产生后续数据时，原生握手链立即推进到 AccountPair 的 notify。
                self.auth = None;
                let notify = self.account_pair_mut()?.start()?;
                self.phase = SameAccountClientPhase::WaitAccountPairServerNotify;
                Ok(Some(notify))
            }
            SameAccountClientPhase::WaitAccountPairServerNotify => {
                let account_pair = self.account_pair_mut()?;
                account_pair.handle_server_notify(payload)?;
                let finished = account_pair.build_client_finished()?;
                self.phase = SameAccountClientPhase::WaitAccountPairServerFinished;
                Ok(Some(finished))
            }
            SameAccountClientPhase::WaitAccountPairServerFinished => {
                self.account_pair_mut()?.handle_server_finished(payload)?;
                self.complete_account_pair()?;
                Ok(None)
            }
            SameAccountClientPhase::NotStarted => {
                bail!("Xiaomi same-account client handshake was not started")
            }
            SameAccountClientPhase::Complete => {
                bail!("Xiaomi same-account client handshake is already complete")
            }
            SameAccountClientPhase::Failed => {
                bail!("Xiaomi same-account client handshake is in a failed state")
            }
        }
    }

    fn complete_account_pair(&mut self) -> anyhow::Result<()> {
        let account_pair = self
            .account_pair
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair client is missing"))?;
        let peer = account_pair
            .peer()
            .cloned()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair did not authenticate a peer"))?;
        if let Some(expected) = &self.expected_peer {
            validate_expected_peer(expected, &peer)?;
        }
        let session_key = *account_pair
            .session_key()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair session key is missing"))?;
        let peer_private_data = account_pair
            .peer_private_data()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair private data is missing"))?
            .to_vec();

        self.session_key = Some(session_key);
        self.peer_private_data = Some(peer_private_data);
        self.peer = Some(peer);
        // 复制传输层所需的最终结果后，丢弃各阶段的 ECDH 与抄本材料。
        self.auth = None;
        self.account_pair = None;
        self.phase = SameAccountClientPhase::Complete;
        Ok(())
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == SameAccountClientPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    /// 在 Auth 阶段后直接完成握手链，跳过 AccountPair。
    pub fn complete_after_auth(&mut self) -> anyhow::Result<()> {
        if self.phase != SameAccountClientPhase::WaitAccountPairServerNotify {
            bail!("Xiaomi Auth-only completion requires the AccountPair stage to be pending");
        }
        let peer = self
            .expected_peer
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth-only completion has no resolved peer"))?;
        let subject = peer.subject()?;
        let public_key = peer.public_key_bytes()?;
        let session_key = *self
            .auth_session_key
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth-only completion has no session key"))?;
        self.session_key = Some(session_key);
        self.peer = Some(VerifiedXiaomiPeer {
            subject,
            public_key,
        });
        self.auth = None;
        self.account_pair = None;
        self.phase = SameAccountClientPhase::Complete;
        Ok(())
    }

    pub fn peer(&self) -> Option<&VerifiedXiaomiPeer> {
        (self.phase == SameAccountClientPhase::Complete)
            .then_some(self.peer.as_ref())
            .flatten()
    }

    fn account_pair_mut(&mut self) -> anyhow::Result<&mut AccountPairClient> {
        self.account_pair
            .as_mut()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair client is missing"))
    }

    fn fail(&mut self) {
        self.phase = SameAccountClientPhase::Failed;
        self.auth = None;
        self.account_pair = None;
        self.auth_session_key = None;
        self.session_key = None;
        self.peer = None;
        self.peer_private_data = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameAccountServerPhase {
    WaitInitialClientNotify,
    WaitAuthClientFinished,
    WaitAccountPairClientNotify,
    WaitAccountPairClientFinished,
    Complete,
    Failed,
}

/// 小米响应式同账号握手链服务端。
///
/// 入站 type-4 `Auth` 要求预先存在或可匹配已保存的可信凭据；同时亦直接接受 type-2
/// `AccountPair`，以便首次建链或显式证书/密钥刷新可在无已保存密钥时正常推进。
pub struct SameAccountServerHandshake {
    phase: SameAccountServerPhase,
    identity: DeviceIdentity,
    local_private_data: Vec<u8>,
    expected_peer: Option<TrustedPeerCredential>,
    peer_candidates: Vec<TrustedPeerCredential>,
    auth: Option<AuthServer>,
    account_pair: Option<AccountPairServer>,
    /// Auth 阶段派生的会话密钥。手机端在客户端 Auth 一完成即持久化 D2D 密钥（即使后续
    /// AccountPair 阶段尚未完成），因此服务端同步记录该密钥与最终 AccountPair 密钥。
    auth_session_key: Option<[u8; SESSION_KEY_LEN]>,
    d2d_key: Option<[u8; SESSION_KEY_LEN]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    peer: Option<VerifiedXiaomiPeer>,
    peer_private_data: Option<Vec<u8>>,
}

impl SameAccountServerHandshake {
    pub fn new(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        expected_peer: Option<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        Self::with_peer_candidates(identity, private_data, expected_peer, Vec::new())
    }

    /// 支持延迟解析 Auth 对端身份的服务端构造函数。
    ///
    /// 手机端可信模式 Auth 首飞报文不携带身份标识，因此入站连接在交换前无法直接映射到已存对端。
    /// 当 `expected_peer` 缺省时，将在收到 Auth `ClientFinished` 时尝试 `peer_candidates`；
    /// 客户端必须证明持有其中某个已验证同账号对端的私钥。
    pub fn with_peer_candidates(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        expected_peer: Option<TrustedPeerCredential>,
        peer_candidates: Vec<TrustedPeerCredential>,
    ) -> anyhow::Result<Self> {
        if let Some(peer) = &expected_peer {
            peer.validate_for_local(&identity)?;
        }
        for candidate in &peer_candidates {
            candidate.validate_for_local(&identity)?;
        }
        // 在接收任何对端字节前先校验证书签发状态与私有数据长度上限；
        // 此处仅作校验探针，实际状态机将在收到 ClientNotify 时重新构造。
        let _ = AccountPairServer::new(identity.clone(), private_data.clone())?;
        Ok(Self {
            phase: SameAccountServerPhase::WaitInitialClientNotify,
            identity,
            local_private_data: private_data,
            expected_peer,
            peer_candidates,
            auth: None,
            account_pair: None,
            auth_session_key: None,
            d2d_key: None,
            session_key: None,
            peer: None,
            peer_private_data: None,
        })
    }

    pub fn phase(&self) -> SameAccountServerPhase {
        self.phase
    }

    /// 消费一条客户端握手载荷并返回对应的小米服务端响应。
    pub fn handle_client_payload(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        if matches!(
            self.phase,
            SameAccountServerPhase::Complete | SameAccountServerPhase::Failed
        ) {
            bail!("Xiaomi same-account server handshake is not accepting frames");
        }
        let result = self.handle_client_payload_inner(payload);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_client_payload_inner(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let outer = HandshakeFrame::parse(payload)?;
        match self.phase {
            SameAccountServerPhase::WaitInitialClientNotify => match outer.handshake_type {
                SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE => self.begin_auth(payload),
                SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE => self.begin_account_pair(payload),
                other => bail!("unsupported Xiaomi initial handshake type {other}"),
            },
            SameAccountServerPhase::WaitAuthClientFinished => {
                require_handshake_type(&outer, SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE)?;
                let mut auth = self
                    .auth
                    .take()
                    .ok_or_else(|| anyhow!("Xiaomi Auth server is missing"))?;
                let response = auth.handle_client_finished(payload)?;
                // 延迟解析的 Auth 已确定认证通过的已存对端；将其固定，使后续 AccountPair
                // 必须匹配同一台设备。
                if self.expected_peer.is_none() {
                    self.expected_peer = auth.peer().cloned();
                }
                if let Some(key) = auth.session_key() {
                    self.auth_session_key = Some(*key);
                }
                if let Some(key) = auth.d2d_key() {
                    self.d2d_key = Some(*key);
                }
                if let Some(peer_private) = auth.peer_private_data() {
                    self.peer_private_data = Some(peer_private.to_vec());
                }
                self.phase = SameAccountServerPhase::WaitAccountPairClientNotify;
                Ok(response)
            }
            SameAccountServerPhase::WaitAccountPairClientNotify => {
                require_handshake_type(&outer, SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE)?;
                self.begin_account_pair(payload)
            }
            SameAccountServerPhase::WaitAccountPairClientFinished => {
                require_handshake_type(&outer, SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE)?;
                let response = self
                    .account_pair
                    .as_mut()
                    .ok_or_else(|| anyhow!("Xiaomi AccountPair server is missing"))?
                    .handle_client_finished(payload)?;
                self.complete_account_pair()?;
                Ok(response)
            }
            SameAccountServerPhase::Complete => {
                bail!("Xiaomi same-account server handshake is already complete")
            }
            SameAccountServerPhase::Failed => {
                bail!("Xiaomi same-account server handshake is in a failed state")
            }
        }
    }

    fn begin_auth(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut auth = match self.expected_peer.clone() {
            Some(expected) => AuthServer::new(
                self.identity.clone(),
                expected,
                self.local_private_data.clone(),
            )?,
            None if !self.peer_candidates.is_empty() => AuthServer::with_peer_options(
                self.identity.clone(),
                None,
                self.peer_candidates.clone(),
                self.local_private_data.clone(),
            )?,
            None => {
                bail!("Xiaomi Auth requires a saved trusted-peer credential")
            }
        };
        let response = auth.handle_client_notify(payload)?;
        self.auth = Some(auth);
        self.phase = SameAccountServerPhase::WaitAuthClientFinished;
        Ok(response)
    }

    fn begin_account_pair(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut account_pair =
            AccountPairServer::new(self.identity.clone(), self.local_private_data.clone())?;
        let response = account_pair.handle_client_notify(payload)?;
        self.account_pair = Some(account_pair);
        self.phase = SameAccountServerPhase::WaitAccountPairClientFinished;
        Ok(response)
    }

    fn complete_account_pair(&mut self) -> anyhow::Result<()> {
        let account_pair = self
            .account_pair
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair server is missing"))?;
        let peer = account_pair
            .peer()
            .cloned()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair did not authenticate a peer"))?;
        if let Some(expected) = &self.expected_peer {
            validate_expected_peer(expected, &peer)?;
        }
        let session_key = *account_pair
            .session_key()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair session key is missing"))?;
        let peer_private_data = account_pair
            .peer_private_data()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair private data is missing"))?
            .to_vec();

        self.session_key = Some(session_key);
        self.peer_private_data = Some(peer_private_data);
        self.peer = Some(peer);
        self.auth = None;
        self.account_pair = None;
        self.phase = SameAccountServerPhase::Complete;
        Ok(())
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == SameAccountServerPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    /// 在 Auth 阶段后直接完成握手链，跳过 AccountPair。
    ///
    /// 手机端从快速连接请求回退时仅执行 Auth 阶段，随后立即发送通道 `Request`；
    /// 若继续等待不会到来的 AccountPair 延续帧，手机会以 `15033`
    ///（`logical conn remote confirm timeout`）超时失败。
    pub fn complete_after_auth(&mut self) -> anyhow::Result<()> {
        if self.phase != SameAccountServerPhase::WaitAccountPairClientNotify {
            bail!("Xiaomi Auth-only completion requires the AccountPair stage to be pending");
        }
        let peer = self
            .expected_peer
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth-only completion has no resolved peer"))?;
        let subject = peer.subject()?;
        let public_key = peer.public_key_bytes()?;
        let session_key = *self
            .auth_session_key
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth-only completion has no session key"))?;
        self.session_key = Some(session_key);
        self.peer = Some(VerifiedXiaomiPeer {
            subject,
            public_key,
        });
        self.auth = None;
        self.account_pair = None;
        self.phase = SameAccountServerPhase::Complete;
        Ok(())
    }

    /// Auth 阶段派生的会话密钥，在握手链继续执行 AccountPair 期间即可读取。
    /// 手机端在客户端 Auth 完成后即持久化 D2D 密钥，因此服务端也同步保留该密钥。
    pub fn auth_session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        matches!(
            self.phase,
            SameAccountServerPhase::WaitAccountPairClientNotify
                | SameAccountServerPhase::WaitAccountPairClientFinished
                | SameAccountServerPhase::Complete
        )
        .then_some(self.auth_session_key.as_ref())
        .flatten()
    }

    /// Auth 阶段使用 `ACCOUNT_PAIR_D2D_HKDF_SALT` 派生的 D2D 会话密钥。
    pub fn d2d_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        matches!(
            self.phase,
            SameAccountServerPhase::WaitAccountPairClientNotify
                | SameAccountServerPhase::WaitAccountPairClientFinished
                | SameAccountServerPhase::Complete
        )
        .then_some(self.d2d_key.as_ref())
        .flatten()
    }

    /// Auth 阶段完成后（最终 AccountPair 证书校验结束前）解析出的对端凭据。
    pub fn auth_resolved_peer(&self) -> Option<&TrustedPeerCredential> {
        matches!(
            self.phase,
            SameAccountServerPhase::WaitAccountPairClientNotify
                | SameAccountServerPhase::WaitAccountPairClientFinished
        )
        .then_some(self.expected_peer.as_ref())
        .flatten()
    }

    pub fn peer(&self) -> Option<&VerifiedXiaomiPeer> {
        (self.phase == SameAccountServerPhase::Complete)
            .then_some(self.peer.as_ref())
            .flatten()
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == SameAccountServerPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
            .flatten()
    }

    fn fail(&mut self) {
        self.phase = SameAccountServerPhase::Failed;
        self.auth = None;
        self.account_pair = None;
        self.session_key = None;
        self.peer = None;
        self.peer_private_data = None;
    }
}

fn require_handshake_type(frame: &HandshakeFrame, expected: u32) -> anyhow::Result<()> {
    if frame.handshake_type != expected {
        bail!(
            "unexpected Xiaomi handshake type {}, expected {}",
            frame.handshake_type,
            expected
        );
    }
    Ok(())
}

fn validate_expected_peer(
    expected: &TrustedPeerCredential,
    actual: &VerifiedXiaomiPeer,
) -> anyhow::Result<()> {
    if expected.uid != actual.subject.uid
        || expected.did != actual.subject.did
        || expected.device_type != actual.subject.device_type
        || expected.ability != actual.subject.ability
    {
        bail!("Xiaomi AccountPair identity does not match the authenticated device");
    }
    // 允许新经证书认证的公钥替换旧密钥；`TrustedPeerStore::record_account_pair`
    // 是唯一的持久化更新入口，并将该事件记录为显式轮换。
    Ok(())
}

