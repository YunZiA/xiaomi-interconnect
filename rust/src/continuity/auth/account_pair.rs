//! Xiaomi same-account `AccountPair` handshake.
//!
//! This is the certificate-authenticated stage used when no previously saved
//! trusted-device credential is available.  It mirrors Xiaomi's base AuthType 4
//! path and deliberately rejects shared-account, IoT, ticket, and extension
//! credentials until their exact trust rules are implemented.

use anyhow::{anyhow, bail, Context};
use chrono::Utc;
use p256::ecdsa::{
    signature::Verifier, Signature as P256Signature, VerifyingKey as P256VerifyingKey,
};
use prost::{Enumeration, Message, Oneof};
use rand::{rngs::OsRng, RngCore};

use crate::continuity::identity::{
    cert_enrol::DeviceIdentity,
    x509::{verify_xiaomi_leaf_at, VerifiedXiaomiPeer},
};
use super::key_agree::{
    aes_gcm_decrypt, aes_gcm_encrypt, hkdf_sha256, validate_public_key_bytes, AlertFrame,
    GenericPublicKey, HandshakeFrame, HandshakeMessageType, KeyPair, SelectedCipherSuite,
    SupportedCipherSuites, CIPHER_SUITE_VERSION, HANDSHAKE_RANDOM_LEN, PUBLIC_KEY_EC_P256,
    SESSION_KEY_LEN,
};

pub const SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE: u32 = 2;
pub const ACCOUNT_PAIR_CIPHER: u32 = 0x08;
pub const ACCOUNT_PAIR_PROTOCOL_BASE: u32 = 0x10;
pub const ACCOUNT_PAIR_PAYLOAD_FIELD: u32 = 6;

const MAX_ACCOUNT_PAIR_FRAME_LEN: usize = 256 * 1024;
const MAX_PRIVATE_DATA_LEN: usize = 64 * 1024;
const MAX_CREDENTIAL_LEN: usize = 128 * 1024;

/// HKDF salt used by Xiaomi AccountPair for both the finished-message AES-GCM
/// traffic and the D2D `AuthResult` session key. Native code stores this key in
/// `HandshakeBase + 0x70`, and `ConnectionAuth` passes that exact key to both
/// directions of `D2DKeyContext`.
pub(crate) const ACCOUNT_PAIR_D2D_HKDF_SALT: [u8; 32] = [
    0x32, 0x9b, 0xfc, 0x53, 0x39, 0x36, 0x55, 0xd7, 0x5a, 0xb0, 0x83, 0x98, 0xca, 0x91, 0x91, 0xef,
    0xfa, 0xa3, 0x37, 0xf2, 0xe0, 0xbe, 0xb5, 0x73, 0xb1, 0xf9, 0xa3, 0xd0, 0x15, 0x57, 0x64, 0x80,
];

/// HKDF salt used by Xiaomi only for the optional AccountPair ticket key.
/// It must not be returned as the D2D session key.
#[cfg(test)]
const ACCOUNT_PAIR_TICKET_HKDF_SALT: [u8; 32] = [
    0x7a, 0x83, 0xe2, 0xdc, 0x8e, 0x9a, 0x93, 0x37, 0xc7, 0x8e, 0xc1, 0x35, 0xfc, 0x39, 0x9d, 0xc3,
    0x70, 0x56, 0x96, 0xe3, 0x94, 0x9e, 0x49, 0x77, 0xdd, 0xb2, 0xd1, 0x67, 0xfe, 0xb0, 0x08, 0x11,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum AccountPairMessageType {
    Unknown = 0,
    ClientNotify = 1,
    ServerNotify = 2,
    ClientFinished = 3,
    ServerFinished = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct SupportedCapacity {
    #[prost(bool, tag = "1")]
    pub supported: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthExtParam {
    #[prost(bool, tag = "1")]
    pub supported: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct AccountClientNotify {
    #[prost(message, optional, tag = "1")]
    pub supported: Option<SupportedCipherSuites>,
    #[prost(message, optional, tag = "2")]
    pub capacity: Option<SupportedCapacity>,
    #[prost(message, optional, tag = "3")]
    pub ext: Option<AuthExtParam>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AccountServerNotify {
    #[prost(message, optional, tag = "1")]
    pub selected: Option<SelectedCipherSuite>,
    /// AES-GCM(raw ECDH, serialized AccountCredMessage).
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_credential: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    pub capacity: Option<SupportedCapacity>,
    #[prost(message, optional, tag = "4")]
    pub ext: Option<AuthExtParam>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AccountClientFinished {
    #[prost(bytes = "vec", tag = "1")]
    pub encrypted_credential: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_private_data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AccountServerFinished {
    #[prost(bytes = "vec", tag = "1")]
    pub encrypted_confirmation: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub encrypted_private_data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct AccountCredMessage {
    #[prost(bytes = "vec", tag = "1")]
    leaf_certificate_der: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    transcript_signature_der: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    extension_credential_1: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    extension_credential_2: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    iot_certificate: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct AccountPairFrameProto {
    #[prost(enumeration = "AccountPairMessageType", tag = "1")]
    message_type: i32,
    #[prost(oneof = "account_pair_frame_proto::Payload", tags = "2, 3, 4, 5")]
    payload: Option<account_pair_frame_proto::Payload>,
}

mod account_pair_frame_proto {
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

struct LocalAccountCredential {
    identity: DeviceIdentity,
    leaf_der: Vec<u8>,
    level2_der: Vec<u8>,
}

impl LocalAccountCredential {
    fn new(identity: DeviceIdentity) -> anyhow::Result<Self> {
        if !identity.is_enrolled() {
            bail!("Xiaomi identity is not certificate-enrolled");
        }
        let leaf_der = identity.leaf_certificate_der()?;
        let level2_der = identity.level2_certificate_der()?;
        let verified = verify_xiaomi_leaf_at(&leaf_der, &level2_der, Utc::now().timestamp())
            .context("verify local Xiaomi device certificate")?;
        if verified.subject != identity.certificate_subject()? {
            bail!("local Xiaomi certificate subject does not match persisted identity");
        }
        let stored_public = identity.public_key_bytes()?;
        validate_public_key_bytes(&stored_public)?;
        if verified.public_key.as_slice() != stored_public {
            bail!("local Xiaomi certificate public key does not match device key");
        }
        Ok(Self {
            identity,
            leaf_der,
            level2_der,
        })
    }

    fn uid(&self) -> &str {
        &self.identity.uid
    }

    fn build_encrypted_credential(
        &self,
        raw_shared: &[u8; 32],
        sender_public: &[u8],
        receiver_public: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let transcript = transcript(sender_public, receiver_public)?;
        let signature = self.identity.sign_der(&transcript)?;
        let credential = AccountCredMessage {
            leaf_certificate_der: self.leaf_der.clone(),
            transcript_signature_der: signature,
            extension_credential_1: Vec::new(),
            extension_credential_2: Vec::new(),
            iot_certificate: Vec::new(),
        }
        .encode_to_vec();
        if credential.len() > MAX_CREDENTIAL_LEN {
            bail!("Xiaomi AccountPair credential is too large");
        }
        aes_gcm_encrypt(raw_shared, &credential)
    }

    fn verify_encrypted_peer_credential(
        &self,
        encrypted: &[u8],
        raw_shared: &[u8; 32],
        sender_public: &[u8],
        receiver_public: &[u8],
    ) -> anyhow::Result<VerifiedXiaomiPeer> {
        verify_encrypted_peer_credential(
            &self.level2_der,
            Some(self.uid()),
            encrypted,
            raw_shared,
            sender_public,
            receiver_public,
        )
    }
}

fn verify_encrypted_peer_credential(
    level2_der: &[u8],
    expected_account_uid: Option<&str>,
    encrypted: &[u8],
    raw_shared: &[u8; 32],
    sender_public: &[u8],
    receiver_public: &[u8],
) -> anyhow::Result<VerifiedXiaomiPeer> {
    if encrypted.is_empty() || encrypted.len() > MAX_CREDENTIAL_LEN {
        bail!("Xiaomi AccountPair encrypted credential length is invalid");
    }
    let clear = aes_gcm_decrypt(raw_shared, encrypted)
        .context("authenticate Xiaomi AccountPair credential")?;
    if clear.len() > MAX_CREDENTIAL_LEN {
        bail!("Xiaomi AccountPair credential is too large");
    }
    validate_wire_fields(
        &clear,
        &[
            FieldRule::singular(1, WireType::LengthDelimited),
            FieldRule::singular(2, WireType::LengthDelimited),
            FieldRule::singular(3, WireType::LengthDelimited),
            FieldRule::singular(4, WireType::LengthDelimited),
            FieldRule::singular(5, WireType::LengthDelimited),
        ],
        "AccountCredMessage",
    )?;
    let credential =
        AccountCredMessage::decode(clear.as_slice()).context("decode Xiaomi AccountCredMessage")?;
    if credential.leaf_certificate_der.is_empty()
        || credential.leaf_certificate_der.len() > MAX_CREDENTIAL_LEN
    {
        bail!("Xiaomi AccountPair leaf certificate length is invalid");
    }
    if credential.transcript_signature_der.is_empty()
        || credential.transcript_signature_der.len() > 256
    {
        bail!("Xiaomi AccountPair transcript signature length is invalid");
    }

    let peer = verify_xiaomi_leaf_at(
        &credential.leaf_certificate_der,
        level2_der,
        Utc::now().timestamp(),
    )
    .context("verify Xiaomi AccountPair peer certificate")?;
    if expected_account_uid.is_some_and(|account_uid| !peer.subject.matches_account(account_uid)) {
        bail!("Xiaomi AccountPair peer belongs to a different account");
    }

    let transcript = transcript(sender_public, receiver_public)?;
    let verifying_key = P256VerifyingKey::from_sec1_bytes(&peer.public_key)
        .context("parse Xiaomi AccountPair certificate public key")?;
    let signature = P256Signature::from_der(&credential.transcript_signature_der)
        .context("parse Xiaomi AccountPair transcript signature")?;
    verifying_key
        .verify(&transcript, &signature)
        .map_err(|_| anyhow!("Xiaomi AccountPair transcript signature verification failed"))?;
    Ok(peer)
}

fn transcript(sender_public: &[u8], receiver_public: &[u8]) -> anyhow::Result<Vec<u8>> {
    validate_public_key_bytes(sender_public)?;
    validate_public_key_bytes(receiver_public)?;
    let mut transcript = Vec::with_capacity(sender_public.len() + receiver_public.len());
    transcript.extend_from_slice(sender_public);
    transcript.extend_from_slice(receiver_public);
    Ok(transcript)
}

fn build_client_notify(
    client_random: &[u8; HANDSHAKE_RANDOM_LEN],
    client_public: &[u8],
) -> anyhow::Result<AccountClientNotify> {
    validate_public_key_bytes(client_public)?;
    Ok(AccountClientNotify {
        supported: Some(SupportedCipherSuites {
            version: CIPHER_SUITE_VERSION,
            random: client_random.to_vec(),
            supported_cipher: ACCOUNT_PAIR_CIPHER,
            supported_protocol: ACCOUNT_PAIR_PROTOCOL_BASE,
            public_keys: vec![GenericPublicKey {
                key_type: PUBLIC_KEY_EC_P256,
                public_key: client_public.to_vec(),
                extra: Vec::new(),
            }],
        }),
        capacity: Some(SupportedCapacity { supported: true }),
        ext: Some(AuthExtParam { supported: true }),
    })
}

fn decode_server_notify(
    data: &[u8],
) -> anyhow::Result<(AccountServerNotify, [u8; HANDSHAKE_RANDOM_LEN], Vec<u8>)> {
    let payload = parse_account_pair(data, AccountPairMessageType::ServerNotify)?;
    let bytes = match payload {
        account_pair_frame_proto::Payload::ServerNotify(bytes) => bytes,
        _ => unreachable!(),
    };
    validate_wire_fields(
        &bytes,
        &[
            FieldRule::singular(1, WireType::LengthDelimited),
            FieldRule::singular(2, WireType::LengthDelimited),
            FieldRule::singular(3, WireType::LengthDelimited),
            FieldRule::singular(4, WireType::LengthDelimited),
        ],
        "AccountServerNotifyFrame",
    )?;
    let notify = AccountServerNotify::decode(bytes.as_slice())
        .context("decode Xiaomi AccountServerNotifyFrame")?;
    validate_baseline_extension(notify.capacity.as_ref(), notify.ext.as_ref())?;
    let selected = notify
        .selected
        .as_ref()
        .ok_or_else(|| anyhow!("AccountPair server notify is missing cipher selection"))?;
    let (server_random, server_public) = validate_selected_suite(selected)?;
    Ok((notify, server_random, server_public))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountPairPeerProbePhase {
    NotStarted,
    WaitServerNotify,
    Complete,
    Failed,
}

/// Read-only first-flight AccountPair probe used to inspect a real peer's
/// certificate before the Linux endpoint has obtained its own level-3 leaf.
///
/// The probe still authenticates the peer certificate chain and ephemeral
/// transcript against the locally fetched Xiaomi level-2 certificate. It does
/// not send `ClientFinished`, does not claim same-account authentication, and
/// never exposes decrypted certificate bytes. Production connections must use
/// [`AccountPairClient`] and complete the full mutual handshake.
pub struct AccountPairPeerProbe {
    phase: AccountPairPeerProbePhase,
    level2_der: Vec<u8>,
    key_pair: KeyPair,
    client_random: [u8; HANDSHAKE_RANDOM_LEN],
    peer: Option<VerifiedXiaomiPeer>,
}

impl AccountPairPeerProbe {
    pub fn new(identity_with_level2: &DeviceIdentity) -> anyhow::Result<Self> {
        let mut random = [0u8; HANDSHAKE_RANDOM_LEN];
        OsRng.fill_bytes(&mut random);
        Self::with_material(identity_with_level2, KeyPair::generate(), random)
    }

    fn with_material(
        identity_with_level2: &DeviceIdentity,
        key_pair: KeyPair,
        client_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        Ok(Self {
            phase: AccountPairPeerProbePhase::NotStarted,
            level2_der: identity_with_level2.level2_certificate_der()?,
            key_pair,
            client_random,
            peer: None,
        })
    }

    #[cfg(test)]
    fn new_with_material(
        identity_with_level2: &DeviceIdentity,
        key_pair: KeyPair,
        client_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        Self::with_material(identity_with_level2, key_pair, client_random)
    }

    pub fn phase(&self) -> AccountPairPeerProbePhase {
        self.phase
    }

    pub fn start(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != AccountPairPeerProbePhase::NotStarted {
            bail!("Xiaomi AccountPair peer probe was already started");
        }
        let notify = build_client_notify(&self.client_random, &self.key_pair.public_key_bytes())?;
        self.phase = AccountPairPeerProbePhase::WaitServerNotify;
        encode_account_pair(
            AccountPairMessageType::ClientNotify,
            account_pair_frame_proto::Payload::ClientNotify(notify.encode_to_vec()),
        )
    }

    pub fn handle_server_notify(&mut self, data: &[u8]) -> anyhow::Result<&VerifiedXiaomiPeer> {
        if self.phase != AccountPairPeerProbePhase::WaitServerNotify {
            bail!(
                "unexpected AccountPair server-notify in peer-probe phase {:?}",
                self.phase
            );
        }
        let result = self.handle_server_notify_inner(data);
        if result.is_err() {
            self.phase = AccountPairPeerProbePhase::Failed;
            self.peer = None;
        }
        result?;
        self.peer
            .as_ref()
            .ok_or_else(|| anyhow!("Xiaomi AccountPair peer probe completed without a peer"))
    }

    fn handle_server_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let (notify, _server_random, server_public) = decode_server_notify(data)?;
        let client_public = self.key_pair.public_key_bytes();
        let raw_shared = self.key_pair.derive_shared_secret(&server_public)?;
        let peer = verify_encrypted_peer_credential(
            &self.level2_der,
            None,
            &notify.encrypted_credential,
            &raw_shared,
            &server_public,
            &client_public,
        )?;
        self.peer = Some(peer);
        self.phase = AccountPairPeerProbePhase::Complete;
        Ok(())
    }

    pub fn peer(&self) -> Option<&VerifiedXiaomiPeer> {
        (self.phase == AccountPairPeerProbePhase::Complete)
            .then_some(self.peer.as_ref())
            .flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountPairClientPhase {
    NotStarted,
    WaitServerNotify,
    ReadyClientFinished,
    WaitServerFinished,
    Complete,
    Failed,
}

/// Same-account AccountPair client. It contains key material and therefore has
/// no `Debug` implementation.
pub struct AccountPairClient {
    phase: AccountPairClientPhase,
    credential: LocalAccountCredential,
    key_pair: KeyPair,
    client_random: [u8; HANDSHAKE_RANDOM_LEN],
    server_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    server_public: Option<Vec<u8>>,
    raw_shared: Option<[u8; 32]>,
    auth_key: Option<[u8; SESSION_KEY_LEN]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    encrypted_client_credential: Option<Vec<u8>>,
    local_private_data: Vec<u8>,
    peer_private_data: Option<Vec<u8>>,
    peer: Option<VerifiedXiaomiPeer>,
}

impl AccountPairClient {
    pub fn new(identity: DeviceIdentity, private_data: Vec<u8>) -> anyhow::Result<Self> {
        let mut random = [0u8; HANDSHAKE_RANDOM_LEN];
        OsRng.fill_bytes(&mut random);
        Self::with_material(identity, private_data, KeyPair::generate(), random)
    }

    fn with_material(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        client_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        validate_private_data(&private_data)?;
        Ok(Self {
            phase: AccountPairClientPhase::NotStarted,
            credential: LocalAccountCredential::new(identity)?,
            key_pair,
            client_random,
            server_random: None,
            server_public: None,
            raw_shared: None,
            auth_key: None,
            session_key: None,
            encrypted_client_credential: None,
            local_private_data: private_data,
            peer_private_data: None,
            peer: None,
        })
    }

    #[cfg(test)]
    fn new_with_material(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        client_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        Self::with_material(identity, private_data, key_pair, client_random)
    }

    pub fn phase(&self) -> AccountPairClientPhase {
        self.phase
    }

    pub fn start(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != AccountPairClientPhase::NotStarted {
            bail!("Xiaomi AccountPair client was already started");
        }
        let notify = build_client_notify(&self.client_random, &self.key_pair.public_key_bytes())?;
        self.phase = AccountPairClientPhase::WaitServerNotify;
        encode_account_pair(
            AccountPairMessageType::ClientNotify,
            account_pair_frame_proto::Payload::ClientNotify(notify.encode_to_vec()),
        )
    }

    pub fn handle_server_notify(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.phase != AccountPairClientPhase::WaitServerNotify {
            bail!(
                "unexpected AccountPair server-notify in phase {:?}",
                self.phase
            );
        }
        let result = self.handle_server_notify_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_server_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let (notify, server_random, server_public) = decode_server_notify(data)?;
        let raw_shared = self.key_pair.derive_shared_secret(&server_public)?;
        let peer = self.credential.verify_encrypted_peer_credential(
            &notify.encrypted_credential,
            &raw_shared,
            &server_public,
            &self.key_pair.public_key_bytes(),
        )?;
        let encrypted_client_credential = self.credential.build_encrypted_credential(
            &raw_shared,
            &self.key_pair.public_key_bytes(),
            &server_public,
        )?;
        let auth_key =
            derive_account_pair_d2d_key(&raw_shared, &self.client_random, &server_random)?;

        self.server_random = Some(server_random);
        self.server_public = Some(server_public);
        self.raw_shared = Some(raw_shared);
        self.auth_key = Some(auth_key);
        self.encrypted_client_credential = Some(encrypted_client_credential);
        self.peer = Some(peer);
        self.phase = AccountPairClientPhase::ReadyClientFinished;
        Ok(())
    }

    pub fn build_client_finished(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != AccountPairClientPhase::ReadyClientFinished {
            bail!("AccountPair client is not ready to send client-finished");
        }
        let auth_key = self
            .auth_key
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair authentication key is missing"))?;
        let encrypted_private_data = encrypt_optional(auth_key, &self.local_private_data)?;
        let encrypted_credential = self
            .encrypted_client_credential
            .take()
            .ok_or_else(|| anyhow!("AccountPair client credential is missing"))?;
        let finished = AccountClientFinished {
            encrypted_credential,
            encrypted_private_data,
        };
        self.phase = AccountPairClientPhase::WaitServerFinished;
        encode_account_pair(
            AccountPairMessageType::ClientFinished,
            account_pair_frame_proto::Payload::ClientFinished(finished.encode_to_vec()),
        )
    }

    pub fn handle_server_finished(&mut self, data: &[u8]) -> anyhow::Result<()> {
        if self.phase != AccountPairClientPhase::WaitServerFinished {
            bail!(
                "unexpected AccountPair server-finished in phase {:?}",
                self.phase
            );
        }
        let result = self.handle_server_finished_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_server_finished_inner(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let payload = parse_account_pair(data, AccountPairMessageType::ServerFinished)?;
        let bytes = match payload {
            account_pair_frame_proto::Payload::ServerFinished(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
            ],
            "AccountServerFinishedFrame",
        )?;
        let finished = AccountServerFinished::decode(bytes.as_slice())
            .context("decode Xiaomi AccountServerFinishedFrame")?;
        let auth_key = self
            .auth_key
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair authentication key is missing"))?;
        let raw_shared = self
            .raw_shared
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair raw secret is missing"))?;
        let server_public = self
            .server_public
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair server public key is missing"))?;
        let confirmation = aes_gcm_decrypt(auth_key, &finished.encrypted_confirmation)
            .context("authenticate Xiaomi AccountPair server confirmation")?;
        let mut expected = Vec::with_capacity(raw_shared.len() + server_public.len());
        expected.extend_from_slice(raw_shared);
        expected.extend_from_slice(server_public);
        if confirmation != expected {
            bail!("Xiaomi AccountPair server confirmation does not match transcript");
        }
        let peer_private_data = decrypt_optional(auth_key, &finished.encrypted_private_data)?;
        // Xiaomi exposes the same first-HKDF key used above as AuthResult.
        // The second AccountPair HKDF is an optional ticket key, not D2D data.
        let session_key = *auth_key;
        self.auth_key = None;
        self.session_key = Some(session_key);
        self.peer_private_data = Some(peer_private_data);
        self.phase = AccountPairClientPhase::Complete;
        Ok(())
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AccountPairClientPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    pub fn peer(&self) -> Option<&VerifiedXiaomiPeer> {
        (self.phase == AccountPairClientPhase::Complete)
            .then_some(self.peer.as_ref())
            .flatten()
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == AccountPairClientPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
            .flatten()
    }

    fn fail(&mut self) {
        self.phase = AccountPairClientPhase::Failed;
        self.server_random = None;
        self.server_public = None;
        self.raw_shared = None;
        self.auth_key = None;
        self.session_key = None;
        self.encrypted_client_credential = None;
        self.peer_private_data = None;
        self.peer = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountPairServerPhase {
    WaitClientNotify,
    WaitClientFinished,
    Complete,
    Failed,
}

/// Same-account AccountPair server, primarily used by the inbound NetBus path
/// and protocol round-trip tests. It contains key material and has no `Debug`.
pub struct AccountPairServer {
    phase: AccountPairServerPhase,
    credential: LocalAccountCredential,
    key_pair: KeyPair,
    server_random: [u8; HANDSHAKE_RANDOM_LEN],
    client_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    client_public: Option<Vec<u8>>,
    raw_shared: Option<[u8; 32]>,
    auth_key: Option<[u8; SESSION_KEY_LEN]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
    local_private_data: Vec<u8>,
    peer_private_data: Option<Vec<u8>>,
    peer: Option<VerifiedXiaomiPeer>,
}

impl AccountPairServer {
    pub fn new(identity: DeviceIdentity, private_data: Vec<u8>) -> anyhow::Result<Self> {
        let mut random = [0u8; HANDSHAKE_RANDOM_LEN];
        OsRng.fill_bytes(&mut random);
        Self::with_material(identity, private_data, KeyPair::generate(), random)
    }

    fn with_material(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        server_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        validate_private_data(&private_data)?;
        Ok(Self {
            phase: AccountPairServerPhase::WaitClientNotify,
            credential: LocalAccountCredential::new(identity)?,
            key_pair,
            server_random,
            client_random: None,
            client_public: None,
            raw_shared: None,
            auth_key: None,
            session_key: None,
            local_private_data: private_data,
            peer_private_data: None,
            peer: None,
        })
    }

    #[cfg(test)]
    fn new_with_material(
        identity: DeviceIdentity,
        private_data: Vec<u8>,
        key_pair: KeyPair,
        server_random: [u8; HANDSHAKE_RANDOM_LEN],
    ) -> anyhow::Result<Self> {
        Self::with_material(identity, private_data, key_pair, server_random)
    }

    pub fn phase(&self) -> AccountPairServerPhase {
        self.phase
    }

    pub fn handle_client_notify(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != AccountPairServerPhase::WaitClientNotify {
            bail!(
                "unexpected AccountPair client-notify in phase {:?}",
                self.phase
            );
        }
        let result = self.handle_client_notify_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_client_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_account_pair(data, AccountPairMessageType::ClientNotify)?;
        let bytes = match payload {
            account_pair_frame_proto::Payload::ClientNotify(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
                FieldRule::singular(3, WireType::LengthDelimited),
            ],
            "AccountClientNotifyFrame",
        )?;
        let notify = AccountClientNotify::decode(bytes.as_slice())
            .context("decode Xiaomi AccountClientNotifyFrame")?;
        validate_baseline_extension(notify.capacity.as_ref(), notify.ext.as_ref())?;
        let supported = notify
            .supported
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair client notify is missing cipher offer"))?;
        let (client_random, client_public) = validate_supported_suite(supported)?;
        let raw_shared = self.key_pair.derive_shared_secret(&client_public)?;
        let server_public = self.key_pair.public_key_bytes();
        let encrypted_credential = self.credential.build_encrypted_credential(
            &raw_shared,
            &server_public,
            &client_public,
        )?;
        let auth_key =
            derive_account_pair_d2d_key(&raw_shared, &client_random, &self.server_random)?;

        self.client_random = Some(client_random);
        self.client_public = Some(client_public);
        self.raw_shared = Some(raw_shared);
        self.auth_key = Some(auth_key);
        self.phase = AccountPairServerPhase::WaitClientFinished;

        let notify = AccountServerNotify {
            selected: Some(SelectedCipherSuite {
                version: CIPHER_SUITE_VERSION,
                random: self.server_random.to_vec(),
                selected_protocol: ACCOUNT_PAIR_PROTOCOL_BASE,
                selected_cipher: ACCOUNT_PAIR_CIPHER,
                public_key: Some(GenericPublicKey {
                    key_type: PUBLIC_KEY_EC_P256,
                    public_key: server_public,
                    extra: Vec::new(),
                }),
            }),
            encrypted_credential,
            capacity: Some(SupportedCapacity { supported: true }),
            ext: Some(AuthExtParam { supported: true }),
        };
        encode_account_pair(
            AccountPairMessageType::ServerNotify,
            account_pair_frame_proto::Payload::ServerNotify(notify.encode_to_vec()),
        )
    }

    pub fn handle_client_finished(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != AccountPairServerPhase::WaitClientFinished {
            bail!(
                "unexpected AccountPair client-finished in phase {:?}",
                self.phase
            );
        }
        let result = self.handle_client_finished_inner(data);
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn handle_client_finished_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_account_pair(data, AccountPairMessageType::ClientFinished)?;
        let bytes = match payload {
            account_pair_frame_proto::Payload::ClientFinished(bytes) => bytes,
            _ => unreachable!(),
        };
        validate_wire_fields(
            &bytes,
            &[
                FieldRule::singular(1, WireType::LengthDelimited),
                FieldRule::singular(2, WireType::LengthDelimited),
            ],
            "AccountClientFinishedFrame",
        )?;
        let finished = AccountClientFinished::decode(bytes.as_slice())
            .context("decode Xiaomi AccountClientFinishedFrame")?;
        let raw_shared = self
            .raw_shared
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair raw secret is missing"))?;
        let client_public = self
            .client_public
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair client public key is missing"))?;
        let server_public = self.key_pair.public_key_bytes();
        let peer = self.credential.verify_encrypted_peer_credential(
            &finished.encrypted_credential,
            raw_shared,
            client_public,
            &server_public,
        )?;
        let auth_key = self
            .auth_key
            .as_ref()
            .ok_or_else(|| anyhow!("AccountPair authentication key is missing"))?;
        let peer_private_data = decrypt_optional(auth_key, &finished.encrypted_private_data)?;

        let mut confirmation = Vec::with_capacity(raw_shared.len() + server_public.len());
        confirmation.extend_from_slice(raw_shared);
        confirmation.extend_from_slice(&server_public);
        let encrypted_confirmation = aes_gcm_encrypt(auth_key, &confirmation)?;
        let encrypted_private_data = encrypt_optional(auth_key, &self.local_private_data)?;
        // The native AuthResult returns this first-HKDF key unchanged. The
        // second AccountPair HKDF belongs to ticket resumption only.
        let session_key = *auth_key;

        self.auth_key = None;
        self.session_key = Some(session_key);
        self.peer_private_data = Some(peer_private_data);
        self.peer = Some(peer);
        self.phase = AccountPairServerPhase::Complete;

        let finished = AccountServerFinished {
            encrypted_confirmation,
            encrypted_private_data,
        };
        encode_account_pair(
            AccountPairMessageType::ServerFinished,
            account_pair_frame_proto::Payload::ServerFinished(finished.encode_to_vec()),
        )
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        (self.phase == AccountPairServerPhase::Complete)
            .then_some(self.session_key.as_ref())
            .flatten()
    }

    pub fn peer(&self) -> Option<&VerifiedXiaomiPeer> {
        (self.phase == AccountPairServerPhase::Complete)
            .then_some(self.peer.as_ref())
            .flatten()
    }

    pub fn peer_private_data(&self) -> Option<&[u8]> {
        (self.phase == AccountPairServerPhase::Complete)
            .then_some(self.peer_private_data.as_deref())
            .flatten()
    }

    fn fail(&mut self) {
        self.phase = AccountPairServerPhase::Failed;
        self.client_random = None;
        self.client_public = None;
        self.raw_shared = None;
        self.auth_key = None;
        self.session_key = None;
        self.peer_private_data = None;
        self.peer = None;
    }
}

fn validate_private_data(data: &[u8]) -> anyhow::Result<()> {
    if data.len() > MAX_PRIVATE_DATA_LEN {
        bail!("Xiaomi AccountPair private data is too large");
    }
    Ok(())
}

fn derive_account_pair_key(
    salt: &[u8; 32],
    raw_shared: &[u8; 32],
    client_random: &[u8; HANDSHAKE_RANDOM_LEN],
    server_random: &[u8; HANDSHAKE_RANDOM_LEN],
) -> anyhow::Result<[u8; SESSION_KEY_LEN]> {
    // Xiaomi keeps the random ordering stable across roles: client first,
    // server second. The native client builds +0x260 || +0x248, while the
    // native server builds +0x248 || +0x260; both resolve to this ordering.
    let mut info = [0u8; HANDSHAKE_RANDOM_LEN * 2];
    info[..HANDSHAKE_RANDOM_LEN].copy_from_slice(client_random);
    info[HANDSHAKE_RANDOM_LEN..].copy_from_slice(server_random);
    let output = hkdf_sha256(salt, raw_shared, &info, SESSION_KEY_LEN)?;
    let mut key = [0u8; SESSION_KEY_LEN];
    key.copy_from_slice(&output);
    Ok(key)
}

pub(crate) fn derive_account_pair_d2d_key(
    raw_shared: &[u8; 32],
    client_random: &[u8; HANDSHAKE_RANDOM_LEN],
    server_random: &[u8; HANDSHAKE_RANDOM_LEN],
) -> anyhow::Result<[u8; SESSION_KEY_LEN]> {
    derive_account_pair_key(
        &ACCOUNT_PAIR_D2D_HKDF_SALT,
        raw_shared,
        client_random,
        server_random,
    )
}

#[cfg(test)]
fn derive_account_pair_ticket_key(
    raw_shared: &[u8; 32],
    client_random: &[u8; HANDSHAKE_RANDOM_LEN],
    server_random: &[u8; HANDSHAKE_RANDOM_LEN],
) -> anyhow::Result<[u8; SESSION_KEY_LEN]> {
    derive_account_pair_key(
        &ACCOUNT_PAIR_TICKET_HKDF_SALT,
        raw_shared,
        client_random,
        server_random,
    )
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
        bail!("Xiaomi AccountPair encrypted private data is too large");
    }
    let clear =
        aes_gcm_decrypt(key, encrypted).context("authenticate Xiaomi AccountPair private data")?;
    validate_private_data(&clear)?;
    Ok(clear)
}

fn validate_baseline_extension(
    _capacity: Option<&SupportedCapacity>,
    _ext: Option<&AuthExtParam>,
) -> anyhow::Result<()> {
    // Xiaomi's native MakeSupportedCapacity and MakeAuthExtParam paths emit
    // field 1 as true. These bits advertise peer support; they do not activate
    // an extension on their own. Unknown protobuf fields and non-empty extension
    // credentials are still rejected at the structures where they are used.
    Ok(())
}

fn validate_supported_suite(
    supported: &SupportedCipherSuites,
) -> anyhow::Result<([u8; HANDSHAKE_RANDOM_LEN], Vec<u8>)> {
    if supported.version != CIPHER_SUITE_VERSION {
        bail!(
            "unsupported AccountPair cipher-suite version {}",
            supported.version
        );
    }
    if supported.supported_cipher & ACCOUNT_PAIR_CIPHER == 0 {
        bail!(
            "AccountPair offer has no supported cipher bit ({:#x})",
            supported.supported_cipher
        );
    }
    if supported.supported_protocol & ACCOUNT_PAIR_PROTOCOL_BASE == 0 {
        bail!(
            "AccountPair offer has no supported protocol bit ({:#x})",
            supported.supported_protocol
        );
    }
    let random = supported
        .random
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("AccountPair client random must be 32 bytes"))?;
    let key = supported
        .public_keys
        .iter()
        .find(|key| key.key_type == PUBLIC_KEY_EC_P256)
        .ok_or_else(|| anyhow!("AccountPair client did not offer P-256"))?;
    validate_public_key_bytes(&key.public_key)?;
    Ok((random, key.public_key.clone()))
}

fn validate_selected_suite(
    selected: &SelectedCipherSuite,
) -> anyhow::Result<([u8; HANDSHAKE_RANDOM_LEN], Vec<u8>)> {
    if selected.version != CIPHER_SUITE_VERSION {
        bail!(
            "unsupported AccountPair cipher-suite version {}",
            selected.version
        );
    }
    if selected.selected_cipher != ACCOUNT_PAIR_CIPHER {
        bail!(
            "server selected unsupported AccountPair cipher {}",
            selected.selected_cipher
        );
    }
    if selected.selected_protocol != ACCOUNT_PAIR_PROTOCOL_BASE {
        bail!(
            "server selected unsupported AccountPair protocol {:#x}",
            selected.selected_protocol
        );
    }
    let random = selected
        .random
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("AccountPair server random must be 32 bytes"))?;
    let key = selected
        .public_key
        .as_ref()
        .ok_or_else(|| anyhow!("AccountPair server selection is missing P-256 key"))?;
    if key.key_type != PUBLIC_KEY_EC_P256 {
        bail!("unsupported AccountPair server public-key container");
    }
    validate_public_key_bytes(&key.public_key)?;
    Ok((random, key.public_key.clone()))
}

fn encode_account_pair(
    message_type: AccountPairMessageType,
    payload: account_pair_frame_proto::Payload,
) -> anyhow::Result<Vec<u8>> {
    let inner = AccountPairFrameProto {
        message_type: message_type as i32,
        payload: Some(payload),
    }
    .encode_to_vec();
    HandshakeFrame::encode_payload(
        SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
        HandshakeMessageType::AccountPair,
        ACCOUNT_PAIR_PAYLOAD_FIELD,
        inner,
    )
}

fn parse_account_pair(
    data: &[u8],
    expected: AccountPairMessageType,
) -> anyhow::Result<account_pair_frame_proto::Payload> {
    if data.is_empty() || data.len() > MAX_ACCOUNT_PAIR_FRAME_LEN {
        bail!("Xiaomi AccountPair frame length is invalid");
    }
    let outer = HandshakeFrame::parse(data)?;
    if outer.handshake_type != SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE {
        bail!(
            "unexpected AccountPair handshake type {}",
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
    if outer.msg_type != HandshakeMessageType::AccountPair
        || outer.payload_field != ACCOUNT_PAIR_PAYLOAD_FIELD
    {
        bail!("unexpected Xiaomi AccountPair outer envelope");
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
        "AccountPairFrame",
    )?;
    let frame = AccountPairFrameProto::decode(outer.payload.as_slice())
        .context("decode Xiaomi AccountPairFrame")?;
    let actual = AccountPairMessageType::try_from(frame.message_type).map_err(|_| {
        anyhow!(
            "unknown Xiaomi AccountPair message type {}",
            frame.message_type
        )
    })?;
    if actual != expected {
        bail!(
            "unexpected Xiaomi AccountPair message {:?}, expected {:?}",
            actual,
            expected
        );
    }
    let payload = frame
        .payload
        .ok_or_else(|| anyhow!("Xiaomi AccountPairFrame is missing payload"))?;
    let payload_type = match &payload {
        account_pair_frame_proto::Payload::ClientNotify(_) => AccountPairMessageType::ClientNotify,
        account_pair_frame_proto::Payload::ServerNotify(_) => AccountPairMessageType::ServerNotify,
        account_pair_frame_proto::Payload::ClientFinished(_) => {
            AccountPairMessageType::ClientFinished
        }
        account_pair_frame_proto::Payload::ServerFinished(_) => {
            AccountPairMessageType::ServerFinished
        }
    };
    if payload_type != actual {
        bail!("Xiaomi AccountPair discriminator does not match payload");
    }
    Ok(payload)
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

/// Enforce wire-type and duplicate-singular checks on known protobuf tags
/// while ignoring unknown forward-compatible tags.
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
                bail!("{label} field {field_number} has the wrong protobuf wire type");
            }
            if seen[index] && !rule.repeated {
                bail!("{label} contains duplicate protobuf field {field_number}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::identity::x509::{
        encode_pem_certificate,
        test_support::{make_certificate, private_key},
        XiaomiCertificateSubject,
    };
    use p256::ecdsa::SigningKey;

    struct TestAccounts {
        client: DeviceIdentity,
        server: DeviceIdentity,
        outsider: DeviceIdentity,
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
            outsider: identity("other_user", "other_phone", 4, &level2_key, &level2_der, 4),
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

    fn pair(value: u8) -> KeyPair {
        let mut scalar = [0u8; 32];
        scalar[31] = value;
        KeyPair::from_private_bytes(&scalar).unwrap()
    }

    #[test]
    fn account_pair_d2d_and_ticket_hkdf_keys_match_native_vectors() {
        let raw_shared = [0x11; 32];
        let client_random = [0x22; HANDSHAKE_RANDOM_LEN];
        let server_random = [0x33; HANDSHAKE_RANDOM_LEN];
        let d2d = derive_account_pair_d2d_key(&raw_shared, &client_random, &server_random).unwrap();
        let ticket =
            derive_account_pair_ticket_key(&raw_shared, &client_random, &server_random).unwrap();

        assert_eq!(
            hex::encode(d2d),
            "eca24f79b6a37262df9097f7fd882dcd17f28931e8375ea6ea8e9c11bd56d71a"
        );
        assert_eq!(
            hex::encode(ticket),
            "6c93046492b8fcff5f0fec6fb4149a70bf0883ea60cf0e1fc6e5defea416fa9e"
        );
        assert_ne!(d2d, ticket);
    }

    fn roundtrip(
        client_identity: DeviceIdentity,
        server_identity: DeviceIdentity,
    ) -> (AccountPairClient, AccountPairServer, Vec<u8>) {
        let mut client = AccountPairClient::new_with_material(
            client_identity,
            b"client-private-data".to_vec(),
            pair(10),
            [0x11; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            server_identity,
            b"server-private-data".to_vec(),
            pair(11),
            [0x22; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let client_notify = client.start().unwrap();
        let server_notify = server.handle_client_notify(&client_notify).unwrap();
        client.handle_server_notify(&server_notify).unwrap();
        let client_finished = client.build_client_finished().unwrap();
        let server_finished = server.handle_client_finished(&client_finished).unwrap();
        (client, server, server_finished)
    }

    #[test]
    fn exact_outer_account_pair_discriminators() {
        let accounts = test_accounts();
        let mut client = AccountPairClient::new_with_material(
            accounts.client,
            Vec::new(),
            pair(8),
            [0x33; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let bytes = client.start().unwrap();
        let outer = HandshakeFrame::parse(&bytes).unwrap();
        assert_eq!(outer.handshake_type, 2);
        assert_eq!(outer.msg_type, HandshakeMessageType::AccountPair);
        assert_eq!(outer.payload_field, 6);
        let inner = AccountPairFrameProto::decode(outer.payload.as_slice()).unwrap();
        assert_eq!(
            inner.message_type,
            AccountPairMessageType::ClientNotify as i32
        );
        assert!(matches!(
            inner.payload,
            Some(account_pair_frame_proto::Payload::ClientNotify(_))
        ));
    }

    #[test]
    fn peer_probe_authenticates_server_without_local_level3_certificate() {
        let accounts = test_accounts();
        let mut level2_only = accounts.client;
        level2_only.level3_cert_pem = None;
        let mut probe = AccountPairPeerProbe::new_with_material(
            &level2_only,
            pair(20),
            [0x44; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            accounts.server,
            Vec::new(),
            pair(21),
            [0x55; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();

        let client_notify = probe.start().unwrap();
        let server_notify = server.handle_client_notify(&client_notify).unwrap();
        let peer = probe.handle_server_notify(&server_notify).unwrap().clone();

        assert_eq!(probe.phase(), AccountPairPeerProbePhase::Complete);
        assert_eq!(peer.subject.did, "xiaomi_phone");
        assert!(peer.subject.matches_account("same_user"));
    }

    #[test]
    fn deterministic_same_account_roundtrip_authenticates_both_peers() {
        let accounts = test_accounts();
        let (mut client, server, server_finished) = roundtrip(accounts.client, accounts.server);
        client.handle_server_finished(&server_finished).unwrap();

        assert_eq!(client.phase(), AccountPairClientPhase::Complete);
        assert_eq!(server.phase(), AccountPairServerPhase::Complete);
        assert_eq!(client.session_key(), server.session_key());
        assert_eq!(client.peer().unwrap().subject.did, "xiaomi_phone");
        assert_eq!(server.peer().unwrap().subject.did, "linux_pc");
        assert_eq!(
            client.peer_private_data(),
            Some(&b"server-private-data"[..])
        );
        assert_eq!(
            server.peer_private_data(),
            Some(&b"client-private-data"[..])
        );
    }

    #[test]
    fn different_account_is_rejected_before_client_finished() {
        let accounts = test_accounts();
        let mut client = AccountPairClient::new_with_material(
            accounts.client,
            Vec::new(),
            pair(12),
            [1; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            accounts.outsider,
            Vec::new(),
            pair(13),
            [2; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let first = client.start().unwrap();
        let second = server.handle_client_notify(&first).unwrap();
        assert!(client.handle_server_notify(&second).is_err());
        assert_eq!(client.phase(), AccountPairClientPhase::Failed);
    }

    #[test]
    fn transcript_signature_tamper_is_rejected() {
        let accounts = test_accounts();
        let mut client = AccountPairClient::new_with_material(
            accounts.client,
            Vec::new(),
            pair(14),
            [3; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            accounts.server,
            Vec::new(),
            pair(15),
            [4; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let first = client.start().unwrap();
        let second = server.handle_client_notify(&first).unwrap();
        let outer = HandshakeFrame::parse(&second).unwrap();
        let inner = AccountPairFrameProto::decode(outer.payload.as_slice()).unwrap();
        let bytes = match inner.payload.unwrap() {
            account_pair_frame_proto::Payload::ServerNotify(bytes) => bytes,
            _ => panic!("wrong payload"),
        };
        let mut notify = AccountServerNotify::decode(bytes.as_slice()).unwrap();
        let raw = client
            .key_pair
            .derive_shared_secret(
                &notify
                    .selected
                    .as_ref()
                    .unwrap()
                    .public_key
                    .as_ref()
                    .unwrap()
                    .public_key,
            )
            .unwrap();
        let clear = aes_gcm_decrypt(&raw, &notify.encrypted_credential).unwrap();
        let mut credential = AccountCredMessage::decode(clear.as_slice()).unwrap();
        credential.transcript_signature_der[5] ^= 1;
        notify.encrypted_credential = aes_gcm_encrypt(&raw, &credential.encode_to_vec()).unwrap();
        let tampered = encode_account_pair(
            AccountPairMessageType::ServerNotify,
            account_pair_frame_proto::Payload::ServerNotify(notify.encode_to_vec()),
        )
        .unwrap();
        assert!(client.handle_server_notify(&tampered).is_err());
    }

    #[test]
    fn certificate_tamper_is_rejected() {
        let accounts = test_accounts();
        let mut client = AccountPairClient::new_with_material(
            accounts.client,
            Vec::new(),
            pair(16),
            [5; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            accounts.server,
            Vec::new(),
            pair(17),
            [6; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let first = client.start().unwrap();
        let second = server.handle_client_notify(&first).unwrap();
        let outer = HandshakeFrame::parse(&second).unwrap();
        let inner = AccountPairFrameProto::decode(outer.payload.as_slice()).unwrap();
        let bytes = match inner.payload.unwrap() {
            account_pair_frame_proto::Payload::ServerNotify(bytes) => bytes,
            _ => panic!("wrong payload"),
        };
        let mut notify = AccountServerNotify::decode(bytes.as_slice()).unwrap();
        let server_public = notify
            .selected
            .as_ref()
            .unwrap()
            .public_key
            .as_ref()
            .unwrap()
            .public_key
            .clone();
        let raw = client
            .key_pair
            .derive_shared_secret(&server_public)
            .unwrap();
        let clear = aes_gcm_decrypt(&raw, &notify.encrypted_credential).unwrap();
        let mut credential = AccountCredMessage::decode(clear.as_slice()).unwrap();
        let last = credential.leaf_certificate_der.len() - 1;
        credential.leaf_certificate_der[last] ^= 1;
        notify.encrypted_credential = aes_gcm_encrypt(&raw, &credential.encode_to_vec()).unwrap();
        let tampered = encode_account_pair(
            AccountPairMessageType::ServerNotify,
            account_pair_frame_proto::Payload::ServerNotify(notify.encode_to_vec()),
        )
        .unwrap();
        assert!(client.handle_server_notify(&tampered).is_err());
    }

    #[test]
    fn gcm_tamper_and_wrong_outer_type_are_rejected() {
        let accounts = test_accounts();
        let (mut client, _server, server_finished) =
            roundtrip(accounts.client.clone(), accounts.server.clone());
        let outer = HandshakeFrame::parse(&server_finished).unwrap();
        let inner = AccountPairFrameProto::decode(outer.payload.as_slice()).unwrap();
        let bytes = match inner.payload.unwrap() {
            account_pair_frame_proto::Payload::ServerFinished(bytes) => bytes,
            _ => panic!("wrong payload"),
        };
        let mut finished = AccountServerFinished::decode(bytes.as_slice()).unwrap();
        let last = finished.encrypted_confirmation.len() - 1;
        finished.encrypted_confirmation[last] ^= 1;
        let tampered = encode_account_pair(
            AccountPairMessageType::ServerFinished,
            account_pair_frame_proto::Payload::ServerFinished(finished.encode_to_vec()),
        )
        .unwrap();
        assert!(client.handle_server_finished(&tampered).is_err());

        let mut client = AccountPairClient::new_with_material(
            accounts.client,
            Vec::new(),
            pair(18),
            [7; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let mut server = AccountPairServer::new_with_material(
            accounts.server,
            Vec::new(),
            pair(19),
            [8; HANDSHAKE_RANDOM_LEN],
        )
        .unwrap();
        let first = client.start().unwrap();
        let second = server.handle_client_notify(&first).unwrap();
        let parsed = HandshakeFrame::parse(&second).unwrap();
        let wrong_type =
            HandshakeFrame::encode_payload(6, HandshakeMessageType::AccountPair, 6, parsed.payload)
                .unwrap();
        assert!(client.handle_server_notify(&wrong_type).is_err());
    }
}
