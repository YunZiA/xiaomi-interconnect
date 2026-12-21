//! bluer 原生适配器与注册句柄实现。

use super::{Advertisement, AdvertisementBackend, PlatformAdapter, Registration};
use anyhow::{Context, Result};
use interconnect_core::driver_api::{BleAdapterInfo, BleAddress, BoxFuture};

use super::remote_binding::implement_remote_binding;

fn discovery_event(event: bluer::AdapterEvent) -> Option<DiscoveryEvent> {
    match event {
        bluer::AdapterEvent::DeviceAdded(address) => {
            Some(DiscoveryEvent::Added(BleAddress(address.0)))
        }
        bluer::AdapterEvent::DeviceRemoved(address) => {
            Some(DiscoveryEvent::Removed(BleAddress(address.0)))
        }
        bluer::AdapterEvent::PropertyChanged(_) => {
            tracing::debug!("Discovery stream emitted non-device event");
            None
        }
    }
}

fn device_change(event: bluer::DeviceEvent) -> Option<DeviceChange> {
    use bluer::DeviceProperty as Property;
    match event {
        bluer::DeviceEvent::PropertyChanged(
            Property::ServiceData(_) | Property::ManufacturerData(_),
        ) => Some(DeviceChange::Advertisement),
        bluer::DeviceEvent::PropertyChanged(Property::Rssi(_)) => Some(DeviceChange::Rssi),
        bluer::DeviceEvent::PropertyChanged(Property::Connected(connected)) => {
            Some(DeviceChange::Connected(connected))
        }
        _ => None,
    }
}

implement_remote_binding!(bluer, discovery_event, device_change);

use super::local_binding::implement_local_binding;

fn control_event(
    event: bluer::gatt::local::CharacteristicControlEvent,
) -> Option<Box<dyn NotificationWriter>> {
    use bluer::gatt::local::{CharacteristicControlEvent, ReqError};
    match event {
        CharacteristicControlEvent::Notify(writer) => Some(Box::new(writer)),
        CharacteristicControlEvent::Write(request) => {
            request.reject(ReqError::NotSupported);
            None
        }
    }
}

implement_local_binding!(bluer, control_event);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_events_preserve_endpoint_and_disconnection() {
        let address = BleAddress([2, 0, 0, 0, 0, 1]);
        assert_eq!(
            discovery_event(bluer::AdapterEvent::DeviceAdded(bluer::Address(address.0))),
            Some(DiscoveryEvent::Added(address))
        );
        assert_eq!(
            discovery_event(bluer::AdapterEvent::DeviceRemoved(bluer::Address(
                address.0
            ))),
            Some(DiscoveryEvent::Removed(address))
        );
        assert_eq!(
            device_change(bluer::DeviceEvent::PropertyChanged(
                bluer::DeviceProperty::Connected(false)
            )),
            Some(DeviceChange::Connected(false))
        );
        assert_eq!(
            device_change(bluer::DeviceEvent::PropertyChanged(
                bluer::DeviceProperty::ManufacturerData(HashMap::new())
            )),
            Some(DeviceChange::Advertisement)
        );
    }
}

impl Registration for bluer::adv::AdvertisementHandle {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
        })
    }
}

impl Registration for bluer::gatt::local::ApplicationHandle {
    fn unregister(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
        })
    }
}

impl PlatformAdapter for bluer::Adapter {
    fn info(&self) -> BoxFuture<'_, Result<BleAdapterInfo>> {
        Box::pin(async move {
            let address = BleAddress(self.address().await.context("读取蓝牙地址失败")?.0);
            Ok(BleAdapterInfo {
                name: self.name().into(),
                address: (address != BleAddress::default()).then_some(address),
                powered: self.is_powered().await.unwrap_or(false),
                discoverable: self.is_discoverable().await.unwrap_or(false),
                pairable: self.is_pairable().await.unwrap_or(false),
            })
        })
    }

    fn power_on_if_needed(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if !self.is_powered().await.unwrap_or(false) {
                self.set_powered(true).await.context("开启蓝牙适配器失败")?;
            }
            Ok(())
        })
    }

    fn manufacturer_advertising_supported(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.active_advertising_instances().await.is_ok() })
    }

    fn connected(&self, address: BleAddress) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            match self.device(bluer::Address(address.0)) {
                Ok(device) => device.is_connected().await.unwrap_or(false),
                Err(_) => false,
            }
        })
    }
}

impl AdvertisementBackend for bluer::Adapter {
    fn register_broadcast(
        &self,
        advertisement: Advertisement,
    ) -> BoxFuture<'_, Result<Box<dyn Registration>>> {
        Box::pin(async move {
            let handle = self
                .advertise(bluer::adv::Advertisement {
                    advertisement_type: bluer::adv::Type::Peripheral,
                    service_uuids: advertisement.service_uuids,
                    service_data: advertisement.service_data,
                    manufacturer_data: advertisement.manufacturer_data,
                    discoverable: advertisement.discoverable,
                    local_name: advertisement.local_name,
                    timeout: advertisement.timeout,
                    min_interval: advertisement.min_interval,
                    max_interval: advertisement.max_interval,
                    secondary_channel: None,
                    ..Default::default()
                })
                .await?;
            Ok(Box::new(handle) as Box<dyn Registration>)
        })
    }
}
