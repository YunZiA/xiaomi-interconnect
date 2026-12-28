//! 两种原生绑定的远端操作都经过显式中立契约；重复的叶级转发集中于此。

// 仅减少相同的原生属性/ATT 调用转发。每个后端分别实现地址和事件转换，
// 共享角色不接触任何原生类型，也不需要依赖被选中的绑定。
macro_rules! implement_remote_binding {
    ($binding:ident, $discovery_event:path, $device_change:path) => {
        use super::remote::{
            AddressType, DeviceChange, DiscoveryBackend, DiscoveryEvent, EventStream,
            RemoteCharacteristic, RemoteDevice, RemoteService,
        };
        use std::{collections::HashMap, sync::Arc};
        use tokio_stream::StreamExt;
        use uuid::Uuid;

        impl DiscoveryBackend for $binding::Adapter {
            fn le_initiating(&self, address: BleAddress) -> Option<bool> {
                super::controller::initiating(self.name(), address)
            }

            fn set_discovery_filter(&self, duplicate_data: bool) -> BoxFuture<'_, Result<()>> {
                Box::pin(async move {
                    Ok(self
                        .set_discovery_filter($binding::DiscoveryFilter {
                            transport: $binding::DiscoveryTransport::Le,
                            duplicate_data,
                            ..Default::default()
                        })
                        .await?)
                })
            }

            fn discover_devices(&self) -> BoxFuture<'_, Result<EventStream<'_, DiscoveryEvent>>> {
                Box::pin(async move {
                    let events = self.discover_devices().await?.filter_map($discovery_event);
                    Ok(Box::pin(events) as EventStream<'_, DiscoveryEvent>)
                })
            }

            fn device_addresses(&self) -> BoxFuture<'_, Result<Vec<BleAddress>>> {
                Box::pin(async move {
                    Ok(self
                        .device_addresses()
                        .await?
                        .into_iter()
                        .map(|address| BleAddress(address.0))
                        .collect())
                })
            }

            fn device(&self, address: BleAddress) -> Result<Arc<dyn RemoteDevice>> {
                Ok(Arc::new(self.device($binding::Address(address.0))?))
            }

            fn connect_public_le(
                &self,
                address: BleAddress,
            ) -> BoxFuture<'_, Result<Arc<dyn RemoteDevice>>> {
                Box::pin(async move {
                    Ok(Arc::new(
                        self.connect_device(
                            $binding::Address(address.0),
                            $binding::AddressType::LePublic,
                        )
                        .await?,
                    ) as Arc<dyn RemoteDevice>)
                })
            }
        }

        impl RemoteDevice for $binding::Device {
            fn address(&self) -> BleAddress {
                BleAddress(self.address().0)
            }

            fn address_type(&self) -> BoxFuture<'_, Result<AddressType>> {
                Box::pin(async move {
                    Ok(match self.address_type().await? {
                        $binding::AddressType::BrEdr => AddressType::BrEdr,
                        $binding::AddressType::LePublic => AddressType::LePublic,
                        $binding::AddressType::LeRandom => AddressType::LeRandom,
                    })
                })
            }

            fn is_connected(&self) -> BoxFuture<'_, Result<bool>> {
                Box::pin(async move { Ok(self.is_connected().await?) })
            }

            fn connect(&self) -> BoxFuture<'_, Result<()>> {
                Box::pin(async move { Ok(self.connect().await?) })
            }

            fn is_services_resolved(&self) -> BoxFuture<'_, Result<bool>> {
                Box::pin(async move { Ok(self.is_services_resolved().await?) })
            }

            fn rssi(&self) -> BoxFuture<'_, Result<Option<i16>>> {
                Box::pin(async move { Ok(self.rssi().await?) })
            }

            fn name(&self) -> BoxFuture<'_, Result<Option<String>>> {
                Box::pin(async move { Ok(self.name().await?) })
            }

            fn alias(&self) -> BoxFuture<'_, Result<String>> {
                Box::pin(async move { Ok(self.alias().await?) })
            }

            fn service_data(&self) -> BoxFuture<'_, Result<Option<HashMap<Uuid, Vec<u8>>>>> {
                Box::pin(async move { Ok(self.service_data().await?) })
            }

            fn manufacturer_data(&self) -> BoxFuture<'_, Result<Option<HashMap<u16, Vec<u8>>>>> {
                Box::pin(async move { Ok(self.manufacturer_data().await?) })
            }

            fn events(&self) -> BoxFuture<'_, Result<EventStream<'_, DeviceChange>>> {
                Box::pin(async move {
                    let events = self.events().await?.filter_map($device_change);
                    Ok(Box::pin(events) as EventStream<'_, DeviceChange>)
                })
            }

            fn services(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteService>>>> {
                Box::pin(async move {
                    Ok(self
                        .services()
                        .await?
                        .into_iter()
                        .map(|service| Box::new(service) as Box<dyn RemoteService>)
                        .collect())
                })
            }
        }

        impl RemoteService for $binding::gatt::remote::Service {
            fn uuid(&self) -> BoxFuture<'_, Result<Uuid>> {
                Box::pin(async move { Ok(self.uuid().await?) })
            }

            fn characteristics(&self) -> BoxFuture<'_, Result<Vec<Box<dyn RemoteCharacteristic>>>> {
                Box::pin(async move {
                    Ok(self
                        .characteristics()
                        .await?
                        .into_iter()
                        .map(|characteristic| {
                            Box::new(characteristic) as Box<dyn RemoteCharacteristic>
                        })
                        .collect())
                })
            }
        }

        impl RemoteCharacteristic for $binding::gatt::remote::Characteristic {
            fn uuid(&self) -> BoxFuture<'_, Result<Uuid>> {
                Box::pin(async move { Ok(self.uuid().await?) })
            }

            fn write<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>> {
                Box::pin(async move { Ok(self.write(data).await?) })
            }

            fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<()>> {
                Box::pin(async move {
                    Ok(self
                        .write_ext(
                            data,
                            &$binding::gatt::remote::CharacteristicWriteRequest {
                                op_type: $binding::gatt::WriteOp::Request,
                                ..Default::default()
                            },
                        )
                        .await?)
                })
            }

            fn notify(&self) -> BoxFuture<'_, Result<EventStream<'static, Vec<u8>>>> {
                Box::pin(async move {
                    Ok(Box::pin(self.notify().await?) as EventStream<'static, Vec<u8>>)
                })
            }

            fn enable_client_configuration(&self) -> BoxFuture<'_, ()> {
                Box::pin(async move {
                    if let Ok(descriptors) = self.descriptors().await {
                        let cccd_uuid = Uuid::from_u128(0x00002902_0000_1000_8000_00805f9b34fb);
                        for descriptor in descriptors {
                            if descriptor.uuid().await.ok() == Some(cccd_uuid) {
                                let _ = descriptor.write(&[0x01, 0x00]).await;
                                break;
                            }
                        }
                    }
                })
            }
        }
    };
}

pub(super) use implement_remote_binding;
