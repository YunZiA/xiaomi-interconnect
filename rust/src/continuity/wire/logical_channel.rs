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
    build_miconnect_logical_frame, decode_logi_conn_inner_frame, decode_miconnect_frame,
    decode_phys_reuse_payload, decode_phys_reuse_payload_v2, encode_logi_conn_inner_frame,
    encode_phys_reuse_payload, encode_phys_reuse_payload_v2, LogiConnFrame, LogiConnInnerFrame,
    LogiConnInnerType, MiConnectFrame,
};


/// Generic physical transport layer for Xiaomi Continuity.
pub trait PhysicalTransport: Send + Sync {
    /// Numerical medium type according to HyperOS `ConnectMediumType` (e.g. WLAN = 128, BLE = 2)
    fn medium_type(&self) -> u32;

    /// Send raw NetBus / PayloadUtils framed bytes over this physical link.
    fn send_payload(&self, data: &[u8]) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Receive the next payload frame from the peer.
    fn receive_payload(&mut self) -> impl std::future::Future<Output = anyhow::Result<Vec<u8>>> + Send;

    /// Check if the physical connection is still alive.
    fn is_alive(&self) -> bool;

    /// Gracefully terminate the physical transport.
    fn close(&mut self) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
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

/// Decode a canonical type-2 `MiConnectFrame` and decrypt every contained
/// logical protocol frame with the supplied connection key.
///
/// The returned protobuf wrapper is retained so the caller can route by local,
/// remote and full logical-connection ids without reparsing bytes.
pub fn decode_protocol_miconnect_frame(
    bytes: &[u8],
    keys: Option<&DirectionalD2dKeys>,
) -> anyhow::Result<(MiConnectFrame, Vec<LogiConnInnerFrame>)> {
    let outer = decode_miconnect_frame(bytes)?;
    let logical_frames = outer
        .frame_v0
        .as_ref()
        .expect("strict MiConnect validator requires frame_v0")
        .logi_conn_frames
        .iter()
        .map(|logical| decode_protocol_logical_frame(logical, keys))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok((outer, logical_frames))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::{
        auth::d2d_cipher::D2D_KEY_LEN,
        wire::netbus_frame::{
            auth_handshake_inner_frame, request_inner_frame, AuthHandshakeFrame,
            LogiConnRequestFrame,
        },
    };

    fn request() -> LogiConnInnerFrame {
        request_inner_frame(LogiConnRequestFrame {
            further_confirm: true,
            service_name: "com.milink.service:universalClipboard".into(),
            private_data: vec![1, 2, 3],
            trust_level: 0x10,
            timeout: 10_000,
            request_conn_type: 0x80,
            field7_enabled: true,
            options: Vec::new(),
        })
    }

    fn peer_keys() -> (DirectionalD2dKeys, DirectionalD2dKeys) {
        let client_to_server = [0x11; D2D_KEY_LEN];
        let server_to_client = [0x22; D2D_KEY_LEN];
        (
            DirectionalD2dKeys::new(client_to_server, server_to_client),
            DirectionalD2dKeys::new(server_to_client, client_to_server),
        )
    }

    #[test]
    fn request_is_plain_before_key_and_encrypted_after_key() {
        let frame = request();
        let plaintext = encode_protocol_frame(&frame, None).unwrap();
        assert!(!plaintext.encrypted);
        assert_eq!(
            decode_protocol_frame(false, &plaintext.data, None).unwrap(),
            frame
        );

        let (client, server) = peer_keys();
        let encrypted = encode_protocol_frame(&frame, Some(&client)).unwrap();
        assert!(encrypted.encrypted);
        assert_ne!(encrypted.data, plaintext.data);
        assert_eq!(
            decode_protocol_frame(true, &encrypted.data, Some(&server)).unwrap(),
            frame
        );
    }

    #[test]
    fn auth_handshake_remains_plain_even_with_key() {
        let frame = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 7,
            data: vec![0xaa],
        });
        let (client, _) = peer_keys();
        let encoded = encode_protocol_frame(&frame, Some(&client)).unwrap();
        assert!(!encoded.encrypted);
        assert_eq!(
            decode_protocol_frame(false, &encoded.data, Some(&client)).unwrap(),
            frame
        );
    }

    #[test]
    fn encryption_marker_downgrade_and_type_confusion_are_rejected() {
        let (client, server) = peer_keys();
        let request_plaintext = encode_protocol_frame(&request(), None).unwrap();
        assert!(decode_protocol_frame(false, &request_plaintext.data, Some(&server)).is_err());

        let auth = auth_handshake_inner_frame(AuthHandshakeFrame {
            key_index: 7,
            data: vec![1],
        });
        let auth_plaintext = encode_logi_conn_inner_frame(&auth).unwrap();
        let auth_encrypted = client.seal_outbound(&auth_plaintext).unwrap();
        assert!(decode_protocol_frame(true, &auth_encrypted, Some(&server)).is_err());
        assert!(decode_protocol_frame(true, &auth_encrypted, None).is_err());
    }

    #[test]
    fn protocol_miconnect_roundtrip_preserves_route_and_encryption() {
        let (client, server) = peer_keys();
        let bytes =
            encode_protocol_miconnect_frame(3, 9, 0x1020_3040, &request(), Some(&client)).unwrap();
        let (outer, frames) = decode_protocol_miconnect_frame(&bytes, Some(&server)).unwrap();
        let logical = &outer.frame_v0.unwrap().logi_conn_frames[0];
        assert_eq!(logical.local_id, 3);
        assert_eq!(logical.remote_id, 9);
        assert_eq!(logical.logi_conn_id, 0x1020_3040);
        assert!(logical.encrypt);
        assert_eq!(frames, vec![request()]);
    }

    #[test]
    fn connected_payload_roundtrip_uses_type4_route_prefix_and_d2d() {
        let (client, server) = peer_keys();
        let encoded = encode_connected_payload(9, b"message-center-payload", &client).unwrap();
        assert_eq!(encoded[0], 9);
        assert_ne!(&encoded[1..], b"message-center-payload");

        let (destination, plaintext) = decode_connected_payload(&encoded, &server).unwrap();
        assert_eq!(destination, 9);
        assert_eq!(plaintext, b"message-center-payload");
    }

    #[test]
    fn connected_payload_v2_roundtrip_uses_encryption_marker_and_d2d() {
        let (client, server) = peer_keys();
        let message_center = [PayloadModule::MessageCenter as u8, 0x08, 0x01];
        let encoded = encode_connected_payload_v2(9, &message_center, &client).unwrap();
        assert_eq!(encoded[0], 9);
        assert_eq!(encoded[1], 1);
        assert_ne!(&encoded[2..], message_center.as_slice());

        let (destination, plaintext) = decode_connected_payload_v2(&encoded, &server).unwrap();
        assert_eq!(destination, 9);
        assert_eq!(plaintext, message_center);
    }

    #[test]
    fn module_payload_v2_uses_native_security_policy() {
        let (client, server) = peer_keys();

        let networking = [PayloadModule::Networking as u8, 0x08, 0x01];
        let encoded = encode_connected_module_payload_v2(9, &networking, &client).unwrap();
        assert_eq!(encoded, [9, 0, 0, 0x08, 0x01]);
        let (destination, plaintext) = decode_connected_payload_v2(&encoded, &server).unwrap();
        assert_eq!(destination, 9);
        assert_eq!(plaintext, networking);

        let message_center = [PayloadModule::MessageCenter as u8, 0x08, 0x01];
        let encoded = encode_connected_module_payload_v2(9, &message_center, &client).unwrap();
        assert_eq!(encoded[0], 9);
        assert_eq!(encoded[1], 1);
        let (_, plaintext) = decode_connected_payload_v2(&encoded, &server).unwrap();
        assert_eq!(plaintext, message_center);
    }

    #[test]
    fn connected_payload_v2_accepts_authenticated_route_plaintext_message_center() {
        let (_, server) = peer_keys();
        let message_center = [PayloadModule::MessageCenter as u8, 0x08, 0x01];
        let encoded = encode_phys_reuse_payload_v2(9, false, &message_center).unwrap();
        let (destination, plaintext) = decode_connected_payload_v2(&encoded, &server).unwrap();
        assert_eq!(destination, 9);
        assert_eq!(plaintext, message_center);
    }

    #[test]
    fn connected_payload_v2_rejects_unknown_plaintext_module() {
        let (_, server) = peer_keys();
        let unknown = encode_phys_reuse_payload_v2(9, false, &[0xff, 0x08, 0x01]).unwrap();
        assert!(decode_connected_payload_v2(&unknown, &server).is_err());
    }

    #[test]
    fn raw_business_payload_v2_has_no_typed_module_prefix() {
        let (_, server) = peer_keys();
        let thumbnail_request = [0x08, 0x06, 0x42, 0x00];
        let encoded = encode_phys_reuse_payload_v2(9, false, &thumbnail_request).unwrap();

        // The generic decoder remains fail-closed for unknown plaintext
        // modules; only a route-specific caller may use the raw decoder.
        assert!(decode_connected_payload_v2(&encoded, &server).is_err());
        let (destination, plaintext) = decode_connected_raw_payload_v2(&encoded, &server).unwrap();
        assert_eq!(destination, 9);
        assert_eq!(plaintext, thumbnail_request);
    }

    #[test]
    fn wrong_direction_or_tampering_is_rejected() {
        let (client, server) = peer_keys();
        let encoded = encode_connected_payload(9, b"payload", &client).unwrap();
        assert!(decode_connected_payload(&encoded, &client).is_err());

        let mut tampered = encoded;
        *tampered.last_mut().unwrap() ^= 1;
        assert!(decode_connected_payload(&tampered, &server).is_err());
    }

    #[test]
    fn roundtrip() {
        let encoded = encode_module_payload(0x01, b"hello").unwrap();
        let (module, body) = decode_module_payload(&encoded).unwrap();
        assert_eq!(module, 0x01);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn empty_input_rejected() {
        assert!(decode_module_payload(&[]).is_err());
    }

    #[test]
    fn module_only_no_body_rejected() {
        assert!(decode_module_payload(&[0x01]).is_err());
    }

    #[test]
    fn oversized_body_rejected() {
        let body = vec![0u8; MAX_MODULE_PAYLOAD_LEN + 1];
        assert!(encode_module_payload(0, &body).is_err());
    }

    #[test]
    fn max_size_body_accepted() {
        let body = vec![0u8; MAX_MODULE_PAYLOAD_LEN];
        assert!(encode_module_payload(0, &body).is_ok());
    }

    #[test]
    fn module_byte_preserved() {
        for module in [0x00u8, 0x01, 0x7F, 0x80, 0xFF] {
            let encoded = encode_module_payload(module, b"x").unwrap();
            let (decoded, body) = decode_module_payload(&encoded).unwrap();
            assert_eq!(decoded, module, "module {module:#04x} not preserved");
            assert_eq!(body, b"x");
        }
    }

    #[test]
    fn confirmed_module_ids_are_exact() {
        assert_eq!(PayloadModule::Networking as u8, 0);
        assert_eq!(PayloadModule::MessageCenter as u8, 1);

        let encoded =
            encode_typed_module_payload(PayloadModule::MessageCenter, b"message").unwrap();
        let (module, body) = decode_typed_module_payload(&encoded).unwrap();
        assert_eq!(module, PayloadModule::MessageCenter);
        assert_eq!(body, b"message");
    }

    #[test]
    fn typed_decoder_rejects_unverified_modules() {
        assert!(decode_typed_module_payload(&[2, 1]).is_err());
        assert!(decode_typed_module_payload(&[0xFF, 1]).is_err());
    }
}
