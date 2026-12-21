//! Xiaomi Lyra `device_auth_service` key-agreement handshake.
//!
//! This module implements the protobuf layout and the base (non-extended)
//! P-256 key-agreement path recovered from Xiaomi's continuity runtime.  It is
//! deliberately strict: a peer is not considered ready until the encrypted
//! server-finished marker has been authenticated with the derived session key.
//!
//! The wire flow is:
//!
//! ```text
//! client                                           server
//!   KeyAgree/CLIENT_NOTIFY  ---------------------->
//!                           <---------------------- KeyAgree/SERVER_NOTIFY
//!   KeyAgree/CLIENT_FINISHED --------------------->
//!                           <---------------------- KeyAgree/SERVER_FINISHED
//! ```
//!
//! `HandshakeFrame.type` is the handshake implementation type (`5` for
//! KeyAgree), while `HandshakeFrame.message_type` is `6` (`KEY_AGREE`).  These
//! two fields are distinct in Xiaomi's schema.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes128Gcm, Aes256Gcm, Nonce,
};
use anyhow::{anyhow, bail, Context};
use hmac::{Hmac, Mac};
use p256::{
    ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint, PublicKey as P256PublicKey,
    SecretKey as P256SecretKey,
};
use prost::{Enumeration, Message, Oneof};
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;

pub const KEY_AGREE_HANDSHAKE_TYPE: u32 = 5;
pub const KEY_AGREE_CIPHER: u32 = 2;
pub const KEY_AGREE_PROTOCOL_BASE: u32 = 0x20;
pub const PUBLIC_KEY_EC_P256: u32 = 1;
pub const CIPHER_SUITE_VERSION: u32 = 1;
pub const HANDSHAKE_RANDOM_LEN: usize = 32;
pub use crate::continuity::identity::x509::{validate_public_key_bytes, P256_PUBLIC_KEY_LEN};
pub const AES_GCM_NONCE_LEN: usize = 12;
pub const AES_GCM_TAG_LEN: usize = 16;

pub(crate) const SESSION_KEY_LEN: usize = 32;
const SERVER_FINISHED_MARKER: &[u8] = b"key agree handshake finished";
pub(crate) const SESSION_HKDF_SALT: [u8; 32] = [
    0x5e, 0xd5, 0xa3, 0xf8, 0x36, 0xf6, 0xb5, 0x4f, 0x7b, 0x1e, 0xfa, 0xd0, 0x27, 0x14, 0xd5, 0x17,
    0x7b, 0x8a, 0x1f, 0x0f, 0x19, 0xe3, 0x69, 0xcc, 0x0b, 0xe8, 0xd9, 0x8b, 0xa6, 0x29, 0x73, 0x17,
];

/// `HandshakeFrame.MessageType` from Xiaomi's protobuf schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum HandshakeMessageType {
    Unknown = 0,
    Alert = 1,
    PasskeyEntryPair = 2,
    NumericComparisonPair = 3,
    AccountPair = 4,
    Auth = 5,
    KeyAgree = 6,
}

/// `KeyAgreeFrame.MessageType` from Xiaomi's protobuf schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum KeyAgreeMessageType {
    Unknown = 0,
    ClientNotify = 1,
    ServerNotify = 2,
    ClientFinished = 3,
    ServerFinished = 4,
}

/// Public-key container shared by the key-agreement and auth protobufs.
#[derive(Clone, PartialEq, Message)]
pub struct GenericPublicKey {
    #[prost(uint32, tag = "1")]
    pub key_type: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub public_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub extra: Vec<u8>,
}

/// Cipher-suite offer carried by `KeyAgreeClientNotifyFrame.field_1`.
#[derive(Clone, PartialEq, Message)]
pub struct SupportedCipherSuites {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub random: Vec<u8>,
    /// Bit-mask of supported DeviceAuth protocols. Xiaomi's generated schema
    /// serializes this value on protobuf tag 3.
    #[prost(uint32, tag = "3")]
    pub supported_protocol: u32,
    /// Bit-mask of supported ciphers. Xiaomi's generated schema serializes
    /// this value on protobuf tag 4.
    #[prost(uint32, tag = "4")]
    pub supported_cipher: u32,
    #[prost(message, repeated, tag = "5")]
    pub public_keys: Vec<GenericPublicKey>,
}

/// Server selection carried by `KeyAgreeServerNotifyFrame.field_1`.
#[derive(Clone, PartialEq, Message)]
pub struct SelectedCipherSuite {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub random: Vec<u8>,
    #[prost(uint32, tag = "3")]
    pub selected_protocol: u32,
    #[prost(uint32, tag = "4")]
    pub selected_cipher: u32,
    #[prost(message, optional, tag = "5")]
    pub public_key: Option<GenericPublicKey>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeClientNotify {
    #[prost(message, optional, tag = "1")]
    pub supported: Option<SupportedCipherSuites>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeServerNotify {
    #[prost(message, optional, tag = "1")]
    pub selected: Option<SelectedCipherSuite>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeClientFinished {
    #[prost(message, optional, tag = "1")]
    pub public_key: Option<GenericPublicKey>,
    /// Used only by Xiaomi's extended/hash-offer mode.  Empty for protocol
    /// `0x20`, which is the interoperable base path implemented here.
    #[prost(bytes = "vec", tag = "2")]
    pub feature_random: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeServerFinished {
    /// `[12-byte nonce][ciphertext][16-byte GCM tag]`.
    #[prost(bytes = "vec", tag = "1")]
    pub encrypted_confirmation: Vec<u8>,
}


#[derive(Clone, PartialEq, Message)]
pub struct AlertFrame {
    #[prost(int32, tag = "1")]
    pub error_code: i32,
    #[prost(string, tag = "2")]
    pub error_message: String,
}
#[derive(Clone, PartialEq, Message)]
struct HandshakeFrameProto {
    #[prost(uint32, tag = "1")]
    handshake_type: u32,
    #[prost(enumeration = "HandshakeMessageType", tag = "2")]
    message_type: i32,
    #[prost(oneof = "handshake_frame_proto::Payload", tags = "3, 4, 5, 6, 7, 8")]
    payload: Option<handshake_frame_proto::Payload>,
}

mod handshake_frame_proto {
    use super::*;

    /// All payloads are protobuf submessages.  Keeping their bytes opaque here
    /// lets the same exact envelope be reused by the later Auth handshake.
    #[derive(Clone, PartialEq, Oneof)]
    pub enum Payload {
        #[prost(bytes, tag = "3")]
        Alert(Vec<u8>),
        #[prost(bytes, tag = "4")]
        PasskeyPair(Vec<u8>),
        #[prost(bytes, tag = "5")]
        NumericComparisonPair(Vec<u8>),
        #[prost(bytes, tag = "6")]
        AccountPair(Vec<u8>),
        #[prost(bytes, tag = "7")]
        Auth(Vec<u8>),
        #[prost(bytes, tag = "8")]
        KeyAgree(Vec<u8>),
    }
}

#[derive(Clone, PartialEq, Message)]
struct KeyAgreeFrameProto {
    #[prost(enumeration = "KeyAgreeMessageType", tag = "1")]
    message_type: i32,
    #[prost(oneof = "key_agree_frame_proto::Payload", tags = "2, 3, 4, 5")]
    payload: Option<key_agree_frame_proto::Payload>,
}

mod key_agree_frame_proto {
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

/// Decoded Xiaomi handshake envelope.  `payload` is the serialized submessage
/// at `payload_field` and never includes the outer field tag/length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeFrame {
    pub handshake_type: u32,
    pub msg_type: HandshakeMessageType,
    pub payload_field: u32,
    pub payload: Vec<u8>,
}

impl HandshakeFrame {
    pub fn parse(data: &[u8]) -> anyhow::Result<Self> {
        let frame = HandshakeFrameProto::decode(data).context("decode HandshakeFrame")?;
        let msg_type = HandshakeMessageType::try_from(frame.message_type)
            .map_err(|_| anyhow!("unknown HandshakeFrame message type {}", frame.message_type))?;
        let (payload_field, payload) = match frame.payload {
            Some(handshake_frame_proto::Payload::Alert(v)) => (3, v),
            Some(handshake_frame_proto::Payload::PasskeyPair(v)) => (4, v),
            Some(handshake_frame_proto::Payload::NumericComparisonPair(v)) => (5, v),
            Some(handshake_frame_proto::Payload::AccountPair(v)) => (6, v),
            Some(handshake_frame_proto::Payload::Auth(v)) => (7, v),
            Some(handshake_frame_proto::Payload::KeyAgree(v)) => (8, v),
            None => bail!("HandshakeFrame is missing its payload"),
        };
        Ok(Self {
            handshake_type: frame.handshake_type,
            msg_type,
            payload_field,
            payload,
        })
    }

    /// Wrap an already serialized handshake submessage.
    pub fn encode_payload(
        handshake_type: u32,
        msg_type: HandshakeMessageType,
        payload_field: u32,
        payload: Vec<u8>,
    ) -> anyhow::Result<Vec<u8>> {
        let payload = match payload_field {
            3 => handshake_frame_proto::Payload::Alert(payload),
            4 => handshake_frame_proto::Payload::PasskeyPair(payload),
            5 => handshake_frame_proto::Payload::NumericComparisonPair(payload),
            6 => handshake_frame_proto::Payload::AccountPair(payload),
            7 => handshake_frame_proto::Payload::Auth(payload),
            8 => handshake_frame_proto::Payload::KeyAgree(payload),
            other => bail!("unsupported HandshakeFrame payload field {other}"),
        };
        Ok(HandshakeFrameProto {
            handshake_type,
            message_type: msg_type as i32,
            payload: Some(payload),
        }
        .encode_to_vec())
    }

    pub fn key_agree_client_notify(notify: &KeyAgreeClientNotify) -> Vec<u8> {
        encode_key_agree(
            KeyAgreeMessageType::ClientNotify,
            key_agree_frame_proto::Payload::ClientNotify(notify.encode_to_vec()),
        )
    }

    pub fn key_agree_server_notify(notify: &KeyAgreeServerNotify) -> Vec<u8> {
        encode_key_agree(
            KeyAgreeMessageType::ServerNotify,
            key_agree_frame_proto::Payload::ServerNotify(notify.encode_to_vec()),
        )
    }

    pub fn key_agree_client_finished(finished: &KeyAgreeClientFinished) -> Vec<u8> {
        encode_key_agree(
            KeyAgreeMessageType::ClientFinished,
            key_agree_frame_proto::Payload::ClientFinished(finished.encode_to_vec()),
        )
    }

    pub fn key_agree_server_finished(finished: &KeyAgreeServerFinished) -> Vec<u8> {
        encode_key_agree(
            KeyAgreeMessageType::ServerFinished,
            key_agree_frame_proto::Payload::ServerFinished(finished.encode_to_vec()),
        )
    }
}

fn encode_key_agree(
    message_type: KeyAgreeMessageType,
    payload: key_agree_frame_proto::Payload,
) -> Vec<u8> {
    let key_agree = KeyAgreeFrameProto {
        message_type: message_type as i32,
        payload: Some(payload),
    }
    .encode_to_vec();
    HandshakeFrameProto {
        handshake_type: KEY_AGREE_HANDSHAKE_TYPE,
        message_type: HandshakeMessageType::KeyAgree as i32,
        payload: Some(handshake_frame_proto::Payload::KeyAgree(key_agree)),
    }
    .encode_to_vec()
}

fn parse_key_agree(
    data: &[u8],
    expected_type: KeyAgreeMessageType,
) -> anyhow::Result<key_agree_frame_proto::Payload> {
    let outer = HandshakeFrame::parse(data)?;
    if outer.handshake_type != KEY_AGREE_HANDSHAKE_TYPE {
        bail!(
            "unexpected handshake type {}, expected {}",
            outer.handshake_type,
            KEY_AGREE_HANDSHAKE_TYPE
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
    if outer.msg_type != HandshakeMessageType::KeyAgree || outer.payload_field != 8 {
        bail!("expected HandshakeFrame KEY_AGREE payload");
    }

    let frame =
        KeyAgreeFrameProto::decode(outer.payload.as_slice()).context("decode KeyAgreeFrame")?;
    let actual_type = KeyAgreeMessageType::try_from(frame.message_type)
        .map_err(|_| anyhow!("unknown KeyAgreeFrame message type {}", frame.message_type))?;
    if actual_type != expected_type {
        bail!(
            "unexpected KeyAgree message {:?}, expected {:?}",
            actual_type,
            expected_type
        );
    }
    let payload = frame
        .payload
        .ok_or_else(|| anyhow!("KeyAgreeFrame is missing its payload"))?;
    let field_matches = matches!(
        (&payload, expected_type),
        (
            key_agree_frame_proto::Payload::ClientNotify(_),
            KeyAgreeMessageType::ClientNotify
        ) | (
            key_agree_frame_proto::Payload::ServerNotify(_),
            KeyAgreeMessageType::ServerNotify
        ) | (
            key_agree_frame_proto::Payload::ClientFinished(_),
            KeyAgreeMessageType::ClientFinished
        ) | (
            key_agree_frame_proto::Payload::ServerFinished(_),
            KeyAgreeMessageType::ServerFinished
        )
    );
    if !field_matches {
        bail!("KeyAgree message type does not match its oneof payload");
    }
    Ok(payload)
}

impl KeyAgreeClientNotify {
    pub fn from_protobuf(data: &[u8]) -> anyhow::Result<Self> {
        Self::decode(data).context("decode KeyAgreeClientNotifyFrame")
    }

    pub fn to_protobuf(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
}

impl KeyAgreeServerNotify {
    pub fn from_protobuf(data: &[u8]) -> anyhow::Result<Self> {
        Self::decode(data).context("decode KeyAgreeServerNotifyFrame")
    }

    pub fn to_protobuf(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
}

impl KeyAgreeClientFinished {
    pub fn from_protobuf(data: &[u8]) -> anyhow::Result<Self> {
        Self::decode(data).context("decode KeyAgreeClientFinishedFrame")
    }

    pub fn to_protobuf(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
}

impl KeyAgreeServerFinished {
    pub fn from_protobuf(data: &[u8]) -> anyhow::Result<Self> {
        Self::decode(data).context("decode KeyAgreeServerFinishedFrame")
    }

    pub fn to_protobuf(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
}

/// P-256 keypair in Xiaomi's SEC1/uncompressed wire format.
pub struct KeyPair {
    secret: P256SecretKey,
}

impl KeyPair {
    pub fn generate() -> Self {
        Self {
            secret: P256SecretKey::random(&mut OsRng),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_private_bytes(bytes: &[u8; 32]) -> anyhow::Result<Self> {
        Ok(Self {
            secret: P256SecretKey::from_slice(bytes).context("invalid P-256 private scalar")?,
        })
    }

    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.secret
            .public_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec()
    }

    /// Raw P-256 ECDH X coordinate.  The actual channel key is derived from it
    /// with Xiaomi's HKDF salt and the client/server random transcript.
    pub fn derive_shared_secret(&self, peer_public: &[u8]) -> anyhow::Result<[u8; 32]> {
        validate_public_key_bytes(peer_public)?;
        let peer =
            P256PublicKey::from_sec1_bytes(peer_public).context("invalid peer P-256 public key")?;
        let shared = diffie_hellman(self.secret.to_nonzero_scalar(), peer.as_affine());
        let mut output = [0u8; 32];
        output.copy_from_slice(shared.raw_secret_bytes().as_slice());
        Ok(output)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakePhase {
    NotStarted,
    WaitServerNotify,
    ReadyClientFinished,
    WaitServerFinished,
    /// Key agreement is authenticated; the separate certificate Auth
    /// handshake is now required.
    WaitAuth,
    Failed,
}

/// Xiaomi KeyAgree client for protocol `0x20` (feature/hash-offer disabled).
pub struct ClientHandshake {
    pub phase: HandshakePhase,
    key_pair: KeyPair,
    client_random: [u8; HANDSHAKE_RANDOM_LEN],
    server_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
}

impl Default for ClientHandshake {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientHandshake {
    pub fn new() -> Self {
        let mut client_random = [0u8; HANDSHAKE_RANDOM_LEN];
        OsRng.fill_bytes(&mut client_random);
        Self {
            phase: HandshakePhase::NotStarted,
            key_pair: KeyPair::generate(),
            client_random,
            server_random: None,
            session_key: None,
        }
    }

    #[cfg(test)]
    fn with_material(key_pair: KeyPair, client_random: [u8; 32]) -> Self {
        Self {
            phase: HandshakePhase::NotStarted,
            key_pair,
            client_random,
            server_random: None,
            session_key: None,
        }
    }

    /// Build the first Xiaomi `CLIENT_NOTIFY` frame.
    pub fn start(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != HandshakePhase::NotStarted {
            bail!("KeyAgree client has already started");
        }
        self.phase = HandshakePhase::WaitServerNotify;
        let notify = KeyAgreeClientNotify {
            supported: Some(SupportedCipherSuites {
                version: CIPHER_SUITE_VERSION,
                random: self.client_random.to_vec(),
                supported_cipher: KEY_AGREE_CIPHER,
                supported_protocol: KEY_AGREE_PROTOCOL_BASE,
                public_keys: vec![GenericPublicKey {
                    key_type: PUBLIC_KEY_EC_P256,
                    public_key: self.key_pair.public_key_bytes(),
                    extra: Vec::new(),
                }],
            }),
        };
        Ok(HandshakeFrame::key_agree_client_notify(&notify))
    }

    /// Process the next server message for the current phase.
    pub fn handle(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let result = match self.phase {
            HandshakePhase::WaitServerNotify => self.handle_server_notify(data),
            HandshakePhase::WaitServerFinished => self.handle_server_finished(data),
            _ => bail!("unexpected server message in phase {:?}", self.phase),
        };
        if result.is_err() {
            self.phase = HandshakePhase::Failed;
            self.session_key = None;
        }
        result
    }

    fn handle_server_notify(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let payload = parse_key_agree(data, KeyAgreeMessageType::ServerNotify)?;
        let bytes = match payload {
            key_agree_frame_proto::Payload::ServerNotify(v) => v,
            _ => unreachable!(),
        };
        let notify = KeyAgreeServerNotify::decode(bytes.as_slice())
            .context("decode KeyAgreeServerNotifyFrame")?;
        let selected = notify
            .selected
            .ok_or_else(|| anyhow!("server notify is missing SelectedCipherSuite"))?;
        validate_selected_suite(&selected)?;
        let server_random: [u8; HANDSHAKE_RANDOM_LEN] = selected
            .random
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("server random must be 32 bytes"))?;
        let peer_public = selected.public_key.as_ref().unwrap();
        let raw_shared = self
            .key_pair
            .derive_shared_secret(&peer_public.public_key)?;
        let session_key = derive_session_key(&raw_shared, &self.client_random, &server_random)?;

        self.server_random = Some(server_random);
        self.session_key = Some(session_key);
        self.phase = HandshakePhase::ReadyClientFinished;
        Ok(())
    }

    pub fn build_client_finished(&mut self) -> anyhow::Result<Vec<u8>> {
        if self.phase != HandshakePhase::ReadyClientFinished {
            bail!("not ready to send KeyAgree client-finished");
        }
        self.phase = HandshakePhase::WaitServerFinished;
        Ok(HandshakeFrame::key_agree_client_finished(
            &KeyAgreeClientFinished {
                public_key: Some(GenericPublicKey {
                    key_type: PUBLIC_KEY_EC_P256,
                    public_key: self.key_pair.public_key_bytes(),
                    extra: Vec::new(),
                }),
                feature_random: Vec::new(),
            },
        ))
    }

    fn handle_server_finished(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let payload = parse_key_agree(data, KeyAgreeMessageType::ServerFinished)?;
        let bytes = match payload {
            key_agree_frame_proto::Payload::ServerFinished(v) => v,
            _ => unreachable!(),
        };
        let finished = KeyAgreeServerFinished::decode(bytes.as_slice())
            .context("decode KeyAgreeServerFinishedFrame")?;
        let session_key = self
            .session_key
            .as_ref()
            .ok_or_else(|| anyhow!("session key was not derived"))?;
        let plaintext = aes_gcm_decrypt(session_key, &finished.encrypted_confirmation)?;
        if plaintext.as_slice() != SERVER_FINISHED_MARKER {
            bail!("bad KeyAgree server-finished confirmation");
        }
        self.phase = HandshakePhase::WaitAuth;
        Ok(())
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        if self.phase == HandshakePhase::WaitAuth {
            self.session_key.as_ref()
        } else {
            None
        }
    }

    /// Compatibility name for callers which previously treated raw ECDH as
    /// the channel key.  It now returns the correct HKDF-derived session key.
    pub fn shared_secret(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        self.session_key()
    }

    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.key_pair.public_key_bytes()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerHandshakePhase {
    WaitClientNotify,
    WaitClientFinished,
    Complete,
    Failed,
}

/// Minimal server peer used for protocol verification and loopback tests.  It
/// follows the same protocol `0x20` path as Xiaomi's server role.
pub struct ServerHandshake {
    pub phase: ServerHandshakePhase,
    key_pair: KeyPair,
    server_random: [u8; HANDSHAKE_RANDOM_LEN],
    client_random: Option<[u8; HANDSHAKE_RANDOM_LEN]>,
    offered_client_public: Option<Vec<u8>>,
    session_key: Option<[u8; SESSION_KEY_LEN]>,
}

impl Default for ServerHandshake {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerHandshake {
    pub fn new() -> Self {
        let mut server_random = [0u8; HANDSHAKE_RANDOM_LEN];
        OsRng.fill_bytes(&mut server_random);
        Self {
            phase: ServerHandshakePhase::WaitClientNotify,
            key_pair: KeyPair::generate(),
            server_random,
            client_random: None,
            offered_client_public: None,
            session_key: None,
        }
    }

    #[cfg(test)]
    fn with_material(key_pair: KeyPair, server_random: [u8; 32]) -> Self {
        Self {
            phase: ServerHandshakePhase::WaitClientNotify,
            key_pair,
            server_random,
            client_random: None,
            offered_client_public: None,
            session_key: None,
        }
    }

    pub fn handle_client_notify(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != ServerHandshakePhase::WaitClientNotify {
            bail!("unexpected client-notify in phase {:?}", self.phase);
        }
        let result = self.handle_client_notify_inner(data);
        if result.is_err() {
            self.phase = ServerHandshakePhase::Failed;
        }
        result
    }

    fn handle_client_notify_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_key_agree(data, KeyAgreeMessageType::ClientNotify)?;
        let bytes = match payload {
            key_agree_frame_proto::Payload::ClientNotify(v) => v,
            _ => unreachable!(),
        };
        let notify = KeyAgreeClientNotify::decode(bytes.as_slice())
            .context("decode KeyAgreeClientNotifyFrame")?;
        let supported = notify
            .supported
            .ok_or_else(|| anyhow!("client notify is missing SupportedCipherSuites"))?;
        validate_supported_suite(&supported)?;
        let client_random: [u8; HANDSHAKE_RANDOM_LEN] = supported
            .random
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("client random must be 32 bytes"))?;
        let client_key = supported
            .public_keys
            .iter()
            .find(|key| key.key_type == PUBLIC_KEY_EC_P256)
            .ok_or_else(|| anyhow!("client did not offer a P-256 public key"))?;
        validate_generic_public_key(client_key)?;

        self.client_random = Some(client_random);
        self.offered_client_public = Some(client_key.public_key.clone());
        self.phase = ServerHandshakePhase::WaitClientFinished;

        Ok(HandshakeFrame::key_agree_server_notify(
            &KeyAgreeServerNotify {
                selected: Some(SelectedCipherSuite {
                    version: CIPHER_SUITE_VERSION,
                    random: self.server_random.to_vec(),
                    selected_protocol: KEY_AGREE_PROTOCOL_BASE,
                    selected_cipher: KEY_AGREE_CIPHER,
                    public_key: Some(GenericPublicKey {
                        key_type: PUBLIC_KEY_EC_P256,
                        public_key: self.key_pair.public_key_bytes(),
                        extra: Vec::new(),
                    }),
                }),
            },
        ))
    }

    pub fn handle_client_finished(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.phase != ServerHandshakePhase::WaitClientFinished {
            bail!("unexpected client-finished in phase {:?}", self.phase);
        }
        let result = self.handle_client_finished_inner(data);
        if result.is_err() {
            self.phase = ServerHandshakePhase::Failed;
            self.session_key = None;
        }
        result
    }

    fn handle_client_finished_inner(&mut self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let payload = parse_key_agree(data, KeyAgreeMessageType::ClientFinished)?;
        let bytes = match payload {
            key_agree_frame_proto::Payload::ClientFinished(v) => v,
            _ => unreachable!(),
        };
        let finished = KeyAgreeClientFinished::decode(bytes.as_slice())
            .context("decode KeyAgreeClientFinishedFrame")?;
        if !finished.feature_random.is_empty() {
            bail!("extended KeyAgree feature random is not supported");
        }
        let client_key = finished
            .public_key
            .ok_or_else(|| anyhow!("client-finished is missing its public key"))?;
        validate_generic_public_key(&client_key)?;
        if self.offered_client_public.as_deref() != Some(client_key.public_key.as_slice()) {
            bail!("client public key changed during KeyAgree");
        }

        let raw_shared = self.key_pair.derive_shared_secret(&client_key.public_key)?;
        let client_random = self
            .client_random
            .as_ref()
            .ok_or_else(|| anyhow!("client random is missing"))?;
        let session_key = derive_session_key(&raw_shared, client_random, &self.server_random)?;
        let confirmation = aes_gcm_encrypt(&session_key, SERVER_FINISHED_MARKER)?;
        self.session_key = Some(session_key);
        self.phase = ServerHandshakePhase::Complete;

        Ok(HandshakeFrame::key_agree_server_finished(
            &KeyAgreeServerFinished {
                encrypted_confirmation: confirmation,
            },
        ))
    }

    pub fn session_key(&self) -> Option<&[u8; SESSION_KEY_LEN]> {
        if self.phase == ServerHandshakePhase::Complete {
            self.session_key.as_ref()
        } else {
            None
        }
    }
}

fn validate_supported_suite(supported: &SupportedCipherSuites) -> anyhow::Result<()> {
    if supported.version != CIPHER_SUITE_VERSION {
        bail!("unsupported cipher-suite version {}", supported.version);
    }
    if supported.random.len() != HANDSHAKE_RANDOM_LEN {
        bail!("client random must be 32 bytes");
    }
    if supported.supported_cipher & KEY_AGREE_CIPHER == 0 {
        bail!(
            "KeyAgree offer has no supported cipher bit ({:#x})",
            supported.supported_cipher
        );
    }
    if supported.supported_protocol & KEY_AGREE_PROTOCOL_BASE == 0 {
        bail!(
            "KeyAgree offer has no supported protocol bit ({:#x})",
            supported.supported_protocol
        );
    }
    let p256_key = supported
        .public_keys
        .iter()
        .find(|key| key.key_type == PUBLIC_KEY_EC_P256)
        .ok_or_else(|| anyhow!("client did not offer a P-256 public key"))?;
    validate_generic_public_key(p256_key)
}

fn validate_selected_suite(selected: &SelectedCipherSuite) -> anyhow::Result<()> {
    if selected.version != CIPHER_SUITE_VERSION {
        bail!("unsupported cipher-suite version {}", selected.version);
    }
    if selected.random.len() != HANDSHAKE_RANDOM_LEN {
        bail!("server random must be 32 bytes");
    }
    if selected.selected_cipher != KEY_AGREE_CIPHER {
        bail!(
            "server selected unsupported cipher {}",
            selected.selected_cipher
        );
    }
    if selected.selected_protocol != KEY_AGREE_PROTOCOL_BASE {
        bail!(
            "server selected unsupported protocol {:#x}",
            selected.selected_protocol
        );
    }
    validate_generic_public_key(
        selected
            .public_key
            .as_ref()
            .ok_or_else(|| anyhow!("server selection is missing its public key"))?,
    )
}

fn validate_generic_public_key(key: &GenericPublicKey) -> anyhow::Result<()> {
    if key.key_type != PUBLIC_KEY_EC_P256 {
        bail!("unsupported public-key type {}", key.key_type);
    }
    validate_public_key_bytes(&key.public_key)
}



pub(crate) fn derive_session_key(
    raw_shared: &[u8; 32],
    client_random: &[u8; 32],
    server_random: &[u8; 32],
) -> anyhow::Result<[u8; 32]> {
    let mut context = [0u8; 64];
    context[..32].copy_from_slice(client_random);
    context[32..].copy_from_slice(server_random);
    let output = hkdf_sha256(&SESSION_HKDF_SALT, raw_shared, &context, SESSION_KEY_LEN)?;
    let mut key = [0u8; SESSION_KEY_LEN];
    key.copy_from_slice(&output);
    Ok(key)
}

pub(crate) fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    output_len: usize,
) -> anyhow::Result<Vec<u8>> {
    type HmacSha256 = Hmac<Sha256>;
    if output_len > 255 * 32 {
        bail!("HKDF output is too long");
    }

    let mut extract =
        <HmacSha256 as Mac>::new_from_slice(salt).map_err(|_| anyhow!("invalid HKDF salt"))?;
    extract.update(ikm);
    let prk = extract.finalize().into_bytes();

    let mut output = Vec::with_capacity(output_len);
    let mut previous = Vec::new();
    let blocks = output_len.div_ceil(32);
    for counter in 1..=blocks {
        let mut expand =
            <HmacSha256 as Mac>::new_from_slice(&prk).map_err(|_| anyhow!("invalid HKDF PRK"))?;
        expand.update(&previous);
        expand.update(info);
        expand.update(&[counter as u8]);
        previous = expand.finalize().into_bytes().to_vec();
        output.extend_from_slice(&previous);
    }
    output.truncate(output_len);
    Ok(output)
}

pub(crate) fn aes_gcm_encrypt(key: &[u8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut nonce = [0u8; AES_GCM_NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    aes_gcm_encrypt_with_nonce(key, &nonce, plaintext)
}

pub(crate) fn aes_gcm_encrypt_with_nonce(
    key: &[u8],
    nonce: &[u8; AES_GCM_NONCE_LEN],
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let n = Nonce::from_slice(nonce);
    let encrypted = if key.len() == 16 {
        let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-128 key"))?;
        cipher
            .encrypt(n, plaintext)
            .map_err(|_| anyhow!("AES-128-GCM encryption failed"))?
    } else if key.len() == 32 {
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-256 key"))?;
        cipher
            .encrypt(n, plaintext)
            .map_err(|_| anyhow!("AES-256-GCM encryption failed"))?
    } else {
        bail!("unsupported AES key length: {}", key.len());
    };
    let mut output = Vec::with_capacity(AES_GCM_NONCE_LEN + encrypted.len());
    output.extend_from_slice(nonce);
    output.extend_from_slice(&encrypted);
    Ok(output)
}

pub(crate) fn aes_gcm_decrypt(key: &[u8], envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
    if envelope.len() < AES_GCM_NONCE_LEN + AES_GCM_TAG_LEN + 1 {
        bail!("AES-GCM envelope is too short");
    }
    let (nonce, ciphertext_and_tag) = envelope.split_at(AES_GCM_NONCE_LEN);
    let n = Nonce::from_slice(nonce);
    if key.len() == 16 {
        let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-128 key"))?;
        cipher
            .decrypt(n, ciphertext_and_tag)
            .map_err(|_| anyhow!("AES-128-GCM authentication failed"))
    } else if key.len() == 32 {
        let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("invalid AES-256 key"))?;
        cipher
            .decrypt(n, ciphertext_and_tag)
            .map_err(|_| anyhow!("AES-256-GCM authentication failed"))
    } else {
        bail!("unsupported AES key length: {}", key.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_scalar(value: u8) -> [u8; 32] {
        let mut scalar = [0u8; 32];
        scalar[31] = value;
        scalar
    }

    #[test]
    fn exact_outer_and_key_agree_discriminators_are_distinct() {
        let notify = KeyAgreeClientNotify {
            supported: Some(SupportedCipherSuites {
                version: 1,
                random: vec![0x11; 32],
                supported_cipher: 2,
                supported_protocol: 0x20,
                public_keys: vec![GenericPublicKey {
                    key_type: 1,
                    public_key: KeyPair::from_private_bytes(&private_scalar(1))
                        .unwrap()
                        .public_key_bytes(),
                    extra: vec![],
                }],
            }),
        };
        let encoded = HandshakeFrame::key_agree_client_notify(&notify);
        assert_eq!(&encoded[..4], &[0x08, 0x05, 0x10, 0x06]);

        let outer = HandshakeFrame::parse(&encoded).unwrap();
        assert_eq!(outer.handshake_type, 5);
        assert_eq!(outer.msg_type, HandshakeMessageType::KeyAgree);
        assert_eq!(outer.payload_field, 8);

        let inner = KeyAgreeFrameProto::decode(outer.payload.as_slice()).unwrap();
        assert_eq!(
            KeyAgreeMessageType::try_from(inner.message_type).unwrap(),
            KeyAgreeMessageType::ClientNotify
        );
        assert!(matches!(
            inner.payload,
            Some(key_agree_frame_proto::Payload::ClientNotify(_))
        ));
    }

    #[test]
    fn p256_ecdh_uses_uncompressed_65_byte_public_keys() {
        let alice = KeyPair::from_private_bytes(&private_scalar(1)).unwrap();
        let bob = KeyPair::from_private_bytes(&private_scalar(2)).unwrap();
        assert_eq!(alice.public_key_bytes().len(), 65);
        assert_eq!(alice.public_key_bytes()[0], 0x04);
        assert_eq!(
            alice.derive_shared_secret(&bob.public_key_bytes()).unwrap(),
            bob.derive_shared_secret(&alice.public_key_bytes()).unwrap()
        );
    }

    #[test]
    fn hkdf_matches_rfc5869_sha256_case_1() {
        let ikm = vec![0x0b; 22];
        let salt = hex::decode("000102030405060708090a0b0c").unwrap();
        let info = hex::decode("f0f1f2f3f4f5f6f7f8f9").unwrap();
        let okm = hkdf_sha256(&salt, &ikm, &info, 42).unwrap();
        assert_eq!(
            hex::encode(okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }

    #[test]
    fn deterministic_client_server_key_agreement_roundtrip() {
        let mut client = ClientHandshake::with_material(
            KeyPair::from_private_bytes(&private_scalar(3)).unwrap(),
            [0x31; 32],
        );
        let mut server = ServerHandshake::with_material(
            KeyPair::from_private_bytes(&private_scalar(7)).unwrap(),
            [0x73; 32],
        );

        let client_notify = client.start().unwrap();
        let server_notify = server.handle_client_notify(&client_notify).unwrap();
        client.handle(&server_notify).unwrap();
        assert_eq!(client.phase, HandshakePhase::ReadyClientFinished);

        let client_finished = client.build_client_finished().unwrap();
        let server_finished = server.handle_client_finished(&client_finished).unwrap();
        client.handle(&server_finished).unwrap();

        assert_eq!(client.phase, HandshakePhase::WaitAuth);
        assert_eq!(server.phase, ServerHandshakePhase::Complete);
        assert_eq!(client.session_key(), server.session_key());
    }

    #[test]
    fn server_finished_requires_valid_gcm_tag_and_marker() {
        let key = [0x44; 32];
        let nonce = [0x22; 12];
        let mut envelope =
            aes_gcm_encrypt_with_nonce(&key, &nonce, SERVER_FINISHED_MARKER).unwrap();
        assert_eq!(
            aes_gcm_decrypt(&key, &envelope).unwrap(),
            SERVER_FINISHED_MARKER
        );
        *envelope.last_mut().unwrap() ^= 1;
        assert!(aes_gcm_decrypt(&key, &envelope).is_err());
    }

    #[test]
    fn client_fails_closed_on_wrong_outer_type() {
        let mut client = ClientHandshake::new();
        client.start().unwrap();
        let bad = HandshakeFrame::encode_payload(
            4,
            HandshakeMessageType::KeyAgree,
            8,
            KeyAgreeFrameProto {
                message_type: KeyAgreeMessageType::ServerNotify as i32,
                payload: Some(key_agree_frame_proto::Payload::ServerNotify(vec![])),
            }
            .encode_to_vec(),
        )
        .unwrap();
        assert!(client.handle(&bad).is_err());
        assert_eq!(client.phase, HandshakePhase::Failed);
        assert!(client.session_key().is_none());
    }

    #[test]
    fn server_rejects_key_change_between_notify_and_finished() {
        let mut client = ClientHandshake::new();
        let mut server = ServerHandshake::new();
        let notify = client.start().unwrap();
        server.handle_client_notify(&notify).unwrap();

        let changed = HandshakeFrame::key_agree_client_finished(&KeyAgreeClientFinished {
            public_key: Some(GenericPublicKey {
                key_type: PUBLIC_KEY_EC_P256,
                public_key: KeyPair::generate().public_key_bytes(),
                extra: vec![],
            }),
            feature_random: vec![],
        });
        assert!(server.handle_client_finished(&changed).is_err());
        assert_eq!(server.phase, ServerHandshakePhase::Failed);
    }
}
