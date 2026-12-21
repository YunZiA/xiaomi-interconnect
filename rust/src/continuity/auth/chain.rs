//! Xiaomi same-account handshake chain used by trusted device connections.
//!
//! Native `HandshakeChain` runs `AuthType4` first when a saved peer key exists,
//! then always runs certificate-backed `AccountPairType4`.  On first contact it
//! runs only `AccountPairType4`.  The last handshake owns the transport session
//! key, so this module deliberately exposes only the final AccountPair key.

use anyhow::{anyhow, bail};

use crate::continuity::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};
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

/// Client side of Xiaomi's ordered same-account handshake chain.
///
/// The object contains private and ephemeral key material and intentionally has
/// no `Debug` implementation.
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
        // Construct AccountPair up front so an unenrolled or internally
        // inconsistent local identity fails before any Auth message is sent.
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

    /// Produce the first ClientNotify in the chain.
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

    /// Consume one server handshake payload and return the next client payload,
    /// or `None` once the final AccountPair ServerFinished is authenticated.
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
                // The native chain advances immediately after Auth emits no
                // more data. AccountPair's notify is the next chain message.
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
        // Drop all per-stage ECDH and transcript material after copying only
        // the final result needed by the transport.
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

    /// Session key derived by the Auth stage, available while the chain runs
    /// its AccountPair continuation.
    pub fn auth_session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        matches!(
            self.phase,
            SameAccountClientPhase::WaitAccountPairServerNotify
                | SameAccountClientPhase::WaitAccountPairServerFinished
        )
        .then_some(self.auth_session_key.as_ref())
        .flatten()
    }

    pub fn d2d_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        self.d2d_key.as_ref()
    }

    /// Complete the chain after the Auth stage, skipping AccountPair.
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

    pub fn trusted_peer(&self) -> Option<TrustedPeerCredential> {
        self.peer().map(TrustedPeerCredential::from_verified)
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == SameAccountClientPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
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

/// Server side of Xiaomi's reactive same-account handshake chain.
///
/// An incoming type-4 Auth requires an expected saved credential. Type-2
/// AccountPair is also accepted directly so a first connection or an explicit
/// certificate/key refresh can proceed without a saved key.
pub struct SameAccountServerHandshake {
    phase: SameAccountServerPhase,
    identity: DeviceIdentity,
    local_private_data: Vec<u8>,
    expected_peer: Option<TrustedPeerCredential>,
    peer_candidates: Vec<TrustedPeerCredential>,
    auth: Option<AuthServer>,
    account_pair: Option<AccountPairServer>,
    /// Session key derived by the Auth stage. The phone persists its D2D key
    /// as soon as its client-side Auth completes (even if the following
    /// AccountPair stage has not finished), so the server records this key
    /// alongside the final AccountPair key.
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

    /// Server constructor with deferred Auth peer resolution.
    ///
    /// The phone's trusted-mode Auth first flight is anonymous, so an inbound
    /// connection cannot be mapped to a stored peer before the exchange.
    /// `peer_candidates` are tried at Auth ClientFinished time when
    /// `expected_peer` is absent; the client must prove possession of the
    /// private key of one of these already-verified same-account peers.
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
        // Validate enrolment and private-data bounds before accepting any peer
        // bytes. A fresh server is retained only as a validation probe; the
        // actual stage is recreated when its ClientNotify arrives.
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

    /// Consume one client handshake payload and return the corresponding
    /// Xiaomi server response.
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
                // A deferred Auth resolved which stored peer authenticated;
                // pin it so the AccountPair peer must match the same device.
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

    /// Complete the chain after the Auth stage, skipping AccountPair.
    ///
    /// A phone that fell back from a quick-connect request runs only the Auth
    /// stage and immediately sends its channel Request afterwards; waiting for
    /// an AccountPair continuation that never comes makes it time out with
    /// `15033` ("logical conn remote confirm timeout").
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

    /// Session key derived by the Auth stage, available while the chain runs
    /// its AccountPair continuation. The phone persists its D2D key as soon as
    /// its client-side Auth completes, so a server records this key too.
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

    /// D2D session key derived by the Auth stage using ACCOUNT_PAIR_D2D_HKDF_SALT.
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

    /// The peer resolved by the Auth stage (present once the Auth completed),
    /// before the final AccountPair certificate check finishes.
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

    pub fn trusted_peer(&self) -> Option<TrustedPeerCredential> {
        self.peer().map(TrustedPeerCredential::from_verified)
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
    // A freshly certificate-authenticated public key is allowed to replace a
    // saved key. `TrustedPeerStore::record_account_pair` is the only durable
    // update path and records that event as an explicit rotation.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::{
        auth::key_agree::HandshakeMessageType,
        identity::x509::{
            encode_pem_certificate,
            test_support::{make_certificate, private_key},
            XiaomiCertificateSubject,
        },
    };
    use p256::ecdsa::SigningKey;

    struct TestAccounts {
        client: DeviceIdentity,
        server: DeviceIdentity,
        other_same_account: DeviceIdentity,
    }

    fn test_accounts() -> TestAccounts {
        let level2_key = private_key(1);
        let level2_der = make_certificate(
            "Xiaomi-Test-Level2",
            &level2_key,
            "Xiaomi-Test-Level2",
            &level2_key,
            1,
        );
        TestAccounts {
            client: identity("same_user", "linux_pc", 2, &level2_key, &level2_der, 2),
            server: identity("same_user", "xiaomi_phone", 3, &level2_key, &level2_der, 3),
            other_same_account: identity(
                "same_user",
                "xiaomi_tablet",
                4,
                &level2_key,
                &level2_der,
                4,
            ),
        }
    }

    fn identity(
        uid: &str,
        did: &str,
        scalar: u8,
        issuer_key: &SigningKey,
        level2_der: &[u8],
        serial: u8,
    ) -> DeviceIdentity {
        let key = private_key(scalar);
        let subject_cn = XiaomiCertificateSubject::for_account(uid, did, 4)
            .unwrap()
            .common_name();
        let leaf = make_certificate(&subject_cn, &key, "Xiaomi-Test-Level2", issuer_key, serial);
        DeviceIdentity {
            private_key_hex: hex::encode(key.to_bytes()),
            public_key_hex: hex::encode(key.verifying_key().to_encoded_point(false).as_bytes()),
            subject_cn,
            level2_cert_pem: Some(encode_pem_certificate(level2_der).unwrap()),
            level3_cert_pem: Some(encode_pem_certificate(&leaf).unwrap()),
            uid: uid.to_owned(),
            did: did.to_owned(),
            device_type: 4,
        }
    }

    fn trust(identity: &DeviceIdentity) -> TrustedPeerCredential {
        TrustedPeerCredential::new(
            identity.uid.clone(),
            identity.did.clone(),
            identity.device_type,
            &identity.public_key_bytes().unwrap(),
        )
        .unwrap()
    }

    fn run_chain(
        client: &mut SameAccountClientHandshake,
        server: &mut SameAccountServerHandshake,
    ) -> Vec<u32> {
        let mut client_payload = client.start().unwrap();
        let mut client_types = Vec::new();
        loop {
            client_types.push(
                HandshakeFrame::parse(&client_payload)
                    .unwrap()
                    .handshake_type,
            );
            let server_payload = server.handle_client_payload(&client_payload).unwrap();
            let next = client.handle_server_payload(&server_payload).unwrap();
            match next {
                Some(payload) => client_payload = payload,
                None => break,
            }
        }
        client_types
    }

    #[test]
    fn first_contact_runs_account_pair_only() {
        let accounts = test_accounts();
        let mut client = SameAccountClientHandshake::new(
            accounts.client.clone(),
            b"client-final-data".to_vec(),
            None,
        )
        .unwrap();
        let mut server = SameAccountServerHandshake::new(
            accounts.server.clone(),
            b"server-final-data".to_vec(),
            None,
        )
        .unwrap();
        assert_eq!(
            run_chain(&mut client, &mut server),
            vec![
                SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
                SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE
            ]
        );
        assert_eq!(client.phase(), SameAccountClientPhase::Complete);
        assert_eq!(server.phase(), SameAccountServerPhase::Complete);
        assert_eq!(client.session_key(), server.session_key());
        assert_eq!(client.peer().unwrap().subject.did, accounts.server.did);
        assert_eq!(server.peer().unwrap().subject.did, accounts.client.did);
        assert_eq!(
            client.peer_private_data(),
            Some(b"server-final-data".as_slice())
        );
        assert_eq!(
            server.peer_private_data(),
            Some(b"client-final-data".as_slice())
        );
    }

    #[test]
    fn trusted_connection_runs_auth_then_account_pair() {
        let accounts = test_accounts();
        let mut client = SameAccountClientHandshake::new(
            accounts.client.clone(),
            Vec::new(),
            Some(trust(&accounts.server)),
        )
        .unwrap();
        let mut server = SameAccountServerHandshake::new(
            accounts.server.clone(),
            Vec::new(),
            Some(trust(&accounts.client)),
        )
        .unwrap();
        assert!(client.uses_trusted_auth());
        assert_eq!(
            run_chain(&mut client, &mut server),
            vec![
                SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE,
                SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE,
                SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
                SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
            ]
        );
        assert_eq!(client.session_key(), server.session_key());
        assert_eq!(client.trusted_peer().unwrap().did, accounts.server.did);
        assert_eq!(server.trusted_peer().unwrap().did, accounts.client.did);
    }

    #[test]
    fn server_auth_only_completion_preserves_peer_private_data() {
        let accounts = test_accounts();
        let mut client = SameAccountClientHandshake::new(
            accounts.client.clone(),
            b"auth-only-request".to_vec(),
            Some(trust(&accounts.server)),
        )
        .unwrap();
        let mut server = SameAccountServerHandshake::new(
            accounts.server.clone(),
            b"server-auth-reply".to_vec(),
            Some(trust(&accounts.client)),
        )
        .unwrap();

        let client_notify = client.start().unwrap();
        let server_notify = server.handle_client_payload(&client_notify).unwrap();
        let client_finished = client
            .handle_server_payload(&server_notify)
            .unwrap()
            .unwrap();
        let server_finished = server.handle_client_payload(&client_finished).unwrap();
        let _account_pair_notify = client
            .handle_server_payload(&server_finished)
            .unwrap()
            .unwrap();

        client.complete_after_auth().unwrap();
        server.complete_after_auth().unwrap();

        assert_eq!(client.session_key(), server.session_key());
        assert_eq!(
            client.peer_private_data(),
            Some(b"server-auth-reply".as_slice())
        );
        assert_eq!(
            server.peer_private_data(),
            Some(b"auth-only-request".as_slice())
        );
    }

    #[test]
    fn server_rejects_auth_without_a_saved_peer() {
        let accounts = test_accounts();
        let mut client = SameAccountClientHandshake::new(
            accounts.client,
            Vec::new(),
            Some(trust(&accounts.server)),
        )
        .unwrap();
        let mut server =
            SameAccountServerHandshake::new(accounts.server, Vec::new(), None).unwrap();
        let auth_notify = client.start().unwrap();
        assert_eq!(
            HandshakeFrame::parse(&auth_notify).unwrap().msg_type,
            HandshakeMessageType::Auth
        );
        assert!(server.handle_client_payload(&auth_notify).is_err());
        assert_eq!(server.phase(), SameAccountServerPhase::Failed);
    }

    #[test]
    fn expected_device_is_bound_across_the_final_account_pair() {
        let accounts = test_accounts();
        let mut client =
            SameAccountClientHandshake::new(accounts.other_same_account, Vec::new(), None).unwrap();
        let mut server = SameAccountServerHandshake::new(
            accounts.server,
            Vec::new(),
            Some(trust(&accounts.client)),
        )
        .unwrap();

        let first = client.start().unwrap();
        let second = server.handle_client_payload(&first).unwrap();
        let third = client.handle_server_payload(&second).unwrap().unwrap();
        assert!(server.handle_client_payload(&third).is_err());
        assert_eq!(server.phase(), SameAccountServerPhase::Failed);
    }

    #[test]
    fn wrong_handshake_order_fails_closed() {
        let accounts = test_accounts();
        let mut client = SameAccountClientHandshake::new(
            accounts.client.clone(),
            Vec::new(),
            Some(trust(&accounts.server)),
        )
        .unwrap();
        let mut server = SameAccountServerHandshake::new(
            accounts.server,
            Vec::new(),
            Some(trust(&accounts.client)),
        )
        .unwrap();
        let auth_notify = client.start().unwrap();
        let auth_server_notify = server.handle_client_payload(&auth_notify).unwrap();
        let _auth_finished = client
            .handle_server_payload(&auth_server_notify)
            .unwrap()
            .unwrap();

        let mut fresh = SameAccountClientHandshake::new(accounts.client, Vec::new(), None).unwrap();
        let account_pair_notify = fresh.start().unwrap();
        assert!(server.handle_client_payload(&account_pair_notify).is_err());
        assert_eq!(server.phase(), SameAccountServerPhase::Failed);
    }
}
