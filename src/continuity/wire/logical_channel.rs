//! Authenticated Xiaomi NetBus logical-channel wire helpers.
//!
//! This module joins three already-confirmed native operations:
//!
//! * protocol frames are canonical `LogiConnInnerFrame` protobuf messages;
//! * request/response/response-ack are AES-256-GCM encrypted when a D2D key
//!   exists, while disconnect/sync-info/auth-handshake stay plaintext;
//! * connected application payload is encrypted and then wrapped in either
//!   the type-4 `payload` destination prefix or the type-5 `payload-v2`
//!   destination-plus-encryption prefix.
//!
//! It deliberately does not create a physical connection or decide when a
//! logical connection becomes authenticated. Those transitions belong to the
//! connection state machine. The connected-payload API requires a D2D key so a
//! caller cannot accidentally publish clipboard data on an unauthenticated
//! channel.

use anyhow::{anyhow, bail};

use crate::continuity::auth::d2d_cipher::DirectionalD2dKeys;
use super::netbus_frame::{
    build_miconnect_logical_frame, decode_logi_conn_inner_frame,
    decode_phys_reuse_payload, decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame,
    encode_phys_reuse_payload, encode_phys_reuse_payload_v2, LogiConnFrame, LogiConnInnerFrame,
    LogiConnInnerType,
};



/// Byte-stream transport used by the logical channel layer.
#[cfg(target_os = "linux")]
pub trait PhysicalTransport: Send + Sync {
    /// HyperOS medium type of this transport (BLE = 2).
    fn medium_type(&self) -> u32;

    /// Send one payload frame to the peer.
    fn send_payload(&self, data: &[u8]) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Receive the next payload frame from the peer.
    fn receive_payload(&mut self) -> impl std::future::Future<Output = anyhow::Result<Vec<u8>>> + Send;
}

/// Confirmed Xiaomi `PayloadUtils` module identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PayloadModule {
    Networking = 0,
    MessageCenter = 1,
}

impl TryFrom<u8> for PayloadModule {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Networking),
            1 => Ok(Self::MessageCenter),
            _ => anyhow::bail!("unsupported Xiaomi payload module {value}"),
        }
    }
}

/// Single-byte module header before the payload body.
pub const PAYLOAD_HEADER_LEN: usize = 1;

/// Safety cap: reject payload bodies larger than 1 MiB.
pub const MAX_MODULE_PAYLOAD_LEN: usize = 1024 * 1024;

/// Encode a `[module: u8][body: bytes]` payload.
///
/// Returns an error if `body` exceeds [`MAX_MODULE_PAYLOAD_LEN`].
pub fn encode_module_payload(module: u8, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    if body.len() > MAX_MODULE_PAYLOAD_LEN {
        anyhow::bail!(
            "Xiaomi module payload body too large: {} bytes (max {})",
            body.len(),
            MAX_MODULE_PAYLOAD_LEN
        );
    }
    let mut out = Vec::with_capacity(PAYLOAD_HEADER_LEN + body.len());
    out.push(module);
    out.extend_from_slice(body);
    Ok(out)
}

/// Decode a `[module: u8][body: bytes]` payload.
///
/// Returns `(module, body_slice)`.  The body slice borrows from `bytes`.
///
/// Returns an error if:
/// * `bytes` is empty (no module byte).
/// * `bytes` contains only the module byte with no body.
pub fn decode_module_payload(bytes: &[u8]) -> anyhow::Result<(u8, &[u8])> {
    let (&module, body) = bytes
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty Xiaomi module payload"))?;
    if body.is_empty() {
        anyhow::bail!("Xiaomi module body is empty");
    }
    Ok((module, body))
}

/// Encode a payload using a confirmed Xiaomi module identifier.
pub fn encode_typed_module_payload(module: PayloadModule, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    encode_module_payload(module as u8, body)
}

/// Decode a payload and reject module identifiers that have not been verified.
pub fn decode_typed_module_payload(bytes: &[u8]) -> anyhow::Result<(PayloadModule, &[u8])> {
    let (module, body) = decode_module_payload(bytes)?;
    Ok((PayloadModule::try_from(module)?, body))
}

/// Canonical protocol bytes together with the exact `LogiConnFrame.encrypt`
/// bit that must accompany them.
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedLogicalProtocol {
    pub encrypted: bool,
    pub data: Vec<u8>,
}

/// Encode one logical protocol inner frame using Xiaomi's native encryption
/// rule.
///
/// Request/response/response-ack are encrypted only when `keys` is available.
/// This preserves the native bootstrap behavior where those frame types can be
/// sent before a fresh DeviceAuth exchange has produced a D2D key.
pub fn encode_protocol_frame(
    frame: &LogiConnInnerFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<EncodedLogicalProtocol> {
    let plaintext = encode_logi_conn_inner_frame(frame)?;
    let frame_type = inner_type(frame)?;
    if frame_type.needs_d2d_encryption() {
        if let Some(keys) = keys {
            return Ok(EncodedLogicalProtocol {
                encrypted: true,
                data: keys.seal_outbound(&plaintext)?,
            });
        }
    }

    Ok(EncodedLogicalProtocol {
        encrypted: false,
        data: plaintext,
    })
}

/// Decode one `LogiConnFrame.data` value and enforce its encryption marker.
///
/// Once a D2D key is installed, receiving a plaintext frame of a type that the
/// native sender encrypts is treated as a downgrade attempt. Conversely,
/// frame types that native code always sends plaintext are rejected if marked
/// encrypted.
pub fn decode_protocol_frame(
    encrypted: bool,
    data: &[u8],
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<LogiConnInnerFrame> {
    let plaintext = if encrypted {
        let keys =
            keys.ok_or_else(|| anyhow!("encrypted Xiaomi logical protocol frame has no D2D key"))?;
        keys.open_inbound(data)?
    } else {
        data.to_vec()
    };

    let frame = decode_logi_conn_inner_frame(&plaintext)?;
    let frame_type = inner_type(&frame)?;
    if encrypted
        && !frame_type.needs_d2d_encryption()
        && !matches!(
            frame_type,
            LogiConnInnerType::Disconnect
                | LogiConnInnerType::Upgrade
                | LogiConnInnerType::ClientIntroduction
                | LogiConnInnerType::ClientIntroductionAck
        )
    {
        bail!("Xiaomi logical frame type {frame_type:?} must not use D2D encryption");
    }
    if !encrypted && keys.is_some() && frame_type.needs_d2d_encryption() {
        bail!(
            "plaintext Xiaomi logical frame type {frame_type:?} rejected after D2D key installation"
        );
    }
    Ok(frame)
}

/// Encode one protocol frame all the way through the type-2 `MiConnectFrame`
/// protobuf envelope.
pub fn encode_protocol_miconnect_frame(
    local_id: u8,
    remote_id: u8,
    logi_conn_id: u32,
    frame: &LogiConnInnerFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<Vec<u8>> {
    let encoded = encode_protocol_frame(frame, keys)?;
    build_miconnect_logical_frame(
        local_id,
        remote_id,
        logi_conn_id,
        encoded.encrypted,
        &encoded.data,
    )
}


/// Decode one already-routed protobuf logical frame.
pub fn decode_protocol_logical_frame(
    logical: &LogiConnFrame,
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<LogiConnInnerFrame> {
    decode_protocol_frame(logical.encrypt, &logical.data, keys)
}

/// Encrypt an authenticated application payload and add the exact type-4
/// physical-reuse destination byte.
pub fn encode_connected_payload(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let encrypted = keys.seal_outbound(logical_payload)?;
    encode_phys_reuse_payload(destination_local_id, &encrypted)
}

/// Remove the type-4 destination byte, authenticate/decrypt the application
/// payload and return `(destination_local_id, plaintext)`.
pub fn decode_connected_payload(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted) = decode_phys_reuse_payload(bytes)?;
    let plaintext = keys.open_inbound(encrypted)?;
    Ok((destination_local_id, plaintext))
}

/// Encrypt an arbitrary authenticated application payload using Xiaomi's
/// native type-5 (`payload-v2`) envelope.
///
/// This low-level helper always sets the encryption marker. Module-aware code
/// should normally call [`encode_connected_module_payload_v2`], because the
/// native Networking control plane deliberately uses marker `0` while
/// MessageCenter content uses marker `1` with D2D encryption.
pub fn encode_connected_payload_v2(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let encrypted = keys.seal_outbound(logical_payload)?;
    encode_phys_reuse_payload_v2(destination_local_id, true, &encrypted)
}

/// Encode a typed Xiaomi module payload with the native outbound security
/// policy used by this client.
///
/// Networking device/AdvKey synchronization is sent in the authenticated
/// logical route with payload-v2 marker `0`. Outbound MessageCenter content,
/// including `universalClipboard`, uses D2D encryption with marker `1`.
pub fn encode_connected_module_payload_v2(
    destination_local_id: u8,
    logical_payload: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<Vec<u8>> {
    let (module, _) = decode_typed_module_payload(logical_payload)?;
    match module {
        PayloadModule::Networking => {
            encode_phys_reuse_payload_v2(destination_local_id, false, logical_payload)
        }
        PayloadModule::MessageCenter => {
            encode_connected_payload_v2(destination_local_id, logical_payload, keys)
        }
    }
}

/// Decode a type-5 (`payload-v2`) application payload.
///
/// The marker describes whether this individual payload was protected by D2D;
/// it is not a module-level invariant. Current HyperOS builds send both
/// Networking and MessageCenter traffic with marker `0` on an already
/// same-account-authenticated logical route, while other MessageCenter sends
/// use marker `1`. Encrypted frames are authenticated and decrypted here;
/// plaintext frames still have to pass the typed-module and module-specific
/// canonical decoders in the caller.
pub fn decode_connected_payload_v2(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted, user_data) = decode_phys_reuse_payload_v2(bytes)?;
    let plaintext = if encrypted {
        keys.open_inbound(user_data)?
    } else {
        // Validate the module prefix before allowing plaintext to escape this
        // transport boundary. The logical connection itself has already
        // completed same-account DeviceAuth; each module parser performs its
        // stricter protobuf/canonical validation afterwards.
        let _ = decode_typed_module_payload(user_data)?;
        user_data.to_vec()
    };
    Ok((destination_local_id, plaintext))
}

/// Decode a type-5 payload belonging to an already-authenticated raw business
/// route such as `pcmanager:universalClipboard`.
///
/// Unlike MessageCenter and Networking, Xiaomi's Channel API carries the
/// business protobuf directly and therefore has no `PayloadModule` prefix.
/// Callers must first bind the destination to an authenticated dedicated
/// logical route and must then validate the returned bytes with that route's
/// canonical business-protocol parser.
pub fn decode_connected_raw_payload_v2(
    bytes: &[u8],
    keys: &DirectionalD2dKeys,
) -> anyhow::Result<(u8, Vec<u8>)> {
    let (destination_local_id, encrypted, user_data) = decode_phys_reuse_payload_v2(bytes)?;
    let plaintext = if encrypted {
        keys.open_inbound(user_data)?
    } else {
        user_data.to_vec()
    };
    Ok((destination_local_id, plaintext))
}

fn inner_type(frame: &LogiConnInnerFrame) -> anyhow::Result<LogiConnInnerType> {
    LogiConnInnerType::try_from(frame.frame_type).map_err(|_| {
        anyhow!(
            "unsupported Xiaomi logical inner frame type {}",
            frame.frame_type
        )
    })
}

