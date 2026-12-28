//! BlueZ Device1 属性、事件与服务发现。

use super::{gatt::remote::Service, *};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum AddressType {
    BrEdr,
    LePublic,
    LeRandom,
}

impl AddressType {
    pub(super) fn wire_name(self) -> &'static str {
        match self {
            Self::BrEdr => "bredr",
            Self::LePublic => "public",
            Self::LeRandom => "random",
        }
    }
}

#[derive(Debug)]
pub(in super::super) enum DeviceProperty {
    ServiceData(()),
    ManufacturerData(()),
    Rssi(()),
    Connected(bool),
}

#[derive(Debug)]
pub(in super::super) enum DeviceEvent {
    PropertyChanged(DeviceProperty),
}

#[derive(Clone)]
pub(in super::super) struct Device {
    bus: Bus,
    path: String,
    address: Address,
}

impl Device {
    pub(super) fn new(bus: Bus, path: String, address: Address) -> Self {
        Self { bus, path, address }
    }
    pub fn address(&self) -> Address {
        self.address
    }
    pub async fn is_connected(&self) -> Result<bool> {
        self.bus.property(&self.path, DEVICE, "Connected").await
    }
    pub async fn is_services_resolved(&self) -> Result<bool> {
        self.bus
            .property(&self.path, DEVICE, "ServicesResolved")
            .await
    }
    pub async fn name(&self) -> Result<Option<String>> {
        Ok(self.bus.property(&self.path, DEVICE, "Name").await.ok())
    }
    pub async fn alias(&self) -> Result<String> {
        self.bus.property(&self.path, DEVICE, "Alias").await
    }
    pub async fn rssi(&self) -> Result<Option<i16>> {
        Ok(self.bus.property(&self.path, DEVICE, "RSSI").await.ok())
    }

    pub async fn address_type(&self) -> Result<AddressType> {
        match self
            .bus
            .property::<String>(&self.path, DEVICE, "AddressType")
            .await?
            .as_str()
        {
            "public" => Ok(AddressType::LePublic),
            "random" => Ok(AddressType::LeRandom),
            "bredr" => Ok(AddressType::BrEdr),
            _ => anyhow::bail!("未知 BlueZ 地址类型"),
        }
    }

    pub async fn service_data(&self) -> Result<Option<HashMap<Uuid, Vec<u8>>>> {
        let raw = self
            .bus
            .property::<HashMap<String, OwnedValue>>(&self.path, DEVICE, "ServiceData")
            .await?;
        Ok(Some(
            raw.into_iter()
                .filter_map(|(key, value)| {
                    Some((
                        Uuid::parse_str(&key).ok()?,
                        Vec::<u8>::try_from(value).ok()?,
                    ))
                })
                .collect(),
        ))
    }

    pub async fn manufacturer_data(&self) -> Result<Option<HashMap<u16, Vec<u8>>>> {
        let raw = self
            .bus
            .property::<HashMap<u16, OwnedValue>>(&self.path, DEVICE, "ManufacturerData")
            .await?;
        Ok(Some(
            raw.into_iter()
                .filter_map(|(key, value)| Some((key, Vec::<u8>::try_from(value).ok()?)))
                .collect(),
        ))
    }

    pub async fn connect(&self) -> Result<()> {
        // zbus 5.19 的 call_with_flags 直接等待方法回复；由建连管理器控制时限，
        // 避免普通属性调用的 8 秒超时提前丢失仍在处理中的 Connect 结果。
        self.bus
            .proxy(&self.path, DEVICE)
            .await?
            .call_with_flags("Connect", Default::default(), &())
            .await?
            .context("BlueZ Connect 未返回回复")
    }

    pub async fn services(&self) -> Result<Vec<Service>> {
        Ok(self
            .bus
            .objects()
            .await?
            .into_iter()
            .filter(|(_, interfaces)| {
                interfaces.iter().any(|(name, properties)| {
                    name.as_str() == SERVICE && belongs_to(properties, "Device", &self.path)
                })
            })
            .map(|(path, _)| Service::new(self.bus.clone(), path.to_string()))
            .collect())
    }

    pub async fn events(&self) -> Result<ReceiverStream<DeviceEvent>> {
        let proxy = self.bus.proxy(&self.path, PROPERTIES).await?;
        let manager = self.bus.proxy("/", OBJECT_MANAGER).await?;
        let mut events = proxy.receive_signal("PropertiesChanged").await?;
        let mut removed = manager.receive_signal("InterfacesRemoved").await?;
        let (tx, rx) = mpsc::channel(32);
        let path = self.path.clone();
        let device = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    msg = removed.next() => {
                        let Some(msg) = msg else { break; };
                        if let Ok((removed, interfaces)) = msg.body().deserialize::<(OwnedObjectPath, Vec<String>)>() {
                            if removed.as_str() == path && interfaces.iter().any(|name| name == DEVICE) {
                                let _ = tx.send(DeviceEvent::PropertyChanged(DeviceProperty::Connected(false))).await;
                                break;
                            }
                        }
                    }
                    msg = events.next() => {
                        let Some(msg) = msg else { break; };
                        let Ok((interface, mut changed, invalidated)) = msg.body().deserialize::<(String, Properties, Vec<String>)>() else { continue; };
                        if interface != DEVICE { continue; }
                        for key in ["ServiceData", "ManufacturerData", "RSSI", "Connected"] {
                            let value = changed.remove(key);
                            if value.is_none() && !invalidated.iter().any(|name| name == key) { continue; }
                            let property = match key {
                                "ServiceData" => DeviceProperty::ServiceData(()),
                                "ManufacturerData" => DeviceProperty::ManufacturerData(()),
                                "RSSI" => DeviceProperty::Rssi(()),
                                "Connected" => {
                                    let connected = match value.and_then(|value| bool::try_from(value).ok()) {
                                        Some(connected) => connected,
                                        None => match device.is_connected().await { Ok(connected) => connected, Err(_) => continue },
                                    };
                                    DeviceProperty::Connected(connected)
                                }
                                _ => continue,
                            };
                            if tx.send(DeviceEvent::PropertyChanged(property)).await.is_err() { return; }
                        }
                    }
                }
            }
        });
        Ok(ReceiverStream::new(rx))
    }
}

pub(super) fn belongs_to(properties: &Properties, field: &str, parent: &str) -> bool {
    properties
        .get(field)
        .and_then(|value| <&zbus::zvariant::ObjectPath<'_>>::try_from(value).ok())
        .is_some_and(|path| path.as_str() == parent)
}
