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
    ecdh::diffie_hellman, elliptic_curve::sec1::ToSec1Point, PublicKey as P256PublicKey,
    SecretKey as P256SecretKey,
};
use prost::{Enumeration, Message, Oneof};
use rand::Rng;
use sha2::Sha256;

pub const PUBLIC_KEY_EC_P256: u32 = 1;
pub const CIPHER_SUITE_VERSION: u32 = 1;
pub const HANDSHAKE_RANDOM_LEN: usize = 32;
pub use crate::continuity::identity::x509::validate_public_key_bytes;
pub const AES_GCM_NONCE_LEN: usize = 12;
pub const AES_GCM_TAG_LEN: usize = 16;

pub(crate) const SESSION_KEY_LEN: usize = 32;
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

#[cfg(target_os = "linux")]
#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeClientNotify {
    #[prost(message, optional, tag = "1")]
    pub supported: Option<SupportedCipherSuites>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeServerNotify {
    #[prost(message, optional, tag = "1")]
    pub selected: Option<SelectedCipherSuite>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, PartialEq, Message)]
pub struct KeyAgreeClientFinished {
    #[prost(message, optional, tag = "1")]
    pub public_key: Option<GenericPublicKey>,
    /// Used only by Xiaomi's extended/hash-offer mode.  Empty for protocol
    /// `0x20`, which is the interoperable base path implemented here.
    #[prost(bytes = "vec", tag = "2")]
    pub feature_random: Vec<u8>,
}

#[cfg(target_os = "linux")]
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

}

#[cfg(target_os = "linux")]
impl KeyAgreeClientNotify {

}

#[cfg(target_os = "linux")]
impl KeyAgreeServerNotify {

}

#[cfg(target_os = "linux")]
impl KeyAgreeClientFinished {

}

#[cfg(target_os = "linux")]
impl KeyAgreeServerFinished {

}

/// P-256 keypair in Xiaomi's SEC1/uncompressed wire format.
pub struct KeyPair {
    secret: P256SecretKey,
}

impl KeyPair {
    pub fn generate() -> Self {
        Self {
            secret: <P256SecretKey as p256::elliptic_curve::Generate>::generate_from_rng(&mut rand::rng()),
        }
    }

    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.secret
            .public_key()
            .to_sec1_point(false)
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
        <HmacSha256 as hmac::KeyInit>::new_from_slice(salt).map_err(|_| anyhow!("invalid HKDF salt"))?;
    extract.update(ikm);
    let prk = extract.finalize().into_bytes();

    let mut output = Vec::with_capacity(output_len);
    let mut previous = Vec::new();
    let blocks = output_len.div_ceil(32);
    for counter in 1..=blocks {
        let mut expand =
            <HmacSha256 as hmac::KeyInit>::new_from_slice(&prk).map_err(|_| anyhow!("invalid HKDF PRK"))?;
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
    rand::rng().fill_bytes(&mut nonce);
    aes_gcm_encrypt_with_nonce(key, &nonce, plaintext)
}

pub(crate) fn aes_gcm_encrypt_with_nonce(
    key: &[u8],
    nonce: &[u8; AES_GCM_NONCE_LEN],
    plaintext: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let n = &Nonce::try_from(&nonce[..]).expect("12-byte AES-GCM nonce");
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
    let n = &Nonce::try_from(&nonce[..]).expect("12-byte AES-GCM nonce");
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

