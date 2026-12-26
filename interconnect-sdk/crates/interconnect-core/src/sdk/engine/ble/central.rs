//! Engine 主动 BLE 会话的运行代次、认证注册与 Topic 邮箱接入。

use super::{EngineInner, AuthenticatedGeneration, BleSessionManager, SessionHandle, StopToken, Arc, Duration};
use crate::{
    driver_api::BleEndpoint,
    netbus::peer::ShortDeviceId,
    sdk::{EngineEvent, MediumKind},
    session::{ble_central::connect_authenticated_ble_tracked, identity::IdentityStores},
    util::lock_policy::lock_required,
};
use anyhow::{ensure, Context, Result};

impl EngineInner {
    pub(in crate::sdk::engine) fn run_ble_central(self: Arc<Self>, generation: u64, stop: StopToken,
        sessions: SessionHandle, authenticated: Arc<AuthenticatedGeneration>, manager: Arc<BleSessionManager>,
        endpoint: BleEndpoint, expected: Option<ShortDeviceId>,
        task: &crate::sdk::ConnectionTask,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        stop.check()?;
        let snapshot = lock_required(&self.host_snapshot, "宿主身份快照")?.clone();
        ensure!(snapshot.account.as_ref().is_some_and(|account| account.user_id == authenticated.identity.uid), "BLE 本机认证账号已失效");
        let identity_revision = snapshot.identity_revision;
        let current = || !stop.is_stopped() && sessions.is_active() && manager.is_active()
            && !manager.is_interactive_pending()
            && self.ble.generation() == Some(generation)
            && self.host_snapshot.lock().is_ok_and(|host| host.identity_revision == identity_revision);
        ensure!(current(), "BLE 运行代次已结束");
        // 认证网络等待期间不锁住共享存储；独立快照内部的持久化提交由 StopToken 串行化。
        let mut stores = IdentityStores::load_for_generation(authenticated.paths.clone(), &authenticated.identity, stop.clone())?;
        let local_info = lock_required(&authenticated.published, "运行代次身份属性")?.1.clone();
        let mut connection = crate::util::async_rt::block_on_borrowed(connect_authenticated_ble_tracked(
            &manager, endpoint, &authenticated.identity, &local_info, &mut stores, &self.p2p, &stop, expected, Duration::from_secs(20),
            &|| task.authenticating(),
        ))?;
        stop.check()?;
        lock_required(&authenticated.stores, "运行代次可信存储")?.reload_from_disk(&authenticated.identity)?;
        let verified = connection.peer().clone();
        let peer = connection.peer_identity().context("BLE 认证缺少证书路由身份")?;
        ensure!(self.host.allow_peer_connect(&peer), "宿主拒绝 BLE 已认证对端");
        let active = || current() && self.host.allow_peer_connect(&peer)
            && authenticated.stores.lock().is_ok_and(|stores| stores.contains_verified_peer(&verified));
        ensure!(active(), "BLE 已认证线路失效");
        task.authenticated(&peer);
        task.initializing();
        let registration = task.commit_ready(|| sessions.register_topic_session(&peer))?;
        tracing::info!(medium = "ble", "BLE 中心 MessageCenter 会话已就绪");
        self.events.publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
        self.events.message_center_ready(generation, peer.clone(), MediumKind::Ble);
        let result = (|| -> Result<()> {
            while active() && connection.is_active() {
                let local_info = lock_required(&authenticated.published, "运行代次身份属性")?.1.clone();
                if let Some(metadata) = crate::util::async_rt::block_on_borrowed(connection.poll_with_topics(
                    &local_info, &self.topics, registration.claim_topics(), &active,
                ))? {
                    if active() { self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Ble, metadata); }
                }
                if let Some(key) = connection.take_authenticated_adv_key().filter(|_| active()) {
                    lock_required(&authenticated.stores, "运行代次可信存储")?.record_authenticated_adv_key(&authenticated.identity, &verified, key)?;
                }
            }
            Ok(())
        })();
        drop(connection);
        drop(registration);
        task.finish(&result);
        self.events.message_center_closed(generation, &peer, MediumKind::Ble);
        self.events.publish(EngineEvent::PeerDisconnected { peer });
        if let Err(ref error) = result {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (code, status) = crate::errors::SdkError::session_diagnostics(error);
            if stop.is_stopped() || manager.is_interactive_pending() {
                if let Some(status) = status {
                    tracing::debug!(code, status, elapsed_ms, error = %format!("{error:#}"), "BLE 中心 MessageCenter 会话已让路关闭");
                } else {
                    tracing::debug!(code, elapsed_ms, error = %format!("{error:#}"), "BLE 中心 MessageCenter 会话已让路关闭");
                }
            } else if let Some(status) = status {
                tracing::info!(code, status, elapsed_ms, error = %format!("{error:#}"), "BLE 中心 MessageCenter 会话结束");
            } else {
                tracing::info!(code, elapsed_ms, error = %format!("{error:#}"), "BLE 中心 MessageCenter 会话结束");
            }
        }
        result
    }
}
