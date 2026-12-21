//! Xiaomi trusted-device `Auth` handshake (same-account AuthType 4).
//!
//! `AccountPair` authenticates a first connection with Xiaomi-issued device
//! certificates. Once that succeeds, the peer's certificate public key can be
//! persisted as a trusted-device credential. Subsequent connections use this
//! shorter `Auth` flow: each side signs its ephemeral P-256 transcript with the
//! enrolled device key and proves possession of the saved private key.
//!
//! This module implements only AuthType 4. Shared-account, ticket, IoT and
//! extension proof paths are rejected rather than guessed.

use anyhow::{anyhow, bail, Context};
use p256::ecdsa::{
    signature::Verifier, Signature as P256Signature, VerifyingKey as P256VerifyingKey,
};
use prost::{Enumeration, Message, Oneof};
use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::continuity::identity::{
    cert_enrol::DeviceIdentity,
    x509::{VerifiedXiaomiPeer, XiaomiCertificateSubject},
};
use super::{
    account_pair::{AuthExtParam, SupportedCapacity},
    key_agree::{
        aes_gcm_decrypt, aes_gcm_encrypt, derive_session_key, validate_public_key_bytes,
        AlertFrame, GenericPublicKey, HandshakeFrame, HandshakeMessageType, KeyPair,
        SelectedCipherSuite, SupportedCipherSuites, CIPHER_SUITE_VERSION, HANDSHAKE_RANDOM_LEN,
        PUBLIC_KEY_EC_P256, SESSION_KEY_LEN,
    },
};

pub const SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE: u32 = 4;
pub const AUTH_PAYLOAD_FIELD: u32 = 7;
pub const SAME_ACCOUNT_AUTH_TYPE: u32 = 4;
pub const AUTH_CIPHER: u32 = 2;
pub const AUTH_PROTOCOL_BASE: u32 = 0x40;

const TRUSTED_PEER_VERSION: u32 = 1;
const MAX_AUTH_FRAME_LEN: usize = 256 * 1024;
const MAX_PRIVATE_DATA_LEN: usize = 64 * 1024;
const MAX_ENCRYPTED_SIGNATURE_LEN: usize = 512;

/// Public credential retained after a successful certificate-backed
/// `AccountPair`. It contains no private key or session key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedPeerCredential {
    version: u32,
    pub uid: String,
    pub did: String,
    pub device_type: u32,
    #[serde(default)]
    pub ability: Option<u32>,
    public_key_hex: String,
}

impl TrustedPeerCredential {
    pub fn from_verified(peer: &VerifiedXiaomiPeer) -> Self {
        Self {
            version: TRUSTED_PEER_VERSION,
            uid: peer.subject.uid.clone(),
            did: peer.subject.did.clone(),
            device_type: peer.subject.device_type,
            ability: peer.subject.ability,
            public_key_hex: hex::encode(peer.public_key),
        }
    }

    /// Build a trusted credential from the raw account UID and the peer's cloud
    /// DID. The raw UID is converted to Xiaomi's DID-scoped pairwise UID and is
    /// never persisted in the credential itself.
#[cfg(target_os = "linux")]
    pub fn new(
        account_uid: impl Into<String>,
        cloud_did: impl Into<String>,
        device_type: u32,
        public_key: &[u8],
    ) -> anyhow::Result<Self> {
        let account_uid = account_uid.into();
        let cloud_did = cloud_did.into();
        let subject = XiaomiCertificateSubject::for_account(&account_uid, &cloud_did, device_type)?;
        let credential = Self {
            version: TRUSTED_PEER_VERSION,
            uid: subject.uid,
            did: subject.did,
            device_type,
            ability: None,
            public_key_hex: hex::encode(public_key),
        };
        credential.validate()?;
        Ok(credential)
    }

    pub fn public_key_bytes(&self) -> anyhow::Result<[u8; 65]> {
        self.validate()?;
        let bytes =
            hex::decode(&self.public_key_hex).context("decode trusted Xiaomi public key")?;
        bytes
            .try_into()
            .map_err(|_| anyhow!("trusted Xiaomi public key has invalid length"))
    }

    pub fn subject(&self) -> anyhow::Result<XiaomiCertificateSubject> {
        XiaomiCertificateSubject::from_certificate_fields(
            &self.uid,
            &self.did,
            self.device_type,
            self.ability,
        )
    }

    /// Upgrade a credential created by the early Linux implementation, which
    /// incorrectly persisted the raw account UID in place of Xiaomi's pairwise
    /// certificate UID. This is only safe when the enclosing store has already
    /// been bound to `account_uid`.
    pub(crate) fn migrate_legacy_account_uid(&mut self, account_uid: &str) -> anyhow::Result<bool> {
        let expected =
            crate::continuity::identity::x509::xiaomi_pairwise_uid(account_uid, &self.did)?;
        if self.uid == expected {
            self.validate()?;
            return Ok(false);
        }
        if self.uid != account_uid {
            bail!("trusted Xiaomi peer belongs to a different account");
        }
        self.uid = expected;
        self.validate()?;
        Ok(true)
    }

    pub fn validate_for_local(&self, identity: &DeviceIdentity) -> anyhow::Result<()> {
        self.validate()?;
        if !self.subject()?.matches_account(&identity.uid) {
            bail!("trusted Xiaomi peer belongs to a different account");
        }
        Ok(())
    }

#[cfg(target_os = "linux")]
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).context("read trusted Xiaomi peer")?;
        let credential: Self =
            serde_json::from_slice(&bytes).context("decode trusted Xiaomi peer")?;
        credential.validate()?;
        Ok(credential)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.version != TRUSTED_PEER_VERSION {
            bail!("unsupported trusted Xiaomi peer version {}", self.version);
        }
        let _ = self.subject()?;
        let bytes =
            hex::decode(&self.public_key_hex).context("decode trusted Xiaomi public key")?;
        validate_public_key_bytes(&bytes)
    }
}

impl From<&VerifiedXiaomiPeer> for TrustedPeerCredential {
    fn from(value: &VerifiedXiaomiPeer) -> Self {
        Self::from_verified(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum AuthMessageType {
    Unknown = 0,
    ClientNotify = 1,
    ServerNotify = 2,
    ClientFinished = 3,
    ServerFinished = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthClientNotify {
    #[prost(message, optional, tag = "1")]
    pub supported: Option<SupportedCipherSuites>,
    #[prost(uint32, tag = "2")]
    pub auth_type: u32,
    #[prost(message, optional, tag = "3")]
    pub capacity: Option<SupportedCapacity>,
    #[prost(message, optional, tag = "4")]
    pub ext: Option<AuthExtParam>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthServerNotify {
    #[prost(message, optional, tag = "1")]
    pub selected: Option<SelectedCipherSuite>,
    /// AES-GCM(raw ECDH, DER ECDSA(serverPublic || clientPublic)).
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_signature: Vec<u8>,
    /// Optional IoT proof. It is unsupported and must be empty in this path.
    #[prost(bytes = "vec", tag = "3")]
    pub encrypted_iot_proof: Vec<u8>,
    #[prost(message, optional, tag = "4")]
    pub capacity: Option<SupportedCapacity>,
    #[prost(message, optional, tag = "5")]
    pub ext: Option<AuthExtParam>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthClientFinished {
    /// AES-GCM(raw ECDH, DER ECDSA(clientPublic || serverPublic)).
    #[prost(bytes = "vec", tag = "1")]
    pub encrypted_signature: Vec<u8>,
    /// Optional callback data encrypted with the final session key.
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_private_data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthServerFinished {
    /// AES-GCM(final key, raw ECDH || serverPublic).
    #[prost(bytes = "vec", tag = "1")]
    pub encrypted_confirmation: Vec<u8>,
    /// Optional callback data encrypted with the final session key.
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_private_data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct AuthFrameProto {
    #[prost(enumeration = "AuthMessageType", tag = "1")]
    message_type: i32,
    #[prost(oneof = "auth_frame_proto::Payload", tags = "2, 3, 4, 5")]
    payload: Option<auth_frame_proto::Payload>,
}

mod auth_frame_proto {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Payload {
        #[prost(bytes, tag = "2")]
        ClientNotify(Vec<u8>),
        #[prost(bytes, tag = "3")]
        ServerNotify(Vec<u8>),
        #[prost(bytes, tag = "4")]
        ClientFinished(Vec<u8>),
        #[prost(bytes, tag = "5")]
        ServerFinished(Vec<u8>),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthClientPhase {
    NotStarted,
    WaitServerNotify,
    ReadyClientFinished,
    WaitServerFinished,
    Complete,
    Failed,
}

/// Trusted-device AuthType 4 client. The object contains ephemeral and signing
/// material and intentionally has no `Debug` implementation.
pub struct AuthClient {
    phase: AuthClientPhase,
    identity: DeviceIdentity,
    trusted_peer: TrustedPeerCredential,
    key_pair: KeyPair,
    client_random: [u8; HANDSHAKE_RANDOM_LEN],
    server_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    server_public: Option<Vec<u8>>,
    raw_shared: Option<[u8; 32]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    d2d_key: Option<[u8; SESSION_KEY_LEN]>,
    encrypted_client_signature: Option<Vec<u8>>,
    local_private_data: Vec<u8>,
    peer_private_data: Option<Vec<u8>>,
}

impl AuthClient {
    pub fn new(
        identity: DeviceIdentity,
        trusted_peer: TrustedPeerCredential,
        private_data: Vec<u8>,
    ) -> anyhow::Result<Self> {
        let mut random = [0u8; HANDSHAKE_RANDOM_LEN];
        rand::rng().fill_bytes(&mut random);
        Self::with_material(
            identity,
            trusted_peer,
            private_data,
            KeyPair::generate(),
            random,
        )
    }

    fn with_material(
        identity: DeviceIdentity,
        trusted_peer: TrustedPeerCredential,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        client_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        trusted_peer.validate_for_local(&identity)?;
        validate_private_data(&private_data)?;
        validate_public_key_bytes(&identity.public_key_bytes()?)?;
        Ok(Self {
            phase: AuthClientPhase::NotStarted,
            identity,
            trusted_peer,
            key_pair,
            client_random,
            server_random: None,
            server_public: None,
            raw_shared: None,
            session_key: None,
            d2d_key: None,
            encrypted_client_signature: None,
            local_private_data: private_data,
            peer_private_data: None,
        })
    }

#[cfg(target_os = "linux")]
    pub fn phase(&self) -> AuthClientPhase {
        self.phase
    }

    pub fn start(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != AuthClientPhase::NotStarted {
            bail!("Xiaomi Auth client was already started");
        }
        let notify = AuthClientNotify {
            supported: Some(SupportedCipherSuites {
                version: CIPHER_SUITE_VERSION,
                random: self.client_random.to_vec(),
                supported_cipher: AUTH_CIPHER,
                supported_protocol: AUTH_PROTOCOL_BASE,
                public_keys: vec![GenericPublicKey {
                    key_type: PUBLIC_KEY_EC_P256,
                    public_key: self.key_pair.public_key_bytes(),
                    extra: Vec::new(),
                }],
            }),
            auth_type: SAME_ACCOUNT_AUTH_TYPE,
            capacity: Some(SupportedCapacity { supported: true }),
            ext: Some(AuthExtParam { supported: true }),
        };
        self.phase = AuthClientPhase::WaitServerNotify;
        encode_auth(
            AuthMessageType::ClientNotify,
            auth_frame_proto::Payload::ClientNotify(notify.encode_to_vec()),
        )
    }

    pub fn handle_server_notify(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.phase != AuthClientPhase::WaitServerNotify {
            bail!("unexpected Auth server-notify in phase {:?}", self.phase);
        }
        let result = self.handle_server_notify_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_server_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let payload = parse_auth(data, AuthMessageType::ServerNotify)?;
        let bytes = match payload {
            auth_frame_proto::Payload::ServerNotify(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
                FieldRule::singular(3, WireType::LengthDelimited),
                FieldRule::singular(4, WireType::LengthDelimited),
                FieldRule::singular(5, WireType::LengthDelimited),
            ],
            "AuthServerNotifyFrame",
        )?;
        let notify = AuthServerNotify::decode(bytes.as_slice())
            .context("decode Xiaomi AuthServerNotifyFrame")?;
        let selected = notify
            .selected
            .as_ref()
            .ok_or_else(|| anyhow!("Auth server notify is missing cipher selection"))?;
        let (server_random, server_public) = validate_selected_suite(selected)?;
        let raw_shared = self.key_pair.derive_shared_secret(&server_public)?;

        let server_signature = decrypt_signature(&raw_shared, &notify.encrypted_signature)?;
        let server_transcript = transcript(&server_public, &self.key_pair.public_key_bytes())?;
        verify_peer_signature(&self.trusted_peer, &server_transcript, &server_signature)?;

        let client_transcript = transcript(&self.key_pair.public_key_bytes(), &server_public)?;
        let client_signature = self.identity.sign_der(&client_transcript)?;
        let encrypted_client_signature = aes_gcm_encrypt(&raw_shared, &client_signature)?;
        let session_key = derive_session_key(&raw_shared, &self.client_random, &server_random)?;

        self.server_random = Some(server_random);
        self.server_public = Some(server_public);
        self.raw_shared = Some(raw_shared);
        self.session_key = Some(session_key);
        self.encrypted_client_signature = Some(encrypted_client_signature);
        self.phase = AuthClientPhase::ReadyClientFinished;
        Ok(())
    }

    pub fn build_client_finished(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != AuthClientPhase::ReadyClientFinished {
            bail!("Xiaomi Auth client is not ready to send client-finished");
        }
        let session_key = self
            .session_key
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth session key is missing"))?;
        let encrypted_signature = self
            .encrypted_client_signature
            .take()
            .ok_or_else(|| anyhow!("Xiaomi Auth client signature is missing"))?;
        let finished = AuthClientFinished {
            encrypted_signature,
            encrypted_private_data: encrypt_optional(session_key, &self.local_private_data)?,
        };
        self.phase = AuthClientPhase::WaitServerFinished;
        encode_auth(
            AuthMessageType::ClientFinished,
            auth_frame_proto::Payload::ClientFinished(finished.encode_to_vec()),
        )
    }

    pub fn handle_server_finished(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.phase != AuthClientPhase::WaitServerFinished {
            bail!("unexpected Auth server-finished in phase {:?}", self.phase);
        }
        let result = self.handle_server_finished_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_server_finished_inner(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let payload = parse_auth(data, AuthMessageType::ServerFinished)?;
        let bytes = match payload {
            auth_frame_proto::Payload::ServerFinished(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
            ],
            "AuthServerFinishedFrame",
        )?;
        let finished = AuthServerFinished::decode(bytes.as_slice())
            .context("decode Xiaomi AuthServerFinishedFrame")?;
        let session_key = self
            .session_key
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth session key is missing"))?;
        let raw_shared = self
            .raw_shared
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth raw secret is missing"))?;
        let server_public = self
            .server_public
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth server public key is missing"))?;
        let confirmation = aes_gcm_decrypt(session_key, &finished.encrypted_confirmation)
            .context("authenticate Xiaomi Auth server confirmation")?;
        let mut expected = Vec::with_capacity(raw_shared.len() + server_public.len());
        expected.extend_from_slice(raw_shared);
        expected.extend_from_slice(server_public);
        if !constant_time_eq(&confirmation, &expected) {
            bail!("Xiaomi Auth server confirmation does not match transcript");
        }
        self.peer_private_data = Some(decrypt_optional(
            session_key,
            &finished.encrypted_private_data,
        )?);
        let server_random = self
            .server_random
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth server random is missing"))?;
        let d2d_key = super::account_pair::derive_account_pair_d2d_key(
            raw_shared,
            &self.client_random,
            server_random,
        )?;
        self.d2d_key = Some(d2d_key);
        self.phase = AuthClientPhase::Complete;
        Ok(())
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AuthClientPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    pub fn d2d_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AuthClientPhase::Complete)
            .then_some(self.d2d_key.as_ref())
            .flatten()
    }

#[cfg(target_os = "linux")]
    pub fn peer(&self) -> Option<&TrustedPeerCredential> {
        (self.phase == AuthClientPhase::Complete).then_some(&self.trusted_peer)
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == AuthClientPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
            .flatten()
    }

    fn fail(&mut self) {
        self.phase = AuthClientPhase::Failed;
        self.server_random = None;
        self.server_public = None;
        self.raw_shared = None;
        self.session_key = None;
        self.d2d_key = None;
        self.encrypted_client_signature = None;
        self.peer_private_data = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthServerPhase {
    WaitClientNotify,
    WaitClientFinished,
    Complete,
    Failed,
}

/// Trusted-device AuthType 4 server.
pub struct AuthServer {
    phase: AuthServerPhase,
    identity: DeviceIdentity,
    trusted_peer: Option<TrustedPeerCredential>,
    peer_candidates: Vec<TrustedPeerCredential>,
    key_pair: KeyPair,
    server_random: [u8; HANDSHAKE_RANDOM_LEN],
    client_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    client_public: Option<Vec<u8>>,
    raw_shared: Option<[u8; 32]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    d2d_key: Option<[u8; SESSION_KEY_LEN]>,
    local_private_data: Vec<u8>,
    peer_private_data: Option<Vec<u8>>,
}

impl AuthServer {
    pub fn new(
        identity: DeviceIdentity,
        trusted_peer: TrustedPeerCredential,
        private_data: Vec<u8>,
    ) -> anyhow::Result<Self> {
        Self::with_peer_options(identity, Some(trusted_peer), Vec::new(), private_data)
    }

    /// Build a server that may defer peer resolution to ClientFinished time.
    ///
    /// The phone's first DeviceAuth message carries no identity, so a server
    /// accepting a trusted-mode Auth from an anonymous physical connection
    /// cannot know which stored peer will authenticate. `peer_candidates` are
    /// tried only when `trusted_peer` is absent; the client must prove
    /// possession of the private key of one of these already-trusted records,
    /// so fail-closed semantics are preserved.
    pub fn with_peer_options(
        identity: DeviceIdentity,
        trusted_peer: Option<TrustedPeerCredential>,
        peer_candidates: Vec<TrustedPeerCredential>,
        private_data: Vec<u8>,
    ) -> anyhow::Result<Self> {
        let mut random = [0u8; HANDSHAKE_RANDOM_LEN];
        rand::rng().fill_bytes(&mut random);
        Self::with_material(
            identity,
            trusted_peer,
            peer_candidates,
            private_data,
            KeyPair::generate(),
            random,
        )
    }

    fn with_material(
        identity: DeviceIdentity,
        trusted_peer: Option<TrustedPeerCredential>,
        peer_candidates: Vec<TrustedPeerCredential>,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        server_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        if let Some(peer) = &trusted_peer {
            peer.validate_for_local(&identity)?;
        }
        for candidate in &peer_candidates {
            candidate.validate_for_local(&identity)?;
        }
        validate_private_data(&private_data)?;
        validate_public_key_bytes(&identity.public_key_bytes()?)?;
        Ok(Self {
            phase: AuthServerPhase::WaitClientNotify,
            identity,
            trusted_peer,
            peer_candidates,
            key_pair,
            server_random,
            client_random: None,
            client_public: None,
            raw_shared: None,
            session_key: None,
            d2d_key: None,
            local_private_data: private_data,
            peer_private_data: None,
        })
    }

#[cfg(target_os = "linux")]
    pub fn phase(&self) -> AuthServerPhase {
        self.phase
    }

    pub fn handle_client_notify(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != AuthServerPhase::WaitClientNotify {
            bail!("unexpected Auth client-notify in phase {:?}", self.phase);
        }
        let result = self.handle_client_notify_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_client_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_auth(data, AuthMessageType::ClientNotify)?;
        let bytes = match payload {
            auth_frame_proto::Payload::ClientNotify(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::Varint),
                FieldRule::singular(3, WireType::LengthDelimited),
                FieldRule::singular(4, WireType::LengthDelimited),
            ],
            "AuthClientNotifyFrame",
        )?;
        let notify = AuthClientNotify::decode(bytes.as_slice())
            .context("decode Xiaomi AuthClientNotifyFrame")?;
        if notify.auth_type != SAME_ACCOUNT_AUTH_TYPE
            && (notify.auth_type & SAME_ACCOUNT_AUTH_TYPE) == 0
        {
            bail!("unsupported Xiaomi Auth type {}", notify.auth_type);
        }
        let supported = notify
            .supported
            .as_ref()
            .ok_or_else(|| anyhow!("Auth client notify is missing cipher offer"))?;
        let (client_random, client_public) = validate_supported_suite(supported)?;
        let raw_shared = self.key_pair.derive_shared_secret(&client_public)?;
        let server_public = self.key_pair.public_key_bytes();
        let server_transcript = transcript(&server_public, &client_public)?;
        let server_signature = self.identity.sign_der(&server_transcript)?;
        let encrypted_signature = aes_gcm_encrypt(&raw_shared, &server_signature)?;

        self.client_random = Some(client_random);
        self.client_public = Some(client_public);
        self.raw_shared = Some(raw_shared);
        self.phase = AuthServerPhase::WaitClientFinished;

        let notify = AuthServerNotify {
            selected: Some(SelectedCipherSuite {
                version: CIPHER_SUITE_VERSION,
                random: self.server_random.to_vec(),
                selected_protocol: AUTH_PROTOCOL_BASE,
                selected_cipher: AUTH_CIPHER,
                public_key: Some(GenericPublicKey {
                    key_type: PUBLIC_KEY_EC_P256,
                    public_key: server_public,
                    extra: Vec::new(),
                }),
            }),
            encrypted_signature,
            encrypted_iot_proof: Vec::new(),
            capacity: Some(SupportedCapacity { supported: true }),
            ext: Some(AuthExtParam { supported: true }),
        };
        encode_auth(
            AuthMessageType::ServerNotify,
            auth_frame_proto::Payload::ServerNotify(notify.encode_to_vec()),
        )
    }

    pub fn handle_client_finished(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != AuthServerPhase::WaitClientFinished {
            bail!("unexpected Auth client-finished in phase {:?}", self.phase);
        }
        let result = self.handle_client_finished_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_client_finished_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_auth(data, AuthMessageType::ClientFinished)?;
        let bytes = match payload {
            auth_frame_proto::Payload::ClientFinished(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
            ],
            "AuthClientFinishedFrame",
        )?;
        let finished = AuthClientFinished::decode(bytes.as_slice())
            .context("decode Xiaomi AuthClientFinishedFrame")?;
        let raw_shared = self
            .raw_shared
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth raw secret is missing"))?;
        let client_public = self
            .client_public
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth client public key is missing"))?;
        let server_public = self.key_pair.public_key_bytes();
        let client_signature = decrypt_signature(raw_shared, &finished.encrypted_signature)?;
        let client_transcript = transcript(client_public, &server_public)?;
        let trusted_peer = match &self.trusted_peer {
            Some(peer) => {
                verify_peer_signature(peer, &client_transcript, &client_signature)?;
                peer.clone()
            }
            None => {
                // Deferred resolution: the anonymous first flight carried no
                // identity, so the client's possession of any one trusted key
                // authenticates it. Only already-verified same-account peers
                // are candidates.
                let mut matched = None;
                for candidate in &self.peer_candidates {
                    if verify_peer_signature(candidate, &client_transcript, &client_signature)
                        .is_ok()
                    {
                        matched = Some(candidate.clone());
                        break;
                    }
                }
                matched.ok_or_else(|| {
                    anyhow!("Xiaomi Auth client key does not match any trusted peer")
                })?
            }
        };
        self.trusted_peer = Some(trusted_peer);

        let client_random = self
            .client_random
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi Auth client random is missing"))?;
        let session_key = derive_session_key(raw_shared, client_random, &self.server_random)?;
        let peer_private_data = decrypt_optional(&session_key, &finished.encrypted_private_data)?;
        let mut confirmation = Vec::with_capacity(raw_shared.len() + server_public.len());
        confirmation.extend_from_slice(raw_shared);
        confirmation.extend_from_slice(&server_public);
        let response = AuthServerFinished {
            encrypted_confirmation: aes_gcm_encrypt(&session_key, &confirmation)?,
            encrypted_private_data: encrypt_optional(&session_key, &self.local_private_data)?,
        };

        let d2d_key = super::account_pair::derive_account_pair_d2d_key(
            raw_shared,
            client_random,
            &self.server_random,
        )?;

        self.session_key = Some(session_key);
        self.d2d_key = Some(d2d_key);
        self.peer_private_data = Some(peer_private_data);
        self.phase = AuthServerPhase::Complete;
        encode_auth(
            AuthMessageType::ServerFinished,
            auth_frame_proto::Payload::ServerFinished(response.encode_to_vec()),
        )
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AuthServerPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    pub fn d2d_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AuthServerPhase::Complete)
            .then_some(self.d2d_key.as_ref())
            .flatten()
    }

    pub fn peer(&self) -> Option<&TrustedPeerCredential> {
        (self.phase == AuthServerPhase::Complete)
            .then_some(self.trusted_peer.as_ref())
            .flatten()
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == AuthServerPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
            .flatten()
    }

    fn fail(&mut self) {
        self.phase = AuthServerPhase::Failed;
        self.client_random = None;
        self.client_public = None;
        self.raw_shared = None;
        self.session_key = None;
        self.d2d_key = None;
        self.peer_private_data = None;
    }
}

fn verify_peer_signature(
    peer: &TrustedPeerCredential,
    transcript: &[u8],
    signature_der: &[u8],
) -> anyhow::Result<()> {
    let verifying_key = P256VerifyingKey::from_sec1_bytes(&peer.public_key_bytes()?)
        .context("parse trusted Xiaomi peer public key")?;
    let signature =
        P256Signature::from_der(signature_der).context("parse Xiaomi Auth transcript signature")?;
    verifying_key
        .verify(transcript, &signature)
        .map_err(|_| anyhow!("Xiaomi Auth transcript signature verification failed"))
}

fn decrypt_signature(raw_shared: &[u8; 32], encrypted: &[u8]) -> anyhow::Result<Vec<u8>> {
    if encrypted.is_empty() || encrypted.len() > MAX_ENCRYPTED_SIGNATURE_LEN {
        bail!("Xiaomi Auth encrypted signature length is invalid");
    }
    let signature = aes_gcm_decrypt(raw_shared, encrypted)
        .context("authenticate Xiaomi Auth transcript signature")?;
    if signature.is_empty() || signature.len() > 256 {
        bail!("Xiaomi Auth signature length is invalid");
    }
    Ok(signature)
}

fn transcript(first_public: &[u8], second_public: &[u8]) -> anyhow::Result<Vec<u8>> {
    validate_public_key_bytes(first_public)?;
    validate_public_key_bytes(second_public)?;
    let mut transcript = Vec::with_capacity(first_public.len() + second_public.len());
    transcript.extend_from_slice(first_public);
    transcript.extend_from_slice(second_public);
    Ok(transcript)
}

fn validate_private_data(data: &[u8]) -> anyhow::Result<()> {
    if data.len() > MAX_PRIVATE_DATA_LEN {
        bail!("Xiaomi Auth private data is too large");
    }
    Ok(())
}

fn encrypt_optional(key: &[u8; SESSION_KEY_LEN], data: &[u8]) -> anyhow::Result<Vec<u8>> {
    validate_private_data(data)?;
    if data.is_empty() {
        Ok(Vec::new())
    } else {
        aes_gcm_encrypt(key, data)
    }
}

fn decrypt_optional(key: &[u8; SESSION_KEY_LEN], encrypted: &[u8]) -> anyhow::Result<Vec<u8>> {
    if encrypted.is_empty() {
        return Ok(Vec::new());
    }
    if encrypted.len() > MAX_PRIVATE_DATA_LEN + 64 {
        bail!("Xiaomi Auth encrypted private data is too large");
    }
    let clear = aes_gcm_decrypt(key, encrypted).context("authenticate Xiaomi Auth private data")?;
    validate_private_data(&clear)?;
    Ok(clear)
}

fn validate_supported_suite(
    supported: &SupportedCipherSuites,
) -> anyhow::Result<([u8; HANDSHAKE_RANDOM_LEN], Vec<u8>)> {
    if supported.version != CIPHER_SUITE_VERSION {
        bail!(
            "unsupported Auth cipher-suite version {}",
            supported.version
        );
    }
    if supported.supported_cipher & AUTH_CIPHER == 0 {
        bail!(
            "Xiaomi Auth offer has no supported cipher bit ({:#x})",
            supported.supported_cipher
        );
    }
    if supported.supported_protocol & AUTH_PROTOCOL_BASE == 0 {
        bail!(
            "Xiaomi Auth offer has no supported protocol bit ({:#x})",
            supported.supported_protocol
        );
    }
    let random = supported
        .random
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("Xiaomi Auth client random must be 32 bytes"))?;
    let key = supported
        .public_keys
        .iter()
        .find(|key| key.key_type == PUBLIC_KEY_EC_P256)
        .ok_or_else(|| anyhow!("Xiaomi Auth client did not offer P-256"))?;
    validate_public_key_bytes(&key.public_key)?;
    Ok((random, key.public_key.clone()))
}

fn validate_selected_suite(
    selected: &SelectedCipherSuite,
) -> anyhow::Result<([u8; HANDSHAKE_RANDOM_LEN], Vec<u8>)> {
    if selected.version != CIPHER_SUITE_VERSION {
        bail!("unsupported Auth cipher-suite version {}", selected.version);
    }
    if selected.selected_cipher != AUTH_CIPHER {
        bail!(
            "server selected unsupported Xiaomi Auth cipher {}",
            selected.selected_cipher
        );
    }
    if selected.selected_protocol != AUTH_PROTOCOL_BASE {
        bail!(
            "server selected unsupported Xiaomi Auth protocol {:#x}",
            selected.selected_protocol
        );
    }
    let random = selected
        .random
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("Xiaomi Auth server random must be 32 bytes"))?;
    let key = selected
        .public_key
        .as_ref()
        .ok_or_else(|| anyhow!("Xiaomi Auth server selection is missing P-256 key"))?;
    if key.key_type != PUBLIC_KEY_EC_P256 {
        bail!("unsupported Xiaomi Auth server public-key container");
    }
    validate_public_key_bytes(&key.public_key)?;
    Ok((random, key.public_key.clone()))
}

fn encode_auth(
    message_type: AuthMessageType,
    payload: auth_frame_proto::Payload,
) -> anyhow::Result<Vec<u8>> {
    let inner = AuthFrameProto {
        message_type: message_type as i32,
        payload: Some(payload),
    }
    .encode_to_vec();
    HandshakeFrame::encode_payload(
        SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE,
        HandshakeMessageType::Auth,
        AUTH_PAYLOAD_FIELD,
        inner,
    )
}

fn parse_auth(data: &[u8], expected: AuthMessageType) -> anyhow::Result<auth_frame_proto::Payload> {
    if data.is_empty() || data.len() > MAX_AUTH_FRAME_LEN {
        bail!("Xiaomi Auth frame length is invalid");
    }
    let outer = HandshakeFrame::parse(data)?;
    if outer.handshake_type != SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE {
        bail!(
            "unexpected Xiaomi Auth handshake type {}",
            outer.handshake_type
        );
    }
    if outer.msg_type == HandshakeMessageType::Alert && outer.payload_field == 3 {
        let alert =
            AlertFrame::decode(outer.payload.as_slice()).context("decode Handshake AlertFrame")?;
        bail!(
            "Xiaomi handshake peer alert (code={}): {}",
            alert.error_code,
            alert.error_message
        );
    }
    if outer.msg_type != HandshakeMessageType::Auth || outer.payload_field != AUTH_PAYLOAD_FIELD {
        bail!("unexpected Xiaomi Auth outer envelope");
    }
    validate_wire_fields(
        &outer.payload,
        &[
            FieldRule::singular(1, WireType::Varint),
            FieldRule::singular(2, WireType::LengthDelimited),
            FieldRule::singular(3, WireType::LengthDelimited),
            FieldRule::singular(4, WireType::LengthDelimited),
            FieldRule::singular(5, WireType::LengthDelimited),
        ],
        "AuthFrame",
    )?;
    let frame =
        AuthFrameProto::decode(outer.payload.as_slice()).context("decode Xiaomi AuthFrame")?;
    let actual = AuthMessageType::try_from(frame.message_type)
        .map_err(|_| anyhow!("unknown Xiaomi Auth message type {}", frame.message_type))?;
    if actual != expected {
        bail!(
            "unexpected Xiaomi Auth message {:?}, expected {:?}",
            actual,
            expected
        );
    }
    let payload = frame
        .payload
        .ok_or_else(|| anyhow!("Xiaomi AuthFrame is missing payload"))?;
    let payload_type = match &payload {
        auth_frame_proto::Payload::ClientNotify(_) => AuthMessageType::ClientNotify,
        auth_frame_proto::Payload::ServerNotify(_) => AuthMessageType::ServerNotify,
        auth_frame_proto::Payload::ClientFinished(_) => AuthMessageType::ClientFinished,
        auth_frame_proto::Payload::ServerFinished(_) => AuthMessageType::ServerFinished,
    };
    if payload_type != actual {
        bail!("Xiaomi Auth discriminator does not match payload");
    }
    Ok(payload)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut different = 0u8;
    for (&left, &right) in left.iter().zip(right) {
        different |= left ^ right;
    }
    different == 0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireType {
    Varint = 0,
    LengthDelimited = 2,
}

#[derive(Clone, Copy)]
struct FieldRule {
    number: u32,
    wire_type: WireType,
    repeated: bool,
}

impl FieldRule {
    const fn singular(number: u32, wire_type: WireType) -> Self {
        Self {
            number,
            wire_type,
            repeated: false,
        }
    }
}

fn validate_wire_fields(data: &[u8], rules: &[FieldRule], label: &str) -> anyhow::Result<()> {
    let mut offset = 0usize;
    let mut seen = vec![false; rules.len()];
    while offset < data.len() {
        let key = read_varint(data, &mut offset, label)?;
        let field_number = (key >> 3) as u32;
        let wire_number = (key & 0x07) as u8;
        if field_number == 0 {
            bail!("{label} contains protobuf field zero");
        }
        if let Some((index, rule)) = rules
            .iter()
            .enumerate()
            .find(|(_, rule)| rule.number == field_number)
        {
            if wire_number != rule.wire_type as u8 {
                bail!("{label} field {field_number} has the wrong wire type");
            }
            if seen[index] && !rule.repeated {
                bail!("{label} contains duplicate field {field_number}");
            }
            seen[index] = true;
        }
        match wire_number {
            0 => {
                let _ = read_varint(data, &mut offset, label)?;
            }
            1 => {
                offset = offset
                    .checked_add(8)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated 64-bit field"))?;
            }
            2 => {
                let len = read_varint(data, &mut offset, label)?;
                let len =
                    usize::try_from(len).map_err(|_| anyhow!("{label} field is too large"))?;
                offset = offset
                    .checked_add(len)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated field"))?;
            }
            5 => {
                offset = offset
                    .checked_add(4)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated 32-bit field"))?;
            }
            other => bail!("{label} field {field_number} has unsupported wire type {other}"),
        }
    }
    Ok(())
}

fn read_varint(data: &[u8], offset: &mut usize, label: &str) -> anyhow::Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *data
            .get(*offset)
            .ok_or_else(|| anyhow!("{label} contains a truncated varint"))?;
        *offset += 1;
        if shift == 63 && byte > 1 {
            bail!("{label} contains an overflowing varint");
        }
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            if shift > 0 && byte == 0 {
                bail!("{label} contains a non-canonical varint");
            }
            return Ok(value);
        }
    }
    bail!("{label} contains an overlong varint")
}

