//! Engine 主动 BLE 会话的运行代次、认证注册与 Topic 邮箱接入。

use super::{EngineInner, WlanGeneration, BleSessionManager, SessionHandle, StopToken, Arc, Duration};
use crate::{
    driver_api::BleEndpoint,
    identity::bootstrap::BootstrapPaths,
    netbus::peer::ShortDeviceId,
    sdk::{EngineEvent, MediumKind},
    session::{ble_central::connect_authenticated_ble, identity::IdentityStores},
};
use anyhow::{ensure, Context, Result};

impl EngineInner {
    pub(in crate::sdk::engine) fn run_ble_central(self: Arc<Self>, generation: u64, stop: StopToken,
        sessions: SessionHandle, wlan: Arc<WlanGeneration>, manager: Arc<BleSessionManager>,
        endpoint: BleEndpoint, expected: Option<ShortDeviceId>,
    ) -> Result<()> {
        stop.check()?;
        let snapshot = self.host_snapshot.lock().unwrap().clone();
        ensure!(snapshot.account.as_ref().is_some_and(|account| account.user_id == wlan.identity.uid), "BLE 本机认证账号已失效");
        let identity_revision = snapshot.identity_revision;
        let current = || !stop.is_stopped() && sessions.is_active() && manager.is_active()
            && self.ble.generation() == Some(generation)
            && self.host_snapshot.lock().unwrap().identity_revision == identity_revision;
        ensure!(current(), "BLE 运行代次已结束");
        // 认证网络等待期间不锁住共享存储；独立快照内部的持久化提交由 StopToken 串行化。
        let mut stores = IdentityStores::load_for_generation(BootstrapPaths::for_data_dir(&self.config.data_dir), &wlan.identity, stop.clone())?;
        let local_info = wlan.published.lock().unwrap().1.clone();
        let mut connection = crate::util::async_rt::block_on_borrowed(connect_authenticated_ble(
            &manager, endpoint, &wlan.identity, &local_info, &mut stores, &self.p2p, &stop, expected, Duration::from_secs(20),
        ))?;
        stop.check()?;
        wlan.stores.lock().unwrap().reload_from_disk(&wlan.identity)?;
        let verified = connection.peer().clone();
        let peer = connection.peer_identity().context("BLE 认证缺少证书路由身份")?;
        ensure!(self.host.allow_peer_connect(&peer), "宿主拒绝 BLE 已认证对端");
        let active = || current() && self.host.allow_peer_connect(&peer)
            && wlan.stores.lock().unwrap().contains_verified_peer(&verified);
        ensure!(active(), "BLE 已认证线路失效");
        let registration = sessions.register_topic_session(&peer)?;
        self.events.publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
        self.events.message_center_ready(generation, peer.clone(), MediumKind::Ble);
        let result = (|| -> Result<()> {
            while active() && connection.is_active() {
                let local_info = wlan.published.lock().unwrap().1.clone();
                if let Some(metadata) = crate::util::async_rt::block_on_borrowed(connection.poll_with_topics(
                    &local_info, &self.topics, registration.take_topics(), &active,
                ))? {
                    if active() { self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Ble, metadata); }
                }
                if let Some(key) = connection.take_authenticated_adv_key().filter(|_| active()) {
                    wlan.stores.lock().unwrap().record_authenticated_adv_key(&wlan.identity, &verified, key)?;
                }
            }
            Ok(())
        })();
        drop(connection);
        drop(registration);
        self.events.message_center_closed(generation, &peer, MediumKind::Ble);
        self.events.publish(EngineEvent::PeerDisconnected { peer });
        result
    }
}
