use super::*;
use std::time::Duration;

/// 在私有会话总线上验证真实 D-Bus 方法/属性签名和 Unix fd 传递，不访问系统蓝牙守护进程。
#[tokio::test]
#[ignore = "须使用 dbus-run-session 启动隔离测试总线"]
async fn dbus_acquire_notify_keeps_independent_fds_and_capacity() {
    let connect = || async {
        tokio::time::timeout(
            Duration::from_secs(5),
            zbus::connection::Builder::session()
                .unwrap()
                .method_timeout(Duration::from_secs(5))
                .build(),
        )
        .await
        .unwrap()
        .unwrap()
    };
    let daemon = connect().await;
    let application = zbus::connection::Builder::session()
        .unwrap()
        .method_timeout(Duration::from_secs(5))
        .serve_at("/org/interconnect/fixture", ObjectManager)
        .unwrap()
        .build()
        .await
        .unwrap();
    println!("隔离总线连接成功");
    let owner: OwnedUniqueName = daemon.unique_name().unwrap().clone().into();
    let destination: OwnedUniqueName = application.unique_name().unwrap().clone().into();
    let path = "/org/interconnect/fixture/service0/char0";
    let (mut control, control_handle) = characteristic_control();
    application
        .object_server()
        .at(
            path,
            LocalCharacteristic {
                owner,
                adapter: "/org/bluez/hci99".into(),
                service: OwnedObjectPath::try_from("/org/interconnect/fixture/service0").unwrap(),
                characteristic: Characteristic {
                    uuid: Uuid::from_u128(1),
                    notify: Some(CharacteristicNotify {
                        notify: true,
                        method: CharacteristicNotifyMethod::Io,
                    }),
                    control_handle,
                    ..Default::default()
                },
                handle: 0,
                notification_stop: Mutex::new(None),
            },
        )
        .await
        .unwrap();
    println!("特征对象注册成功");
    let manager = Proxy::new(
        &daemon,
        destination.clone(),
        "/org/interconnect/fixture",
        OBJECT_MANAGER,
    )
    .await
    .unwrap();
    let objects: ManagedObjects = manager.call("GetManagedObjects", &()).await.unwrap();
    println!("对象属性签名验证成功");
    let properties = objects
        .iter()
        .find(|(key, _)| key.as_str() == path)
        .unwrap()
        .1;
    let characteristic = properties
        .iter()
        .find(|(key, _)| key.as_str() == CHARACTERISTIC)
        .unwrap()
        .1;
    assert_eq!(
        bool::try_from(characteristic.get("NotifyAcquired").unwrap()).unwrap(),
        false
    );
    let proxy = Proxy::new(&daemon, destination, path, CHARACTERISTIC)
        .await
        .unwrap();
    let acquire = |address: Address, mtu: u16| {
        let proxy = proxy.clone();
        async move {
            let device =
                OwnedObjectPath::try_from(path_for_device("/org/bluez/hci99", address)).unwrap();
            let options =
                HashMap::from([("device", Value::from(device)), ("mtu", Value::from(mtu))]);
            let (fd, returned): (zbus::zvariant::OwnedFd, u16) =
                proxy.call("AcquireNotify", &(options,)).await.unwrap();
            assert_eq!(returned, mtu);
            let fd: std::os::fd::OwnedFd = fd.into();
            UnixDatagram::from_std(std::os::unix::net::UnixDatagram::from(fd)).unwrap()
        }
    };
    let a = Address([2, 0, 0, 0, 0, 1]);
    let b = Address([2, 0, 0, 0, 0, 2]);
    let socket_a = acquire(a, 64).await;
    println!("第一个通知 fd 获取成功");
    let CharacteristicControlEvent::Notify(writer_a) =
        tokio_stream::StreamExt::next(&mut control).await.unwrap();
    let socket_b = acquire(b, 128).await;
    println!("第二个通知 fd 获取成功");
    let CharacteristicControlEvent::Notify(writer_b) =
        tokio_stream::StreamExt::next(&mut control).await.unwrap();
    assert_eq!((writer_a.device_address(), writer_a.mtu()), (a, 59));
    assert_eq!((writer_b.device_address(), writer_b.mtu()), (b, 123));
    let mut data = [0u8; 128];
    writer_a.send(b"fixture-a").await.unwrap();
    let count = tokio::time::timeout(Duration::from_secs(1), socket_a.recv(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..count], b"fixture-a");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), socket_b.recv(&mut data))
            .await
            .is_err()
    );
    writer_b.send(b"fixture-b").await.unwrap();
    let count = tokio::time::timeout(Duration::from_secs(1), socket_b.recv(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data[..count], b"fixture-b");
    drop(socket_a);
    tokio::time::timeout(Duration::from_secs(1), writer_a.closed())
        .await
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), writer_b.closed())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn local_socket_rejects_oversize_values() {
    let (_fd, writer) = notification_socket(Address([2, 0, 0, 0, 0, 3]), 23).unwrap();
    assert_eq!(writer.mtu(), 18);
    assert!(writer.send(&[0; 19]).await.is_err());
}
