//! 原生服务、特征和通知句柄适配，同一业务回调模型由两种绑定各自实现。

macro_rules! implement_local_binding {
    ($binding:ident, $control_event:path) => {
        use super::local::{
            ApplicationRegistration, LocalGattBackend, LocalNotify, LocalService, NotificationSink,
            NotificationWriter,
        };
        use interconnect_core::driver_api::{GattRequestError, GattWriteKind};

        fn req_error(error: GattRequestError) -> $binding::gatt::local::ReqError {
            use $binding::gatt::local::ReqError;
            match error {
                GattRequestError::NotSupported => ReqError::NotSupported,
                GattRequestError::InvalidOffset => ReqError::InvalidOffset,
                GattRequestError::Failed | GattRequestError::Disconnected => ReqError::Failed,
            }
        }

        impl NotificationSink for $binding::gatt::local::CharacteristicNotifier {
            fn stopped(&mut self) -> BoxFuture<'_, ()> {
                Box::pin(async move {
                    // 必须走 UFCS：在 `&mut self` 上直接调用 `stopped()` 时，
                    // 本 trait 的 `&mut self` 方法会优先于 bluer 固有方法的
                    // `&self` 接收者，导致无限递归并撑爆线程栈。
                    $binding::gatt::local::CharacteristicNotifier::stopped(self).await;
                })
            }

            fn notify(&mut self, value: Vec<u8>) -> BoxFuture<'_, Result<()>> {
                Box::pin(async move {
                    Ok($binding::gatt::local::CharacteristicNotifier::notify(self, value).await?)
                })
            }
        }

        impl NotificationWriter for $binding::gatt::CharacteristicWriter {
            fn device_address(&self) -> BleAddress {
                BleAddress(self.device_address().0)
            }

            fn mtu(&self) -> usize {
                self.mtu()
            }

            fn closed(&self) -> BoxFuture<'_, std::io::Result<()>> {
                Box::pin(async move { self.closed().await })
            }

            fn send<'a>(&'a self, value: &'a [u8]) -> BoxFuture<'a, std::io::Result<()>> {
                Box::pin(async move { self.send(value).await })
            }
        }

        fn write_kind(op: $binding::gatt::WriteOp) -> GattWriteKind {
            use $binding::gatt::WriteOp;
            match op {
                WriteOp::Request => GattWriteKind::WithResponse,
                WriteOp::Command => GattWriteKind::WithoutResponse,
                WriteOp::Reliable => GattWriteKind::Reliable,
            }
        }

        fn map_local_application(
            definitions: Vec<LocalService>,
            workers: &mut tokio::task::JoinSet<()>,
        ) -> $binding::gatt::local::Application {
            use $binding::gatt::local::*;
            let services = definitions
                .into_iter()
                .map(|definition| Service {
                    uuid: definition.uuid,
                    primary: definition.primary,
                    characteristics: definition
                        .characteristics
                        .into_iter()
                        .map(|characteristic| {
                            let read = characteristic.read.map(|handler| CharacteristicRead {
                                read: true,
                                fun: Box::new(move |request| {
                                    let future = handler(
                                        BleAddress(request.device_address.0),
                                        request.offset as usize,
                                    );
                                    Box::pin(async move { future.await.map_err(req_error) })
                                }),
                                ..Default::default()
                            });
                            let write = characteristic.write.map(|write| CharacteristicWrite {
                                write: write.with_response,
                                write_without_response: write.without_response,
                                method: CharacteristicWriteMethod::Fun(Box::new(
                                    move |data, request| {
                                        let kind = write_kind(request.op_type);
                                        let future = (write.handler)(
                                            data,
                                            BleAddress(request.device_address.0),
                                            request.offset as usize,
                                            kind,
                                        );
                                        Box::pin(async move { future.await.map_err(req_error) })
                                    },
                                )),
                                ..Default::default()
                            });
                            let mut control_handle = None;
                            let notify = characteristic.notify.map(|notify| CharacteristicNotify {
                                notify: true,
                                method: match notify {
                                    LocalNotify::Managed(handler) => {
                                        CharacteristicNotifyMethod::Fun(Box::new(move |notifier| {
                                            handler(Box::new(notifier))
                                        }))
                                    }
                                    LocalNotify::Io(attach) => {
                                        let (control, handle) = characteristic_control();
                                        control_handle = Some(handle);
                                        workers.spawn(attach(Box::pin(
                                            control.filter_map($control_event),
                                        )));
                                        CharacteristicNotifyMethod::Io
                                    }
                                },
                                ..Default::default()
                            });
                            Characteristic {
                                uuid: characteristic.uuid,
                                read,
                                write,
                                notify,
                                control_handle: control_handle.unwrap_or_default(),
                                ..Default::default()
                            }
                        })
                        .collect(),
                    ..Default::default()
                })
                .collect();
            Application {
                services,
                ..Default::default()
            }
        }

        impl LocalGattBackend for $binding::Adapter {
            fn register_application(
                &self,
                definitions: Vec<LocalService>,
            ) -> BoxFuture<'_, Result<Box<dyn Registration>>> {
                Box::pin(async move {
                    let mut workers = tokio::task::JoinSet::new();
                    let application = map_local_application(definitions, &mut workers);
                    let handle = self.serve_gatt_application(application).await?;
                    Ok(Box::new(ApplicationRegistration {
                        handle: Box::new(handle),
                        workers,
                    }) as Box<dyn Registration>)
                })
            }
        }

        #[cfg(test)]
        mod local_mapping_tests {
            use super::super::local::{LocalCharacteristic, LocalWrite};
            use super::*;
            use $binding::gatt::{
                WriteOp,
                local::{CharacteristicNotifyMethod, ReqError},
            };

            #[tokio::test]
            async fn flags_and_notify_modes_are_mapped_without_native_connection() {
                let mut workers = tokio::task::JoinSet::new();
                let definitions = vec![LocalService {
                    uuid: Uuid::from_u128(1),
                    primary: true,
                    characteristics: vec![
                        LocalCharacteristic {
                            uuid: Uuid::from_u128(2),
                            read: Some(Box::new(|_, _| Box::pin(async { Ok(vec![1, 2]) }))),
                            write: Some(LocalWrite {
                                with_response: true,
                                without_response: false,
                                handler: Box::new(|_, _, _, _| Box::pin(async { Ok(()) })),
                            }),
                            notify: Some(LocalNotify::Managed(Box::new(|_| Box::pin(async {})))),
                        },
                        LocalCharacteristic {
                            uuid: Uuid::from_u128(3),
                            read: None,
                            write: None,
                            notify: Some(LocalNotify::Io(Box::new(|_| Box::pin(async {})))),
                        },
                    ],
                }];
                let application = map_local_application(definitions, &mut workers);
                let service = &application.services[0];
                assert_eq!(service.uuid, Uuid::from_u128(1));
                assert!(service.primary);
                let managed = &service.characteristics[0];
                assert_eq!(managed.uuid, Uuid::from_u128(2));
                assert!(managed.read.as_ref().unwrap().read);
                let write = managed.write.as_ref().unwrap();
                assert!(write.write);
                assert!(!write.write_without_response);
                let notify = managed.notify.as_ref().unwrap();
                assert!(notify.notify);
                assert!(matches!(&notify.method, CharacteristicNotifyMethod::Fun(_)));
                let direct = &service.characteristics[1];
                assert!(direct.read.is_none() && direct.write.is_none());
                assert!(matches!(
                    &direct.notify.as_ref().unwrap().method,
                    CharacteristicNotifyMethod::Io
                ));
                assert_eq!(workers.len(), 1);
                workers.shutdown().await;
            }

            #[test]
            fn preserves_att_write_kind_and_request_error() {
                assert_eq!(write_kind(WriteOp::Request), GattWriteKind::WithResponse);
                assert_eq!(write_kind(WriteOp::Command), GattWriteKind::WithoutResponse);
                assert_eq!(write_kind(WriteOp::Reliable), GattWriteKind::Reliable);
                assert!(matches!(
                    req_error(GattRequestError::NotSupported),
                    ReqError::NotSupported
                ));
                assert!(matches!(
                    req_error(GattRequestError::InvalidOffset),
                    ReqError::InvalidOffset
                ));
                assert!(matches!(
                    req_error(GattRequestError::Disconnected),
                    ReqError::Failed
                ));
            }
        }
    };
}

pub(super) use implement_local_binding;
