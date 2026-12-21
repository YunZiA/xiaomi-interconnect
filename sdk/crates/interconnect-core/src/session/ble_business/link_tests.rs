use super::*;
use crate::{
    domain::peer::PeerIdentity,
    wire::{
        logical_channel::{decode_protocol_logical_frame, encode_protocol_miconnect_frame},
        netbus_frame::{
            build_miconnect_physical_sync_response, decode_miconnect_frame,
            logi_conn_inner_frame::Frame, response_inner_frame, DeviceInfo,
            PhysConnSyncDeviceInfoResponseFrame,
        },
        trans_packet::decode_trans_packet,
    },
};

fn link(mode: BleOpening, quick: bool) -> BleBusinessLink {
    let keys = DirectionalD2dKeys::from_shared_session_key([7; 32]);
    let credential = ("fixture".into(), b"fixture-credential".to_vec());
    let mut auth = BleAuthentication::new(None, quick.then_some(&keys), quick.then_some(2));
    BleBusinessLink::prepare(
        &mut auth,
        1,
        77,
        &message_center_request(false),
        12_000,
        quick.then_some(2),
        quick.then_some(&credential),
        mode,
    )
    .unwrap()
}

fn response(result_code: u32, conn_private_data: Vec<u8>) -> Vec<u8> {
    build_miconnect_physical_sync_response(
        1,
        PhysConnSyncDeviceInfoResponseFrame {
            timestamp_ms: 1,
            conn_private_data,
            result_code,
            device_info: Some(DeviceInfo {
                device_id: "AABBCCDD".into(),
                device_name: "fixture".into(),
                device_type: 4,
                ..Default::default()
            }),
            local_medium_type: 2,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn clipboard_and_ring_inline_auth_and_transfer_request_only_open_once() {
    for mode in [BleOpening::InlineAuth, BleOpening::Request] {
        let mut link = link(mode, false);
        assert!(link.take_private_data().is_empty());
        let physical = response(0, vec![]);
        let opening = link.control(&physical).unwrap().unwrap().opening.unwrap();
        let packet = decode_trans_packet(opening).unwrap();
        let frame = decode_miconnect_frame(packet.payload)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .remove(0);
        assert!(matches!(
            decode_protocol_logical_frame(&frame, None).unwrap().frame,
            Some(Frame::Request(_))
        ));
        assert!(!link.on_timeout());
        assert!(link.control(&physical).unwrap().unwrap().opening.is_none());
    }
}

#[test]
fn reuse_timeout_and_late_response_cannot_duplicate_quick_opening() {
    for mode in [
        BleOpening::InlineAuth,
        BleOpening::Request,
        BleOpening::SyncOnly,
    ] {
        let mut link = link(mode, true);
        assert_eq!(
            link.wait_duration(|| panic!("尚未进入业务等待")),
            Duration::from_millis(450)
        );
        let private = link.take_private_data();
        assert!(!private.is_empty());
        assert!(link.take_private_data().is_empty());
        assert!(link.on_timeout());
        assert!(!link.on_timeout());
        assert_eq!(
            link.wait_duration(|| Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        let packet = decode_trans_packet(link.opening().unwrap()).unwrap();
        let frame = decode_miconnect_frame(packet.payload)
            .unwrap()
            .frame_v0
            .unwrap()
            .logi_conn_frames
            .remove(0);
        let Some(Frame::SyncInfo(sync)) =
            decode_protocol_logical_frame(&frame, None).unwrap().frame
        else {
            panic!("缺少快连首包");
        };
        assert_eq!(sync.timeout, 12_000);
        assert_eq!(sync.encode_to_vec(), private);
        assert!(link
            .control(&response(0, vec![]))
            .unwrap()
            .unwrap()
            .opening
            .is_none());
    }
}

#[test]
fn mirror_consumes_embedded_response_without_reopening_or_plaintext_fallback() {
    let embedded =
        encode_protocol_miconnect_frame(8, 1, 77, &response_inner_frame(Default::default()), None)
            .unwrap();
    let mut mirror = link(BleOpening::SyncOnly, true);
    let control = mirror.control(&response(0, embedded)).unwrap().unwrap();
    assert!(control.opening.is_none());
    assert_eq!(control.frames[0].logi_conn_id, 77);
    let mut missing = link(BleOpening::SyncOnly, false);
    assert!(missing.opening().is_none());
    assert!(missing
        .control(&response(0, vec![]))
        .unwrap()
        .unwrap()
        .opening
        .is_none());
}

#[test]
fn physical_rejection_is_not_an_acknowledgement_or_a_peer_disconnect() {
    let mut link = link(BleOpening::Request, true);
    let error = link.control(&response(42, vec![])).err().unwrap();
    assert!(error.to_string().contains("42"));
    assert!(!error.is::<crate::ble_proto::GattPeerDisconnected>());
}

#[test]
fn cached_identity_cannot_cross_key_rotation_or_an_unknown_initial_key() {
    let keys = DirectionalD2dKeys::from_shared_session_key([7; 32]);
    let peer = PeerIdentity::from_authenticated(Some("AABBCCDD"), "fixture-cert", None).unwrap();
    let mut auth = BleAuthentication::new(None, Some(&keys), Some(2));
    assert!(auth.verified_route_peer(None, Some(&peer)).is_none());
    assert_eq!(
        auth.verified_route_peer(Some(&keys), Some(&peer))
            .unwrap()
            .short_id,
        peer.short_id
    );
    auth.active_keys = Some(DirectionalD2dKeys::from_shared_session_key([8; 32]));
    assert!(auth.verified_route_peer(Some(&keys), Some(&peer)).is_none());
}
