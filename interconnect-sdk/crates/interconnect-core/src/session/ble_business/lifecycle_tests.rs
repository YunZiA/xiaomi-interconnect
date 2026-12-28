//! 专用 BLE 业务公共会话的重试、通知流与代理状态回归。

use super::*;
use crate::driver_api::{
    BleAddress, BleAddressKind, BleEndpoint, BleEndpointScope, BlePeerPolicy, BoxFuture,
    GattConnection, GattConnector, GattLink, encode_ble_0x55aa_fragments,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct FixtureLink;
impl GattLink for FixtureLink {
    fn frame_payload_capacity(&self, requested: usize, _: usize) -> usize {
        requested
    }
    fn fragment_capacity(&self, requested: usize) -> usize {
        requested
    }
    fn invalidate(&self) {}
    fn write_fragment<'a>(&'a self, _: &'a [u8], _: bool) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn subscribe(&self) -> BoxFuture<'_, anyhow::Result<GattNotifications>> {
        Box::pin(async {
            let (_, rx) = tokio::sync::mpsc::channel(1);
            Ok(GattNotifications::new(rx, None))
        })
    }
}

#[derive(Default)]
pub(super) struct FixtureConnector {
    scope: BleEndpointScope,
    opens: AtomicUsize,
    pending: bool,
}
impl GattConnector for FixtureConnector {
    fn endpoint_for_address(&self, address: BleAddress) -> Option<BleEndpoint> {
        Some(self.scope.address_endpoint(address, BleAddressKind::Unknown))
    }
    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.scope.native_id(endpoint).is_some()
    }
    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.owns_endpoint(endpoint) })
    }
    fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>, _: &'a dyn BlePeerPolicy)
        -> BoxFuture<'a, anyhow::Result<GattConnection>> {
        Box::pin(async move {
            anyhow::ensure!(admission() && self.owns_endpoint(&endpoint), "模拟准入失效");
            self.opens.fetch_add(1, Ordering::AcqRel);
            if self.pending {
                return Err(anyhow::Error::new(GattConnectPending).context("等待系统建连"));
            }
            Ok(GattConnection { endpoint, profile_index: 0, link: Box::new(FixtureLink) })
        })
    }
}

#[tokio::test]
async fn pending_native_connect_releases_priority_without_restarting_or_submitting_business() {
    let connector = Arc::new(FixtureConnector { pending: true, ..Default::default() });
    let manager = BleSessionManager::new(connector.clone());
    let endpoint = connector.endpoint_for_address(BleAddress([2, 0, 0, 0, 0, 2])).unwrap();
    let policy = BleInteractiveRetryPolicy {
        operation: "fixture", delay: Duration::ZERO, retry_timeout: true,
    };
    let result: anyhow::Result<()> = run_interactive_gatt_retry(
        &manager, endpoint, &|| true, policy, |_| async { panic!("物理建连未完成就提交业务") },
    ).await;
    assert!(result.unwrap_err().is::<GattConnectPending>());
    assert_eq!(connector.opens.load(Ordering::Acquire), 1);
    assert!(!manager.is_interactive_pending());
}

/// 对带地址端点与不透明端点共用同一套交互重试、租约交接与单次执行校验。
async fn assert_interactive_retry_lease_and_once(
    manager: &BleSessionManager,
    endpoint: BleEndpoint,
    opens: &AtomicUsize,
    retry_err: &'static str,
    once_err: &'static str,
) {
    let policy = BleInteractiveRetryPolicy {
        operation: "fixture",
        delay: Duration::ZERO,
        retry_timeout: true,
    };

    // 1. 瞬态断链错误自动重试一次并保持交互优先级，完成后复位。
    let calls = AtomicUsize::new(0);
    let value = run_interactive_gatt_retry(manager, endpoint.clone(), &|| true, policy, |_| async {
        assert!(manager.is_interactive_pending());
        if calls.fetch_add(1, Ordering::AcqRel) == 0 {
            anyhow::bail!("{retry_err}");
        }
        Ok(42)
    })
    .await
    .unwrap();
    assert_eq!(value, 42);
    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert_eq!(opens.load(Ordering::Acquire), 2);
    assert!(!manager.is_interactive_pending());

    // 2. 不可重试的明确对端断开错误直接失败不重连。
    let peer_disc: anyhow::Result<()> =
        run_interactive_gatt_retry(manager, endpoint.clone(), &|| true, policy, |_| async {
            Err(crate::gatt_wire::GattPeerDisconnected.into())
        })
        .await;
    assert!(peer_disc.is_err());
    assert_eq!(opens.load(Ordering::Acquire), 3);

    // 3. 租约交接在释放前持续持有设备锁与交互优先级。
    let (weak_client, lease) = run_interactive_gatt_retry_with_lease(
        manager,
        endpoint.clone(),
        &|| true,
        policy,
        |client| async move { Ok(Arc::downgrade(&client)) },
    )
    .await
    .unwrap();
    assert!(weak_client.upgrade().is_some());
    assert!(manager.is_interactive_pending());
    assert!(
        tokio::time::timeout(Duration::ZERO, manager.acquire_endpoint(&endpoint))
            .await
            .is_err()
    );
    assert_eq!(opens.load(Ordering::Acquire), 4);
    drop(lease);
    assert!(weak_client.upgrade().is_none());
    assert!(!manager.is_interactive_pending());
    assert!(
        tokio::time::timeout(Duration::ZERO, manager.acquire_endpoint(&endpoint))
            .await
            .unwrap()
            .is_ok()
    );

    // 4. 单次交互成功与失败均不重试且不残留交互标志。
    let ok = run_interactive_gatt_once(manager, endpoint.clone(), &|| true, "fixture", |_| async {
        Ok("ok")
    })
    .await
    .unwrap();
    assert_eq!(ok, "ok");
    assert_eq!(opens.load(Ordering::Acquire), 5);
    assert!(!manager.is_interactive_pending());

    let err: anyhow::Result<()> =
        run_interactive_gatt_once(manager, endpoint, &|| true, "fixture", |_| async {
            anyhow::bail!("{once_err}")
        })
        .await;
    assert!(err.is_err());
    assert_eq!(opens.load(Ordering::Acquire), 6);
    assert!(!manager.is_interactive_pending());
}

#[tokio::test]
async fn interactive_retry_lease_and_once_work_for_addressed_endpoints() {
    let connector = Arc::new(FixtureConnector::default());
    let manager = BleSessionManager::new(connector.clone());
    let endpoint = connector
        .endpoint_for_address(BleAddress([2, 0, 0, 0, 0, 1]))
        .unwrap();
    assert_interactive_retry_lease_and_once(
        &manager,
        endpoint,
        &connector.opens,
        "Not Connected",
        "Not Connected",
    )
    .await;
}

/// 模拟 macOS CoreBluetooth：不暴露六字节 MAC，仅通过签发域识别不透明端点。
#[derive(Default)]
struct OpaqueOnlyConnector {
    scope: BleEndpointScope,
    opens: AtomicUsize,
}

impl GattConnector for OpaqueOnlyConnector {
    fn endpoint_for_address(&self, _address: BleAddress) -> Option<BleEndpoint> {
        None
    }

    fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
        self.scope.native_id(endpoint).is_some()
    }

    fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.owns_endpoint(endpoint) })
    }

    fn open<'a>(
        &'a self,
        endpoint: BleEndpoint,
        admission: ConnectionAdmission<'a>,
        _: &'a dyn BlePeerPolicy,
    ) -> BoxFuture<'a, anyhow::Result<GattConnection>> {
        Box::pin(async move {
            anyhow::ensure!(admission() && self.owns_endpoint(&endpoint), "模拟不透明端点准入失效");
            self.opens.fetch_add(1, Ordering::AcqRel);
            Ok(GattConnection {
                endpoint,
                profile_index: 0,
                link: Box::new(FixtureLink),
            })
        })
    }
}

#[tokio::test]
async fn opaque_endpoint_without_address_supports_interactive_retry_lease_and_once() {
    let connector = Arc::new(OpaqueOnlyConnector::default());
    let manager = BleSessionManager::new(connector.clone());
    assert!(connector
        .endpoint_for_address(BleAddress([2, 0, 0, 0, 0, 1]))
        .is_none());
    let endpoint = connector
        .scope
        .issue(vec![0x11; 16], None, BleAddressKind::Unknown);
    assert_interactive_retry_lease_and_once(
        &manager,
        endpoint,
        &connector.opens,
        "GATT 链路已失效",
        "外设已断开",
    )
    .await;
}

#[tokio::test]
async fn frame_reader_does_not_confuse_partial_timeout_or_closed_with_complete_frame() {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut stream = GattNotifications::new(rx, None);
    let mut reader = BleBusinessFrameReader::new();
    let fragments = encode_ble_0x55aa_fragments(b"fixture", 1, 3);
    let mut observed = 0;
    tx.send(fragments[0].clone()).await.unwrap();
    assert!(matches!(reader.receive(&mut stream, Duration::from_secs(1), |_| observed += 1).await,
        BleBusinessFrame::Partial));
    assert!(matches!(reader.receive(&mut stream, Duration::from_millis(1), |_| observed += 1).await,
        BleBusinessFrame::Timeout));
    for fragment in &fragments[1..] {
        tx.send(fragment.clone()).await.unwrap();
    }
    assert!(matches!(reader.receive(&mut stream, Duration::from_secs(1), |_| observed += 1).await,
        BleBusinessFrame::Partial));
    assert!(matches!(reader.receive(&mut stream, Duration::from_secs(1), |_| observed += 1).await,
        BleBusinessFrame::Frame(payload) if payload == b"fixture"));
    drop(tx);
    assert!(matches!(reader.receive(&mut stream, Duration::from_secs(1), |_| observed += 1).await,
        BleBusinessFrame::Closed));
    assert_eq!(observed, fragments.len());
}

#[test]
fn proxy_channel_state_updates_only_after_valid_open_and_preserves_compatible_key_rules() {
    use crate::channel_rpc::{
        ResponseOfCreateProxyChannel, ResponseOfPeerPort,
        CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT,
        derive_proxy_channel_secret_key,
    };
    let mut proxy = BleProxyChannel::new([1; 32]);
    assert!(proxy.business_packets(2, b"fixture").is_err());
    let open = ResponseOfCreateProxyChannel {
        server_channel_id: 7, status: 1, user_security_key: vec![2; 32], ..Default::default()
    }.encode_to_vec();
    assert_eq!(proxy.accept_response(CHANNEL_PROTOCOL_RESPONSE_CREATE_PROXY_CHANNEL, &open).unwrap(), 7);
    let expected = derive_proxy_channel_secret_key(&[1; 32], &[2; 32]);
    assert_eq!(*proxy.key(), expected);
    let rejected = ResponseOfPeerPort { server_channel_id: 9, status: 1, ..Default::default() }.encode_to_vec();
    assert!(proxy.accept_response(CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, &rejected).is_err());
    assert_eq!(proxy.channel_id(), 7);
    assert_eq!(*proxy.key(), expected);
    proxy.replace_request_key([3; 32]);
    assert_eq!(*proxy.key(), expected);
    let compatible = ResponseOfPeerPort { server_channel_id: 8, ..Default::default() }.encode_to_vec();
    assert_eq!(proxy.accept_response(CHANNEL_PROTOCOL_RESPONSE_PEER_PORT, &compatible).unwrap(), 8);
    assert_eq!(*proxy.key(), expected);
    let frames = proxy.business_packets(2, b"fixture").unwrap().collect::<anyhow::Result<Vec<_>>>().unwrap();
    assert!(!frames.is_empty());
}
