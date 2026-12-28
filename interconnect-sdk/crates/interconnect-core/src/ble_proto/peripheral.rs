//! Continuity GATT 外设的线路适配。驱动收发原始 ATT 特征值，分帧与重组在此处理。

use super::ingress::{encode_ble_0x55aa_fragments, InboundGattPacket, PeerReassemblers};
use super::encode_fdaa_payload;
use crate::driver_api::{
    BoxFuture, GattCharacteristicDefinition, GattNotification, GattNotificationTarget,
    GattNotifyMode, GattPeripheralHandler, GattRequestError, GattResult, GattServiceDefinition,
    GattWriteContext, GattConnectionId,
};
use crate::util::lock_policy::CacheMutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::wire::ble_constants::*;

const FCC0: u128 = XIAOMI_BLE_SERVICE_UUID_FCC0.as_u128();
const FDAA: u128 = XIAOMI_BLE_SERVICE_UUID.as_u128();
const FCC0_WRITE: u128 = GATT_CHAR_FCC0_WRITE_UUID.as_u128();
const FCC0_NOTIFY: u128 = GATT_CHAR_FCC0_NOTIFY_UUID.as_u128();
const FDAA_WRITE: u128 = GATT_CHAR_PRIMARY_UUID.as_u128();
const FDAA_NOTIFY: u128 = GATT_CHAR_NOTIFY_UUID.as_u128();

struct ContinuityPeripheralHandler {
    inbound: mpsc::Sender<InboundGattPacket>,
    reassemblers: CacheMutex<PeerReassemblers>,
}

impl GattPeripheralHandler for ContinuityPeripheralHandler {
    fn on_disconnected(&self, connection: &GattConnectionId) {
        self.reassemblers.lock().remove(&connection.0);
    }

    fn on_write<'a>(
        &'a self,
        ctx: &'a GattWriteContext,
        data: &'a [u8],
    ) -> BoxFuture<'a, GattResult<()>> {
        Box::pin(async move {
            if ctx.offset != 0 {
                return Err(GattRequestError::InvalidOffset);
            }
            if ctx.connection.id.0.is_empty() {
                return Err(GattRequestError::Failed);
            }
            if !matches!((ctx.service_uuid, ctx.characteristic_uuid), (FCC0, FCC0_WRITE) | (FDAA, FDAA_WRITE)) {
                return Err(GattRequestError::NotSupported);
            }
            let completed = self.reassemblers.lock().feed(&ctx.connection.id.0, data);
            if let Some(packet) = completed {
                self.inbound.send(packet).await.map_err(|_| GattRequestError::Disconnected)?;
            }
            Ok(())
        })
    }
}

/// 每次启动构造全新的通用服务定义与分片状态；两个服务及其各自的连接均隔离。
pub fn continuity_gatt_services(inbound: mpsc::Sender<InboundGattPacket>) -> Vec<GattServiceDefinition> {
    [(FCC0, FCC0_WRITE, FCC0_NOTIFY), (FDAA, FDAA_WRITE, FDAA_NOTIFY)]
        .into_iter()
        .map(|(service, write, notify)| GattServiceDefinition {
            uuid: service,
            primary: true,
            advertise_connectable: service == FCC0,
            characteristics: vec![
                GattCharacteristicDefinition {
                    uuid: write,
                    write: true,
                    write_without_response: true,
                    notify: if service == FDAA { GattNotifyMode::Io } else { GattNotifyMode::None },
                    ..Default::default()
                },
                GattCharacteristicDefinition {
                    uuid: notify,
                    notify: GattNotifyMode::Managed,
                    // BlueZ 没有可查询的 ATT 通知容量：原有 FCC0 400B 载荷 + 8B 帧头，
                    // FDAA 按 400B 裸片段发送。WinRT 以实际协商容量覆盖此提示。
                    notification_capacity_hint: if service == FCC0 { 408 } else { 400 },
                    notification_queue_capacity: if service == FCC0 { 32 } else { 16 },
                    ..Default::default()
                },
            ],
            handler: Arc::new(ContinuityPeripheralHandler {
                inbound: inbound.clone(),
                reassemblers: CacheMutex::new_default("GATT 外设分片重组器"),
            }),
        })
        .collect()
}

/// 将线路载荷转换为两个候选服务的通知请求，驱动按实际订阅状态发送。
pub fn continuity_gatt_notifications(
    payload: &[u8],
    reset_sequence: bool,
    target: GattNotificationTarget,
) -> Vec<GattNotification> {
    let payload = Arc::<[u8]>::from(payload);
    let fcc0_payload = payload.clone();
    vec![
        GattNotification {
            service_uuid: FCC0,
            characteristic_uuid: FCC0_NOTIFY,
            target: target.clone(),
            reset_sequence,
            frames: Arc::new(move |capacity, seq| {
                encode_ble_0x55aa_fragments(&fcc0_payload, seq, capacity.saturating_sub(8).max(1))
            }),
            inter_fragment_delay: Duration::from_millis(12),
            after_batch_delay: Duration::from_millis(10),
        },
        GattNotification {
            service_uuid: FDAA,
            characteristic_uuid: FDAA_NOTIFY,
            target,
            reset_sequence: false,
            frames: Arc::new(move |capacity, _| {
                encode_fdaa_payload(&payload).chunks(capacity.max(1)).map(<[u8]>::to_vec).collect()
            }),
            inter_fragment_delay: Duration::ZERO,
            after_batch_delay: Duration::ZERO,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{BleAddressKind, BleEndpointScope, GattPeripheralLifetime, GattWriteKind};

    fn context(lifetime: &GattPeripheralLifetime, scope: &BleEndpointScope, peer: &str,
        definition: &GattServiceDefinition, characteristic: u128) -> GattWriteContext {
        let (connection, _) = lifetime.observe_connection(
            scope.issue(peer.as_bytes().to_vec(), None, BleAddressKind::Unknown),
            definition.handler.clone(),
        ).unwrap();
        GattWriteContext {
            notifier: lifetime.notifier(&connection.id),
            connection,
            service_uuid: definition.uuid,
            characteristic_uuid: characteristic,
            kind: GattWriteKind::WithResponse,
            offset: 0,
        }
    }

    #[tokio::test]
    async fn service_and_connection_fragment_state_are_independent() {
        let (tx, mut rx) = mpsc::channel(4);
        let services = continuity_gatt_services(tx);
        let lifetime = GattPeripheralLifetime::default();
        let scope = BleEndpointScope::default();
        let peer_a = context(&lifetime, &scope, "fixture-a", &services[0], FCC0_WRITE);
        let peer_b = context(&lifetime, &scope, "fixture-b", &services[0], FCC0_WRITE);
        let peer_legacy = context(&lifetime, &scope, "fixture-a", &services[1], FDAA_WRITE);
        let a = encode_ble_0x55aa_fragments(b"abcd", 1, 2);
        let b = encode_ble_0x55aa_fragments(b"efgh", 1, 2);
        let legacy = encode_fdaa_payload(b"ijk");
        services[0].handler.on_write(&peer_a, &a[0]).await.unwrap();
        services[0].handler.on_write(&peer_b, &b[0]).await.unwrap();
        services[1].handler.on_write(&peer_legacy, &legacy[..4]).await.unwrap();
        assert!(rx.try_recv().is_err());
        services[0].handler.on_write(&peer_a, &a[1]).await.unwrap();
        services[1].handler.on_write(&peer_legacy, &legacy[4..]).await.unwrap();
        services[0].handler.on_write(&peer_b, &b[1]).await.unwrap();
        for (peer, expected) in [(&peer_a.connection.id.0, b"abcd".as_slice()), (&peer_legacy.connection.id.0, b"ijk"), (&peer_b.connection.id.0, b"efgh")] {
            let packet = rx.recv().await.unwrap();
            assert_eq!((packet.peer.as_str(), packet.payload.as_slice()), (peer.as_str(), expected));
        }
    }

    #[test]
    fn continuity_notifications_follow_actual_capacity_and_sequence() {
        let payload = vec![1; 1000];
        let notifications = continuity_gatt_notifications(&payload, true, GattNotificationTarget::AllSubscribers);
        for capacity in [20, 408, 517] {
            for notification in &notifications {
                let frames = (notification.frames)(capacity, 42);
                assert!(frames.iter().all(|frame| frame.len() <= capacity));
                let mut reassembler = super::super::GattFrameReassembler::new();
                let recovered = frames.iter().find_map(|frame| reassembler.feed(frame)).unwrap();
                assert_eq!(recovered, payload);
            }
        }
        assert!(notifications[0].reset_sequence);
        assert!(!notifications[1].reset_sequence);
    }
}
