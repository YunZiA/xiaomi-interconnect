//! WinRT 外设原生 GattSession 观察与定向通知的 DeviceId 映射。

use interconnect_core::driver_api::{
    BleAddressKind, BleEndpointScope, GattConnectionContext, GattConnectionId,
    GattPeripheralHandler, GattPeripheralLifetime, GattRequestError, GattResult,
};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use windows::{
    core::Ref,
    Devices::Bluetooth::GenericAttributeProfile::{GattSession, GattSessionStatus, GattSessionStatusChangedEventArgs},
    Foundation::TypedEventHandler,
};

struct SessionWatch {
    session: GattSession,
    token: i64,
}

impl Drop for SessionWatch {
    fn drop(&mut self) { let _ = self.session.RemoveSessionStatusChanged(self.token); }
}

#[derive(Clone)]
pub(super) struct ConnectionTracker {
    endpoints: BleEndpointScope,
    lifetime: GattPeripheralLifetime,
    watches: Arc<Mutex<HashMap<GattConnectionId, SessionWatch>>>,
}

impl ConnectionTracker {
    pub(super) fn new(endpoints: BleEndpointScope, lifetime: GattPeripheralLifetime) -> Self {
        Self { endpoints, lifetime, watches: Default::default() }
    }

    pub(super) fn observe(
        &self, session: windows::core::Result<GattSession>, handler: Arc<dyn GattPeripheralHandler>,
    ) -> GattResult<GattConnectionContext> {
        let session = session.map_err(|_| GattRequestError::Failed)?;
        let native = native_id(&session).ok_or(GattRequestError::Failed)?;
        let endpoint = self.endpoints.issue(native.into_bytes(), None, BleAddressKind::Unknown);
        let (connection, new) = self.lifetime.observe_connection(endpoint, handler)?;
        if new {
            let mut watches = self.watches.lock().unwrap();
            watches.retain(|id, _| self.lifetime.connection_endpoint(id).is_some());
            let lifetime = self.lifetime.clone();
            let id = connection.id.clone();
            let token = session.SessionStatusChanged(&TypedEventHandler::new(
                move |_, args: Ref<GattSessionStatusChangedEventArgs>| {
                    if args.as_ref().and_then(|args| args.Status().ok()) == Some(GattSessionStatus::Closed) {
                        lifetime.disconnect(&id);
                    }
                    Ok(())
                },
            ));
            match token {
                Ok(token) => {
                    let watch = SessionWatch { session, token };
                    if self.lifetime.connection_endpoint(&connection.id).is_some() {
                        watches.insert(connection.id.clone(), watch);
                    }
                }
                Err(error) => {
                    // 无法观察断开时不能让同一 DeviceId 的旧分片无限期有效。
                    tracing::warn!(?error, "无法监听入站 GATT Session 状态");
                    self.lifetime.disconnect(&connection.id);
                    return Err(GattRequestError::Failed);
                }
            }
        }
        Ok(connection)
    }

    pub(super) fn native_id(&self, connection: &GattConnectionId) -> Option<String> {
        let endpoint = self.lifetime.connection_endpoint(connection)?;
        String::from_utf8(self.endpoints.native_id(&endpoint)?.to_vec()).ok()
    }

    pub(super) fn clear(&self) {
        let watches = std::mem::take(&mut *self.watches.lock().unwrap());
        drop(watches);
    }
}

pub(super) fn native_id(session: &GattSession) -> Option<String> {
    let id = session.DeviceId().ok()?.Id().ok()?.to_string();
    (!id.is_empty()).then_some(id)
}
