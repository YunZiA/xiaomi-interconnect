//! GATT 客户端：通过对象父级属性定位服务、特征与描述符。

use super::{super::device::belongs_to, *};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use uuid::Uuid;
use zbus::zvariant::Value;

pub(in super::super::super::super) struct Service {
    bus: Bus,
    path: String,
}
impl Service {
    pub(in super::super) fn new(bus: Bus, path: String) -> Self {
        Self { bus, path }
    }
    pub async fn uuid(&self) -> Result<Uuid> {
        Ok(Uuid::parse_str(
            &self
                .bus
                .property::<String>(&self.path, SERVICE, "UUID")
                .await?,
        )?)
    }
    pub async fn characteristics(&self) -> Result<Vec<Characteristic>> {
        Ok(self
            .bus
            .objects()
            .await?
            .into_iter()
            .filter(|(_, interfaces)| {
                interfaces.iter().any(|(name, properties)| {
                    name.as_str() == CHARACTERISTIC && belongs_to(properties, "Service", &self.path)
                })
            })
            .map(|(path, _)| Characteristic {
                bus: self.bus.clone(),
                path: path.to_string(),
            })
            .collect())
    }
}

#[derive(Default)]
pub(in super::super::super::super) struct CharacteristicWriteRequest {
    pub op_type: WriteOp,
}

pub(in super::super::super::super) struct Characteristic {
    bus: Bus,
    path: String,
}
impl Characteristic {
    pub async fn uuid(&self) -> Result<Uuid> {
        Ok(Uuid::parse_str(
            &self
                .bus
                .property::<String>(&self.path, CHARACTERISTIC, "UUID")
                .await?,
        )?)
    }
    pub async fn write_ext(
        &self,
        value: &[u8],
        request: &CharacteristicWriteRequest,
    ) -> Result<()> {
        let options = HashMap::from([("type", Value::from(request.op_type.wire_name()))]);
        Ok(self
            .bus
            .proxy(&self.path, CHARACTERISTIC)
            .await?
            .call("WriteValue", &(value, options))
            .await?)
    }
    pub async fn write(&self, value: &[u8]) -> Result<()> {
        self.write_ext(value, &CharacteristicWriteRequest::default())
            .await
    }
    pub async fn descriptors(&self) -> Result<Vec<Descriptor>> {
        Ok(self
            .bus
            .objects()
            .await?
            .into_iter()
            .filter(|(_, interfaces)| {
                interfaces.iter().any(|(name, properties)| {
                    name.as_str() == DESCRIPTOR
                        && belongs_to(properties, "Characteristic", &self.path)
                })
            })
            .map(|(path, _)| Descriptor {
                bus: self.bus.clone(),
                path: path.to_string(),
            })
            .collect())
    }

    pub async fn notify(&self) -> Result<ReceiverStream<Vec<u8>>> {
        let guard = self.bus.notification_lock(&self.path).lock_owned().await;
        let characteristic = self.bus.proxy(&self.path, CHARACTERISTIC).await?;
        let mut values = self
            .bus
            .proxy(&self.path, PROPERTIES)
            .await?
            .receive_signal("PropertiesChanged")
            .await?;
        let mut removed = self
            .bus
            .proxy("/", OBJECT_MANAGER)
            .await?
            .receive_signal("InterfacesRemoved")
            .await?;
        let lease = lease::MethodLease::new(&self.bus, characteristic.clone(), guard, "StopNotify");
        characteristic.call::<_, _, ()>("StartNotify", &()).await?;
        let path = self.path.clone();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    msg = removed.next() => {
                        let Some(msg) = msg else { break; };
                        if let Ok((removed, interfaces)) = msg.body().deserialize::<(OwnedObjectPath, Vec<String>)>() {
                            if removed.as_str() == path && interfaces.iter().any(|name| name == CHARACTERISTIC) { break; }
                        }
                    }
                    msg = values.next() => {
                        let Some(msg) = msg else { break; };
                        let Ok((interface, mut changed, _)) = msg.body().deserialize::<(String, Properties, Vec<String>)>() else { continue; };
                        if interface != CHARACTERISTIC { continue; }
                        if changed.get("Notifying").is_some_and(|value| bool::try_from(value).ok() == Some(false)) { break; }
                        if let Some(value) = changed.remove("Value").and_then(|value| Vec::<u8>::try_from(value).ok()) {
                            if tx.send(value).await.is_err() { break; }
                        }
                    }
                }
            }
            lease.stop().await;
        });
        Ok(ReceiverStream::new(rx))
    }
}

pub(in super::super::super::super) struct Descriptor {
    bus: Bus,
    path: String,
}
impl Descriptor {
    pub async fn uuid(&self) -> Result<Uuid> {
        Ok(Uuid::parse_str(
            &self
                .bus
                .property::<String>(&self.path, DESCRIPTOR, "UUID")
                .await?,
        )?)
    }
    pub async fn write(&self, value: &[u8]) -> Result<()> {
        let options = HashMap::<String, Value<'_>>::new();
        Ok(self
            .bus
            .proxy(&self.path, DESCRIPTOR)
            .await?
            .call("WriteValue", &(value, options))
            .await?)
    }
}
