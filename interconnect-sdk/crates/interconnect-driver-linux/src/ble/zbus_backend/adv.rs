//! LEAdvertisement1 对象与注册租约。广播字段和回退策略由上层角色统一决定。

use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;
use zbus::{fdo, message::Header, zvariant::Value};

#[derive(Clone, Copy, Default)]
pub(in super::super) enum Type {
    #[default]
    Peripheral,
}

#[derive(Clone, Default)]
pub(in super::super) struct Advertisement {
    pub advertisement_type: Type,
    pub service_uuids: BTreeSet<Uuid>,
    pub manufacturer_data: BTreeMap<u16, Vec<u8>>,
    pub service_data: BTreeMap<Uuid, Vec<u8>>,
    pub discoverable: Option<bool>,
    pub local_name: Option<String>,
    pub timeout: Option<Duration>,
    pub min_interval: Option<Duration>,
    pub max_interval: Option<Duration>,
    pub secondary_channel: Option<SecondaryChannel>,
}

#[derive(Clone, Copy)]
pub(in super::super) enum SecondaryChannel {
    #[allow(dead_code)]
    OneM,
}

struct LocalAdvertisement {
    owner: OwnedUniqueName,
    data: Advertisement,
}

fn optional<T>(value: Option<T>, name: &str) -> fdo::Result<T> {
    value.ok_or_else(|| fdo::Error::UnknownProperty(name.into()))
}

#[zbus::interface(name = "org.bluez.LEAdvertisement1")]
impl LocalAdvertisement {
    #[zbus(property, name = "Type")]
    fn advertisement_type(&self) -> &str {
        match self.data.advertisement_type {
            Type::Peripheral => "peripheral",
        }
    }
    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        self.data
            .service_uuids
            .iter()
            .map(Uuid::to_string)
            .collect()
    }
    #[zbus(property)]
    fn manufacturer_data(&self) -> fdo::Result<HashMap<u16, OwnedValue>> {
        self.data
            .manufacturer_data
            .iter()
            .map(|(key, bytes)| {
                Ok((
                    *key,
                    OwnedValue::try_from(Value::from(bytes.clone()))
                        .map_err(|e| fdo::Error::Failed(e.to_string()))?,
                ))
            })
            .collect()
    }
    #[zbus(property)]
    fn service_data(&self) -> fdo::Result<HashMap<String, OwnedValue>> {
        self.data
            .service_data
            .iter()
            .map(|(key, bytes)| {
                Ok((
                    key.to_string(),
                    OwnedValue::try_from(Value::from(bytes.clone()))
                        .map_err(|e| fdo::Error::Failed(e.to_string()))?,
                ))
            })
            .collect()
    }
    #[zbus(property)]
    fn discoverable(&self) -> fdo::Result<bool> {
        optional(self.data.discoverable, "Discoverable")
    }
    #[zbus(property)]
    fn local_name(&self) -> fdo::Result<String> {
        optional(self.data.local_name.clone(), "LocalName")
    }
    #[zbus(property)]
    fn timeout(&self) -> fdo::Result<u16> {
        optional(
            self.data
                .timeout
                .map(|value| value.as_secs().min(u16::MAX as u64) as u16),
            "Timeout",
        )
    }
    #[zbus(property)]
    fn min_interval(&self) -> fdo::Result<u32> {
        optional(
            self.data
                .min_interval
                .map(|value| value.as_millis().min(u32::MAX as u128) as u32),
            "MinInterval",
        )
    }
    #[zbus(property)]
    fn max_interval(&self) -> fdo::Result<u32> {
        optional(
            self.data
                .max_interval
                .map(|value| value.as_millis().min(u32::MAX as u128) as u32),
            "MaxInterval",
        )
    }
    #[zbus(property)]
    fn secondary_channel(&self) -> fdo::Result<&str> {
        optional(
            self.data.secondary_channel.map(|_| "1M"),
            "SecondaryChannel",
        )
    }
    async fn release(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        check_sender(&self.owner, &header)
    }
}

struct Registration {
    bus: Bus,
    adapter: String,
    path: OwnedObjectPath,
}
impl Registration {
    async fn unregister(self) {
        if let Ok(manager) = self
            .bus
            .proxy(&self.adapter, "org.bluez.LEAdvertisingManager1")
            .await
        {
            let _ = manager
                .call::<_, _, ()>("UnregisterAdvertisement", &(self.path.clone(),))
                .await;
        }
        let _ = self
            .bus
            .connection()
            .object_server()
            .remove::<LocalAdvertisement, _>(self.path.as_str())
            .await;
    }
}

pub(in super::super) struct AdvertisementHandle(Option<Registration>);
impl AdvertisementHandle {
    pub async fn unregister(mut self) {
        if let Some(registration) = self.0.take() {
            registration.unregister().await;
        }
    }
}
impl Drop for AdvertisementHandle {
    fn drop(&mut self) {
        if let Some(registration) = self.0.take() {
            let runtime = registration.bus.0.runtime.clone();
            runtime.spawn(registration.unregister());
        }
    }
}

impl Adapter {
    pub async fn advertise(&self, data: Advertisement) -> Result<AdvertisementHandle> {
        let path = OwnedObjectPath::try_from(format!(
            "/org/interconnect/advertising/{}",
            Uuid::new_v4().simple()
        ))?;
        let manager = self
            .bus
            .proxy(&self.path, "org.bluez.LEAdvertisingManager1")
            .await?;
        let server = self.bus.connection().object_server();
        let handle = AdvertisementHandle(Some(Registration {
            bus: self.bus.clone(),
            adapter: self.path.clone(),
            path: path.clone(),
        }));
        server
            .at(
                path.as_str(),
                LocalAdvertisement {
                    owner: self.bus.0.owner.clone(),
                    data,
                },
            )
            .await?;
        if let Err(error) = manager
            .call::<_, _, ()>(
                "RegisterAdvertisement",
                &(path.clone(), HashMap::<String, Value<'_>>::new()),
            )
            .await
        {
            handle.unregister().await;
            return Err(error.into());
        }
        Ok(handle)
    }
}
