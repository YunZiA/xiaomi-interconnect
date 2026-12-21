//! MiShare 外设特征值的业务适配；硬件驱动只接收通用服务定义。

use crate::services::file_transfer::protocol::DEFAULT_FILE_TRANSFER_PORT;
use interconnect_core::driver_api::{
    GattCharacteristicDefinition, GattPeripheralHandler, GattReadContext, GattReadMode,
    GattRequestError, GattResult, GattServiceDefinition,
};
use std::sync::{Arc, OnceLock};

/// 互传联盟广播服务 0x3331 使用的完整 UUID。
const DISCOVERY_SERVICE: u128 = 0x00003331_0000_1000_8000_008123456789;
const STATUS_SERVICE: u128 = 0x00009955_0000_1000_8000_00805f9b34fb;
const STATUS_READ: u128 = 0x00009954_0000_1000_8000_00805f9b34fb;
const P2P_WRITE: u128 = 0x00009953_0000_1000_8000_00805f9b34fb;

struct MiSharePeripheralHandler {
    device_name: Box<dyn Fn() -> String + Send + Sync>,
    wifi_info: Box<dyn Fn() -> (String, u32) + Send + Sync>,
    public_key: String,
    status_snapshot: OnceLock<Vec<u8>>,
}

impl MiSharePeripheralHandler {
    fn status(&self) -> Vec<u8> {
        let (mac, frequency) = (self.wifi_info)();
        serde_json::json!({
            "state": 0, "mac": mac, "frequency": frequency,
            "port": DEFAULT_FILE_TRANSFER_PORT, "key": self.public_key,
        })
        .to_string()
        .into_bytes()
    }
}

impl GattPeripheralHandler for MiSharePeripheralHandler {
    fn on_read(&self, ctx: &GattReadContext) -> GattResult<Vec<u8>> {
        match (ctx.service_uuid, ctx.characteristic_uuid) {
            (DISCOVERY_SERVICE, STATUS_SERVICE) => Ok(serde_json::json!({
                "name": (self.device_name)(), "port": DEFAULT_FILE_TRANSFER_PORT, "state": 0,
            })
            .to_string()
            .into_bytes()),
            (DISCOVERY_SERVICE | STATUS_SERVICE, STATUS_READ) => {
                // 原有 WinRT 静态特征在注册时共享同一份状态快照；BlueZ 读取时刷新。
                Ok(if ctx.connection.is_none() {
                    self.status_snapshot.get_or_init(|| self.status()).clone()
                } else {
                    self.status()
                })
            }
            _ => Err(GattRequestError::NotSupported),
        }
    }

    // 未接通 P2P 入站建链：沿用 trait 的默认拒绝写入，热点凭据不进入其他业务队列。
}

/// 每次外设运行构造新的业务密钥与服务定义；本机名称和网络状态由宿主供给。
pub(crate) fn peripheral_services(
    device_name: impl Fn() -> String + Send + Sync + 'static,
    wifi_info: impl Fn() -> (String, u32) + Send + Sync + 'static,
) -> Vec<GattServiceDefinition> {
    use base64::Engine;
    use p256::{elliptic_curve::Generate, pkcs8::EncodePublicKey};
    let secret = p256::SecretKey::generate_from_rng(&mut rand::rng());
    let public_key = secret.public_key().to_public_key_der().expect("P-256 SPKI 可编码");
    let handler: Arc<dyn GattPeripheralHandler> = Arc::new(MiSharePeripheralHandler {
        device_name: Box::new(device_name),
        wifi_info: Box::new(wifi_info),
        public_key: base64::engine::general_purpose::STANDARD.encode(public_key.as_bytes()),
        status_snapshot: OnceLock::new(),
    });
    let status = GattCharacteristicDefinition {
        uuid: STATUS_READ,
        read: GattReadMode::CacheAllowed,
        ..Default::default()
    };
    let p2p = GattCharacteristicDefinition {
        uuid: P2P_WRITE,
        write: true,
        write_without_response: true,
        ..Default::default()
    };
    vec![
        GattServiceDefinition {
            uuid: DISCOVERY_SERVICE,
            primary: true,
            advertise_connectable: false,
            characteristics: vec![
                GattCharacteristicDefinition {
                    uuid: STATUS_SERVICE,
                    read: GattReadMode::CacheAllowed,
                    ..Default::default()
                },
                status,
                p2p,
            ],
            handler: handler.clone(),
        },
        GattServiceDefinition {
            uuid: STATUS_SERVICE,
            primary: true,
            advertise_connectable: false,
            characteristics: vec![status, p2p],
            handler,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::{BleAddressKind, BleEndpointScope, GattPeripheralLifetime, GattWriteContext, GattWriteKind};

    #[tokio::test]
    async fn both_services_share_key_and_refuse_unimplemented_p2p_writes() {
        let services = peripheral_services(|| "示例电脑".into(), || ("fixture-mac".into(), 0));
        let lifetime = GattPeripheralLifetime::default();
        let endpoint = BleEndpointScope::default().issue(b"fixture".to_vec(), None, BleAddressKind::Unknown);
        let mut statuses = Vec::new();
        for service in &services {
            let read = service.handler.on_read(&GattReadContext {
                connection: None, service_uuid: service.uuid, characteristic_uuid: STATUS_READ, offset: 0,
            }).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&read).unwrap();
            assert_eq!(value["port"], DEFAULT_FILE_TRANSFER_PORT);
            assert!(!value["key"].as_str().unwrap().is_empty());
            statuses.push(value);
            let (connection, _) = lifetime.observe_connection(endpoint.clone(), service.handler.clone()).unwrap();
            let write = service.handler.on_write(&GattWriteContext {
                notifier: lifetime.notifier(&connection.id), connection,
                service_uuid: service.uuid, characteristic_uuid: P2P_WRITE,
                kind: GattWriteKind::WithResponse, offset: 0,
            }, b"fixture").await;
            assert_eq!(write, Err(GattRequestError::NotSupported));
        }
        assert_eq!(statuses[0], statuses[1]);
    }
}
