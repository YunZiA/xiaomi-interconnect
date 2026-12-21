//! In-memory end-to-end replay of the Xiaomi same-account handshake chain.
//!
//! `SameAccountClientHandshake` and `SameAccountServerHandshake` are driven
//! directly against each other: every payload one side emits is recorded and
//! fed into the peer until both report `Complete`. Two accounts are covered:
//!
//! * first contact — no trusted peer exists, so the chain is a single
//!   `AccountPairType4` stage (handshake type 2, `AccountPair` messages);
//! * trusted reconnect — the client is built with the `TrustedPeerCredential`
//!   resolved for the server in the first run (and the server resolves the
//!   saved client credential at Auth ClientFinished), so `AuthType4`
//!   (handshake type 4, `Auth` messages) precedes `AccountPairType4`.
//!
//! Each stage exchanges four flights: ClientNotify, ServerNotify,
//! ClientFinished, ServerFinished. The test asserts that exact wire order, the
//! agreed session key, and that a corrupted flight fails closed with `Err`.

use clipboard_sync_native::continuity::{
    auth::{
        account_pair::SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
        chain::{
            SameAccountClientHandshake, SameAccountClientPhase, SameAccountServerHandshake,
            SameAccountServerPhase,
        },
        key_agree::{HandshakeFrame, HandshakeMessageType},
        trusted_auth::{TrustedPeerCredential, SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE},
    },
    identity::{
        cert_enrol::DeviceIdentity,
        x509::{encode_pem_certificate, XiaomiCertificateSubject},
    },
};
use p256::ecdsa::{signature::Signer, Signature as P256Signature, SigningKey};

const ACCOUNT_UID: &str = "same_user";
const CLIENT_DID: &str = "linux_pc";
const SERVER_DID: &str = "xiaomi_phone";
const CLIENT_PRIVATE_DATA: &[u8] = b"client-final-private-data";
const SERVER_PRIVATE_DATA: &[u8] = b"server-final-private-data";

struct TestAccounts {
    client: DeviceIdentity,
    server: DeviceIdentity,
}

/// Enrolled client/server identities signed by one shared level-2 issuer.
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
        client: identity(ACCOUNT_UID, CLIENT_DID, 2, &level2_key, &level2_der, 2),
        server: identity(ACCOUNT_UID, SERVER_DID, 3, &level2_key, &level2_der, 3),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    ClientToServer,
    ServerToClient,
}

/// One recorded flight: direction plus the parsed outer HandshakeFrame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flight {
    direction: Direction,
    handshake_type: u32,
    msg_type: HandshakeMessageType,
}

fn record(flights: &mut Vec<Flight>, direction: Direction, payload: &[u8]) {
    let frame = HandshakeFrame::parse(payload).expect("recorded flight must parse");
    flights.push(Flight {
        direction,
        handshake_type: frame.handshake_type,
        msg_type: frame.msg_type,
    });
}

/// Shuttle payloads until both sides complete, recording every flight.
fn drive_chain(
    client: &mut SameAccountClientHandshake,
    server: &mut SameAccountServerHandshake,
) -> Vec<Flight> {
    let mut flights = Vec::new();
    let mut payload = client.start().expect("client start");
    loop {
        record(&mut flights, Direction::ClientToServer, &payload);
        let response = server
            .handle_client_payload(&payload)
            .expect("server accepts client payload");
        record(&mut flights, Direction::ServerToClient, &response);
        match client
            .handle_server_payload(&response)
            .expect("client accepts server payload")
        {
            Some(next) => payload = next,
            None => break,
        }
    }
    flights
}

/// Assert the recorded wire matches the chain's documented flight order:
/// every stage is exactly ClientNotify → ServerNotify → ClientFinished →
/// ServerFinished on one handshake type, and AuthType4 always precedes
/// AccountPairType4.
fn assert_flight_order(flights: &[Flight], expected_types: &[u32]) {
    // One stage is four flights alternating C→S, S→C; msg_type is constant
    // per handshake type (Auth flights carry MessageType::Auth, AccountPair
    // flights carry MessageType::AccountPair).
    let mut expected = Vec::new();
    for handshake_type in expected_types {
        let msg_type = match *handshake_type {
            SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE => HandshakeMessageType::Auth,
            SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE => HandshakeMessageType::AccountPair,
            other => panic!("unexpected handshake type {other} in expectation"),
        };
        for direction in [
            Direction::ClientToServer,
            Direction::ServerToClient,
            Direction::ClientToServer,
            Direction::ServerToClient,
        ] {
            expected.push(Flight {
                direction,
                handshake_type: *handshake_type,
                msg_type,
            });
        }
    }
    assert_eq!(flights, expected.as_slice(), "chain flight order");

    // Auth flights must strictly precede account-pair flights.
    let last_auth = flights
        .iter()
        .rposition(|flight| flight.handshake_type == SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE);
    let first_pair = flights
        .iter()
        .position(|flight| flight.handshake_type == SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE);
    match (last_auth, first_pair) {
        (Some(auth), Some(pair)) => assert!(auth < pair, "auth flights must precede pairing"),
        (None, Some(_)) => {}
        _ => panic!("recorded flights are missing expected stages"),
    }
}

fn first_contact_identities() -> (DeviceIdentity, DeviceIdentity) {
    let accounts = test_accounts();
    (accounts.client, accounts.server)
}

/// Run the full first-contact chain and return the completed handshakes plus
/// the recorded flight list.
fn run_first_contact(
    client_identity: &DeviceIdentity,
    server_identity: &DeviceIdentity,
) -> (
    SameAccountClientHandshake,
    SameAccountServerHandshake,
    Vec<Flight>,
) {
    let mut client = SameAccountClientHandshake::new(
        client_identity.clone(),
        CLIENT_PRIVATE_DATA.to_vec(),
        None,
    )
    .expect("first-contact client");
    let mut server = SameAccountServerHandshake::new(
        server_identity.clone(),
        SERVER_PRIVATE_DATA.to_vec(),
        None,
    )
    .expect("first-contact server");

    assert_eq!(client.phase(), SameAccountClientPhase::NotStarted);
    assert!(!client.uses_trusted_auth());
    assert_eq!(
        server.phase(),
        SameAccountServerPhase::WaitInitialClientNotify
    );

    let flights = drive_chain(&mut client, &mut server);
    (client, server, flights)
}

#[test]
fn first_contact_runs_account_pair_only() {
    let (client_identity, server_identity) = first_contact_identities();
    let (client, server, flights) = run_first_contact(&client_identity, &server_identity);

    // Documented structure: one AccountPairType4 stage = four flights, no auth.
    assert_eq!(flights.len(), 4);
    assert_flight_order(&flights, &[SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE]);

    assert_eq!(client.phase(), SameAccountClientPhase::Complete);
    assert_eq!(server.phase(), SameAccountServerPhase::Complete);

    // Both sides derive the identical transport session key.
    let client_key = client.session_key().expect("client session key");
    let server_key = server.session_key().expect("server session key");
    assert_eq!(client_key, server_key);

    // Both sides authenticated and recorded the peer certificate identity.
    assert_eq!(client.peer().unwrap().subject.did, SERVER_DID);
    assert_eq!(server.peer().unwrap().subject.did, CLIENT_DID);
    assert_eq!(client.trusted_peer().unwrap().did, SERVER_DID);
    assert_eq!(server.trusted_peer().unwrap().did, CLIENT_DID);

    // Per-stage private data crossed to the opposite side.
    assert_eq!(client.peer_private_data(), Some(SERVER_PRIVATE_DATA));
    assert_eq!(server.peer_private_data(), Some(CLIENT_PRIVATE_DATA));
}

#[test]
fn trusted_peer_reconnect_runs_auth_then_account_pair() {
    let (client_identity, server_identity) = first_contact_identities();

    // First contact establishes the saved credentials on both sides.
    let (client, server, _) = run_first_contact(&client_identity, &server_identity);
    // The credential the server resolved for itself in run one, i.e. the one
    // the client persisted for the server.
    let server_credential: TrustedPeerCredential = client
        .trusted_peer()
        .expect("client resolved server credential");
    // The credential the server resolved for the client in run one.
    let client_credential: TrustedPeerCredential = server
        .trusted_peer()
        .expect("server resolved client credential");

    let mut client = SameAccountClientHandshake::new(
        client_identity,
        CLIENT_PRIVATE_DATA.to_vec(),
        Some(server_credential),
    )
    .expect("trusted client");
    // The phone's trusted-mode first flight is anonymous, so a real server
    // resolves the saved peer at Auth ClientFinished from its candidate list.
    let mut server = SameAccountServerHandshake::with_peer_candidates(
        server_identity,
        SERVER_PRIVATE_DATA.to_vec(),
        None,
        vec![client_credential],
    )
    .expect("trusted server");

    assert!(client.uses_trusted_auth());
    let flights = drive_chain(&mut client, &mut server);

    // Documented structure: AuthType4 stage (four flights) then
    // AccountPairType4 stage (four flights).
    assert_eq!(flights.len(), 8);
    assert_flight_order(
        &flights,
        &[
            SAME_ACCOUNT_AUTH_HANDSHAKE_TYPE,
            SAME_ACCOUNT_PAIR_HANDSHAKE_TYPE,
        ],
    );

    assert_eq!(client.phase(), SameAccountClientPhase::Complete);
    assert_eq!(server.phase(), SameAccountServerPhase::Complete);

    let client_key = client.session_key().expect("client session key");
    let server_key = server.session_key().expect("server session key");
    assert_eq!(client_key, server_key);

    assert_eq!(client.peer().unwrap().subject.did, SERVER_DID);
    assert_eq!(server.peer().unwrap().subject.did, CLIENT_DID);
    assert_eq!(client.trusted_peer().unwrap().did, SERVER_DID);
    assert_eq!(server.trusted_peer().unwrap().did, CLIENT_DID);
    assert_eq!(client.peer_private_data(), Some(SERVER_PRIVATE_DATA));
    assert_eq!(server.peer_private_data(), Some(CLIENT_PRIVATE_DATA));
}

#[test]
fn tampered_flights_fail_closed() {
    // Corrupt a client→server flight mid-payload: the server must return Err.
    let (client_identity, server_identity) = first_contact_identities();
    let mut client =
        SameAccountClientHandshake::new(client_identity.clone(), Vec::new(), None).unwrap();
    let mut server =
        SameAccountServerHandshake::new(server_identity.clone(), Vec::new(), None).unwrap();

    let notify = client.start().unwrap();
    let server_notify = server.handle_client_payload(&notify).unwrap();
    let mut finished = client
        .handle_server_payload(&server_notify)
        .unwrap()
        .unwrap();
    let mid = finished.len() / 2;
    finished[mid] ^= 0x01;
    assert!(
        server.handle_client_payload(&finished).is_err(),
        "server must reject a corrupted ClientFinished"
    );
    assert_eq!(server.phase(), SameAccountServerPhase::Failed);

    // Corrupt a server→client flight mid-payload: the client must return Err.
    let mut client = SameAccountClientHandshake::new(client_identity, Vec::new(), None).unwrap();
    let mut server = SameAccountServerHandshake::new(server_identity, Vec::new(), None).unwrap();
    let notify = client.start().unwrap();
    let mut server_notify = server.handle_client_payload(&notify).unwrap();
    let mid = server_notify.len() / 2;
    server_notify[mid] ^= 0x01;
    assert!(
        client.handle_server_payload(&server_notify).is_err(),
        "client must reject a corrupted ServerNotify"
    );
    assert_eq!(client.phase(), SameAccountClientPhase::Failed);
}

// ---------------------------------------------------------------------------
// Fixture crypto. The crate's own certificate fixtures live in
// `xiaomi_x509::test_support`, which is `#[cfg(test)]`/`pub(crate)` and so
// unreachable from an integration test; this is the same minimal DER writer.
// ---------------------------------------------------------------------------

fn private_key(value: u8) -> SigningKey {
    let mut scalar = [0u8; 32];
    scalar[31] = value;
    SigningKey::from_bytes((&scalar).into()).expect("test scalar")
}

fn make_certificate(
    subject_cn: &str,
    subject_key: &SigningKey,
    issuer_cn: &str,
    issuer_key: &SigningKey,
    serial: u8,
) -> Vec<u8> {
    const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
    const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

    fn oid(content: &[u8]) -> Vec<u8> {
        tlv(0x06, content)
    }
    fn integer(content: &[u8]) -> Vec<u8> {
        tlv(0x02, content)
    }
    fn bit_string(content: &[u8]) -> Vec<u8> {
        let mut value = Vec::with_capacity(content.len() + 1);
        value.push(0);
        value.extend_from_slice(content);
        tlv(0x03, &value)
    }
    fn sequence(values: &[Vec<u8>]) -> Vec<u8> {
        let total_len: usize = values.iter().map(Vec::len).sum();
        let mut content = Vec::with_capacity(total_len);
        for value in values {
            content.extend_from_slice(value);
        }
        tlv(0x30, &content)
    }
    fn name(common_name: &str) -> Vec<u8> {
        let attribute = sequence(&[oid(OID_COMMON_NAME), tlv(0x0c, common_name.as_bytes())]);
        sequence(&[tlv(0x31, &attribute)])
    }

    let signature_algorithm = sequence(&[oid(OID_ECDSA_WITH_SHA256)]);
    let subject_public_key = subject_key
        .verifying_key()
        .to_encoded_point(false)
        .as_bytes()
        .to_vec();
    let spki_algorithm = sequence(&[oid(OID_EC_PUBLIC_KEY), oid(OID_PRIME256V1)]);
    let spki = sequence(&[spki_algorithm, bit_string(&subject_public_key)]);
    let validity = sequence(&[tlv(0x17, b"200101000000Z"), tlv(0x17, b"491231235959Z")]);
    let version = tlv(0xa0, &integer(&[2]));
    let serial = integer(&[serial.max(1)]);
    let tbs = sequence(&[
        version,
        serial,
        signature_algorithm.clone(),
        name(issuer_cn),
        validity,
        name(subject_cn),
        spki,
    ]);
    let signature: P256Signature = issuer_key.sign(&tbs);
    sequence(&[
        tbs,
        signature_algorithm,
        bit_string(signature.to_der().as_bytes()),
    ])
}

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(content.len() + 6);
    output.push(tag);
    if content.len() < 128 {
        output.push(content.len() as u8);
    } else {
        let bytes = content.len().to_be_bytes();
        let first = bytes.iter().position(|byte| *byte != 0).unwrap();
        let length_bytes = &bytes[first..];
        output.push(0x80 | length_bytes.len() as u8);
        output.extend_from_slice(length_bytes);
    }
    output.extend_from_slice(content);
    output
}
