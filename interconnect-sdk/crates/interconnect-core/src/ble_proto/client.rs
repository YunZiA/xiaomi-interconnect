//! GATT 链路契约与公共 ATT 分片发送器；业务协议不会访问平台原生句柄。

use super::encode_fdaa_payload;
use crate::driver_api::{BleEndpoint, ConnectionAdmission, GattConnector, GattLink, GattNotifications};
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{debug, info, warn};


/// 已连接的 GATT 客户端：写特征 + 通知特征，平台句柄藏在 `link` 里。
pub struct GattClient {
    pub endpoint: BleEndpoint,
    seq: AtomicU16,
    is_fdaa: bool,
    link: Arc<dyn GattLink>,
    stopped: Option<watch::Receiver<bool>>,
}

impl GattClient {
    /// 所有运行时业务在平台连接、等待设备锁及兄弟地址重试前复核候选端点准入。
    pub(super) async fn connect_checked(
        central: &dyn GattConnector,
        endpoint: BleEndpoint,
        can_connect: ConnectionAdmission<'_>,
    ) -> Result<Self> {
        anyhow::ensure!(can_connect(), "BLE 候选端点已失效");
        anyhow::ensure!(central.owns_endpoint(&endpoint), "BLE 外设端点不属于当前驱动");
        let connection = central.open(endpoint, can_connect, &super::advertisement::XiaomiPeerPolicy).await?;
        if !can_connect() || !central.owns_endpoint(&connection.endpoint) {
            connection.link.invalidate();
            anyhow::bail!("BLE 中心角色或候选端点已失效");
        }
        Ok(Self {
            endpoint: connection.endpoint,
            seq: AtomicU16::new(0),
            is_fdaa: match connection.profile_index {
                0 => false,
                1 => true,
                _ => anyhow::bail!("驱动返回未声明的 GATT 特征组"),
            },
            link: Arc::from(connection.link),
            stopped: None,
        })
    }

    pub(super) fn bind_generation(&mut self, stopped: watch::Receiver<bool>) -> Weak<dyn GattLink> {
        self.stopped = Some(stopped);
        Arc::downgrade(&self.link)
    }

    fn ensure_active(&self) -> Result<()> {
        anyhow::ensure!(
            self.stopped.as_ref().is_none_or(|stopped| !*stopped.borrow()),
            "BLE 运行代次已结束"
        );
        Ok(())
    }

    /// 业务回调必须在绑定的运行代次内完成，停止后禁止继续投递。
    pub fn is_active(&self) -> bool { self.ensure_active().is_ok() }

    async fn write_fragment(&self, fragment: &[u8], with_response: bool) -> Result<()> {
        self.ensure_active()?;
        let result = self.link.write_fragment(fragment, with_response).await;
        self.ensure_active()?;
        result
    }
    /// 让当前平台链路失效，完整重连由调用方决定。
    pub fn invalidate_link(&self) {
        self.link.invalidate();
    }

    /// 订阅通知特征；返回的流在 drop 时释放订阅。
    pub async fn subscribe_notifications(&self) -> Result<GattNotifications> {
        self.ensure_active()?;
        let mut notifications = self.link.subscribe().await?;
        self.ensure_active()?;
        if let Some(stopped) = &self.stopped {
            notifications.bind_generation(stopped.clone());
        }
        Ok(notifications)
    }

    /// 按协商出的 FDAA 或 0x55AA 格式分帧，并按照平台 ATT 容量写入。
    pub async fn write_payload(&self, data: &[u8]) -> Result<()> {
        self.write_payload_paced(data, 400, Duration::from_millis(12))
            .await
    }

    /// 互传数据使用等待 ATT 响应的写入节奏，避免无限提前缓存数据。
    pub async fn write_stream_payload(&self, data: &[u8]) -> Result<()> {
        self.ensure_active()?;
        if self.is_fdaa {
            return self
                .write_payload_paced(data, 400, Duration::from_millis(30))
                .await;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunk_size = self.link.frame_payload_capacity(400, 8);
        let frames =
            super::ingress::encode_ble_0x55aa_fragments(data, seq, chunk_size);
        let total_chunks = frames.len();

        for (idx, buf) in frames.into_iter().enumerate() {
            if seq <= 20 || seq % 200 == 0 {
                info!(%self.endpoint, seq, idx, total_chunks, bytes = buf.len(), "Writing ACK-paced BleDataFormatter fragment to GATT");
            }
            if self.write_fragment(&buf, true).await.is_err() {
                self.write_fragment(&buf, false)
                    .await
                    .context("Characteristic write failed")?;
                sleep(Duration::from_millis(30)).await;
            }
        }
        self.ensure_active()
    }

    async fn write_payload_paced(
        &self,
        data: &[u8],
        requested_chunk: usize,
        inter_fragment_delay: Duration,
    ) -> Result<()> {
        self.ensure_active()?;
        if self.is_fdaa {
            let framed = encode_fdaa_payload(data);
            let chunk_size = self.link.fragment_capacity(requested_chunk).max(1);
            let chunks: Vec<&[u8]> = framed.chunks(chunk_size).collect();
            let total_chunks = chunks.len();
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let is_last = idx == total_chunks - 1;
                debug!(%self.endpoint, idx, total_chunks, bytes = chunk.len(), "Writing 0xFDAA fragment to GATT");
                self.write_fragment(chunk, false)
                    .await
                    .context("Characteristic write failed")?;
                if !is_last {
                    sleep(inter_fragment_delay).await;
                }
            }
            return self.ensure_active();
        }

        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let chunk_size = self.link.frame_payload_capacity(requested_chunk, 8);
        let frames =
            super::ingress::encode_ble_0x55aa_fragments(data, seq, chunk_size);
        let total_chunks = frames.len();

        for (idx, buf) in frames.into_iter().enumerate() {
            if seq <= 5 || seq % 200 == 0 {
                debug!(%self.endpoint, seq, idx, total_chunks, bytes = buf.len(), "Writing BleDataFormatter fragment to GATT");
            }
            match self.write_fragment(&buf, false).await {
                Ok(()) => {
                    if seq <= 5 || seq % 200 == 0 {
                        debug!(%self.endpoint, seq, idx, "Successfully wrote BleDataFormatter fragment to GATT");
                    }
                }
                Err(err) => {
                    // 实测 464 次写失败根因均为「对象已关闭」（链路已断），同碎片
                    // 重写无法恢复；直接失败让上层整轮重试接管，不在此处补救。
                    warn!(%self.endpoint, seq, idx, ?err, "Failed to write BleDataFormatter fragment to GATT");
                    return Err(err).context("Characteristic write failed");
                }
            }

            if idx + 1 < total_chunks {
                sleep(inter_fragment_delay).await;
            }
        }
        self.ensure_active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_api::{BleAddress as Address, BleAddressKind, BleEndpointScope, BoxFuture, GattConnection};
    use crate::ble_proto::{BleSessionManager, GattFrameReassembler};
    use std::sync::{atomic::AtomicBool, Arc, Mutex};
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct TestLink {
        writes: Mutex<Vec<(Vec<u8>, bool)>>,
        reject_next_ack: AtomicBool,
        invalidated: AtomicBool,
    }

    impl GattLink for Arc<TestLink> {
        fn frame_payload_capacity(&self, requested: usize, _overhead: usize) -> usize {
            requested.min(16)
        }

        fn fragment_capacity(&self, requested: usize) -> usize {
            requested.min(20)
        }

        fn invalidate(&self) {
            self.invalidated.store(true, Ordering::Release);
        }

        fn write_fragment<'a>(&'a self, bytes: &'a [u8], with_response: bool) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
            self.writes
                .lock()
                .unwrap()
                .push((bytes.to_vec(), with_response));
            if with_response && self.reject_next_ack.swap(false, Ordering::SeqCst) {
                anyhow::bail!("模拟 ACK 写入不可用");
            }
            Ok(())
            })
        }

        fn subscribe(&self) -> BoxFuture<'_, Result<GattNotifications>> {
            Box::pin(async {
                let (tx, rx) = mpsc::channel(1);
                tx.try_send(vec![1]).unwrap();
                Ok(GattNotifications::new(rx, None))
            })
        }
    }

    struct TestConnector {
        link: Arc<TestLink>,
        is_fdaa: bool,
        scope: BleEndpointScope,
    }

    impl TestConnector {
        fn new(link: Arc<TestLink>, is_fdaa: bool) -> Self {
            Self { link, is_fdaa, scope: BleEndpointScope::default() }
        }
    }

    impl GattConnector for TestConnector {
        fn endpoint_for_address(&self, address: Address) -> Option<BleEndpoint> {
            Some(self.scope.address_endpoint(address, BleAddressKind::Unknown))
        }

        fn owns_endpoint(&self, endpoint: &BleEndpoint) -> bool {
            self.scope.native_id(endpoint).is_some()
        }

        fn is_connected<'a>(&'a self, endpoint: &'a BleEndpoint) -> BoxFuture<'a, bool> {
            Box::pin(async move { self.owns_endpoint(endpoint) })
        }

        fn open<'a>(&'a self, endpoint: BleEndpoint, admission: ConnectionAdmission<'a>, _: &'a dyn crate::driver_api::BlePeerPolicy)
            -> BoxFuture<'a, Result<GattConnection>> {
            Box::pin(async move {
                anyhow::ensure!(admission(), "模拟连接准入失败");
                anyhow::ensure!(self.owns_endpoint(&endpoint), "模拟端点不属于驱动");
                Ok(GattConnection {
                    endpoint,
                    profile_index: usize::from(self.is_fdaa),
                    link: Box::new(self.link.clone()),
                })
            })
        }
    }

    async fn client(is_fdaa: bool) -> (GattClient, Arc<TestLink>) {
        let link = Arc::new(TestLink::default());
        let connector = TestConnector::new(link.clone(), is_fdaa);
        let endpoint = connector.endpoint_for_address(Address([2, 0, 0, 0, 0, 1])).unwrap();
        let client = GattClient::connect_checked(&connector, endpoint, &|| true)
            .await.unwrap();
        (client, link)
    }

    #[tokio::test]
    async fn denied_admission_never_creates_a_client() {
        let connector = TestConnector::new(Arc::new(TestLink::default()), false);
        let endpoint = connector.endpoint_for_address(Address::default()).unwrap();
        assert!(GattClient::connect_checked(&connector, endpoint, &|| false)
            .await.is_err());
    }

    #[tokio::test]
    async fn stopped_generation_cannot_send_receive_or_admit_a_waiting_session() {
        let address = Address([2, 0, 0, 0, 0, 1]);
        let old_link = Arc::new(TestLink::default());
        let new_link = Arc::new(TestLink::default());
        let old = Arc::new(BleSessionManager::new(Arc::new(TestConnector::new(old_link.clone(), false))));
        let new = BleSessionManager::new(Arc::new(TestConnector::new(new_link.clone(), false)));
        let held = old.acquire(address).await.unwrap();
        let new_held = new.acquire(address).await.unwrap();
        let other = old.acquire(Address([2, 0, 0, 0, 0, 2])).await.unwrap();
        let old_priority = old.enter_interactive().unwrap();
        assert!(old.is_interactive_pending());
        assert!(!new.is_interactive_pending());
        let new_priority = new.enter_interactive().unwrap();
        let old_client = old.connect(address, &|| true).await.unwrap();
        let mut notifications = old_client.subscribe_notifications().await.unwrap();
        let waiter = {
            let old = old.clone();
            tokio::spawn(async move { old.acquire(address).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        old.request_stop();
        assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
            .await.unwrap().unwrap().is_err());
        assert!(old_link.invalidated.load(Ordering::Acquire));
        assert!(old_client.write_payload(b"old").await.is_err());
        assert!(notifications.recv().await.is_none());
        assert!(old.connect(address, &|| true).await.is_err());
        assert!(old.enter_interactive().is_err());
        assert!(old_link.writes.lock().unwrap().is_empty());
        drop(old_priority);
        drop((held, other));
        assert!(new.is_interactive_pending());
        let new_client = new.connect(address, &|| true).await.unwrap();
        new_client.write_payload(b"new").await.unwrap();
        assert!(!new_link.invalidated.load(Ordering::Acquire));
        assert_eq!(new_link.writes.lock().unwrap().len(), 1);
        drop((new_priority, new_held));
        assert!(!new.is_interactive_pending());
    }

    #[tokio::test]
    async fn observation_keeps_opaque_endpoint_and_rejects_foreign_driver() {
        let address = Address([2, 0, 0, 0, 0, 1]);
        let connector = Arc::new(TestConnector::new(Arc::new(TestLink::default()), false));
        let endpoint = connector.scope.issue(b"fixture-scanned-id".to_vec(), Some(address), BleAddressKind::Random);
        let owner = BleSessionManager::new(connector);
        let foreign = BleSessionManager::new(Arc::new(TestConnector::new(Arc::new(TestLink::default()), false)));
        assert!(owner.remember_endpoint(endpoint.clone()));
        assert!(!foreign.remember_endpoint(endpoint.clone()));
        assert!(foreign.acquire_endpoint(&endpoint).await.is_err());
        assert!(foreign.connect_endpoint(endpoint.clone(), &|| true).await.is_err());
        let _guard = owner.acquire(address).await.unwrap();
        let client = owner.connect(address, &|| true).await.unwrap();
        assert_eq!(client.endpoint, endpoint);
        owner.request_stop();
        assert!(!owner.remember_endpoint(endpoint));
    }

    #[tokio::test]
    async fn addressless_endpoint_can_open_and_send_through_core() {
        let connector = Arc::new(TestConnector::new(Arc::new(TestLink::default()), false));
        let endpoint = connector.scope.issue(b"fixture-addressless-id".to_vec(), None, BleAddressKind::Unknown);
        let owner = BleSessionManager::new(connector);
        let _guard = owner.acquire_endpoint(&endpoint).await.unwrap();
        let client = owner.connect_endpoint(endpoint.clone(), &|| true).await.unwrap();
        assert_eq!(client.endpoint, endpoint);
        client.write_payload(b"fixture").await.unwrap();
    }

    #[tokio::test]
    async fn both_native_framing_modes_round_trip_without_platform_adapter() {
        let data: Vec<u8> = (0..80).map(|n| if n % 3 == 0 { 0xff } else { n }).collect();
        for is_fdaa in [false, true] {
            let (client, link) = client(is_fdaa).await;
            client.write_payload(&data).await.unwrap();
            let writes = link.writes.lock().unwrap();
            let mut reassembler = GattFrameReassembler::new();
            assert!(writes.len() > 1);
            assert!(writes.iter().all(|(_, ack)| !ack));
            let received: Vec<_> = writes
                .iter()
                .filter_map(|(frame, _)| reassembler.feed(frame))
                .collect();
            assert_eq!(received, vec![data.clone()]);
        }
    }

    #[tokio::test]
    async fn stream_write_falls_back_for_only_the_rejected_ack_fragment() {
        let (client, link) = client(false).await;
        link.reject_next_ack.store(true, Ordering::SeqCst);
        client.write_stream_payload(&[7; 32]).await.unwrap();
        let writes = link.writes.lock().unwrap();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0].0, writes[1].0);
        assert_eq!(
            writes.iter().map(|(_, ack)| *ack).collect::<Vec<_>>(),
            vec![true, false, true]
        );
    }
}
