//! MacBook 的云查找只接受当前身份下已认证的对端。所有异步结果落地前再检查账号、
//! 身份代次、运行代次及关联目标，账号缓存写入仍走原有会话门禁。

use super::Runtime;
use crate::continuity::{
    auth::peer_store::TrustedPeerStore,
    identity::bootstrap::BootstrapPaths,
    netbus::peer::ShortDeviceId,
    sdk::host_adapter::HostAdapter,
};
use crate::host::{async_rt, device_profile::DeviceMode, lock_policy::lock_required};
use crate::services::{
    deviceprofile::cloud::{self, Bindings, CloudPeerOptions},
    micloud::{CloudFindDeviceView, MiCloudAccountClient},
    ringfind::remote_state::{RemoteRingPhase, RingToken},
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc, time::Duration};

struct CloudPeer {
    root: PathBuf,
    target: String,
    did: String,
    client: MiCloudAccountClient,
    identity_revision: u64,
    generation: u64,
}

impl CloudPeer {
    fn scope(&self, bindings: &Bindings) -> String {
        let mut hash = Sha256::new();
        hash.update(self.client.user_id.as_bytes());
        hash.update(self.identity_revision.to_be_bytes());
        hash.update(self.generation.to_be_bytes());
        hash.update(self.did.as_bytes());
        if let Some(fid) = bindings.target(&self.did) {
            hash.update(fid.as_bytes());
        }
        hex::encode(hash.finalize())
    }

    fn active(&self, runtime: &Runtime) -> bool {
        let snapshot = runtime.sdk_host.snapshot();
        !runtime.is_closed() && runtime.cross_device_flow_enabled()
            && snapshot.identity_revision == self.identity_revision
            && snapshot.account.as_ref().is_some_and(|a| a.user_id == self.client.user_id)
            && runtime.engine.snapshot().generation == self.generation
            && runtime.engine.stop_token().is_some_and(|stop| !stop.is_stopped())
    }

    fn bound(&self, runtime: &Runtime, fid: &str) -> bool {
        self.active(runtime) && Bindings::load(&self.root)
            .is_ok_and(|map| map.target(&self.did) == Some(fid))
    }

    /// 被动读取最近上报状态。这里不能复用“刷新定位”按钮的命令或强制刷新参数。
    async fn status(&self, fid: &str) -> Result<CloudFindDeviceView> {
        let item = self.client.get_find_device_status(&self.client.user_id, fid, false).await?;
        ensure!(item.user_id == self.client.user_id && item.fid == fid, "云设备与当前关联不符");
        Ok(item)
    }

    fn publish(&self, runtime: &Runtime, item: &CloudFindDeviceView) {
        let Some(level) = item.battery_level.and_then(|level| u8::try_from(level).ok()) else { return };
        let Ok(_guard) = runtime.account.credential_update.lock() else { return };
        if item.user_id != self.client.user_id || !self.bound(runtime, &item.fid) { return; }
        runtime.plugin_host.deviceprofile.update_cloud_battery(
            &self.target, level, item.charging_known.then_some(item.battery_charging),
            item.battery_update_time.and_then(|time| u64::try_from(time).ok()),
        );
        runtime.changes.notify(crate::application_events::Domain::Device);
    }
}

impl Runtime {
    fn trusted_cloud_peer(self: &Arc<Self>, target: &str) -> Result<CloudPeer> {
        let snapshot = self.sdk_host.snapshot();
        ensure!(snapshot.local_device.device_type == DeviceMode::MacBook.device_type(), "仅支持 MacBook 身份");
        let account = snapshot.account.context("请先登录小米账号")?;
        let generation = self.engine.snapshot().generation;
        let (identity, _) = self.engine.local_authenticated_identity(snapshot.identity_revision)
            .context("本地身份尚未就绪")?;
        let root = self.identity_data_dir();
        let paths = BootstrapPaths::for_data_dir(&root);
        let trust = TrustedPeerStore::load(paths.trusted_peers, &identity)?;
        let (short, did) = trusted_target(&trust, target, self.resolve_sdk_identity(target))?;
        let client = self.cloud_client_for_generation(&account.user_id, self.account_session_generation())
            .context("未获得云端查找授权")?;
        let peer = CloudPeer {
            root, target: short.to_string(), did, client,
            identity_revision: snapshot.identity_revision, generation,
        };
        ensure!(peer.active(self), "设备身份已切换");
        Ok(peer)
    }

    /// 查询时返回选择范围；提交时必须仍属于同一设备、账号和服务代次，并重新核对云端列表。
    pub(crate) async fn cloud_peer_options(
        self: &Arc<Self>, target: &str, change: Option<(String, Option<String>)>,
    ) -> Result<CloudPeerOptions> {
        let peer = self.trusted_cloud_peer(target)?;
        let unbind = matches!(&change, Some((_, None)));
        let list = if unbind {
            Vec::new()
        } else {
            cloud::same_account_list(&peer.client.user_id, peer.client.list_find_devices().await?)
        };
        let bindings = {
            let _account = lock_required(&self.account.credential_update, "账号更新事务")?;
            ensure!(peer.active(self), "设备身份已变化，请刷新");
            let mut bindings = Bindings::load(&peer.root)?;
            if let Some((scope, choice)) = change {
                ensure!(scope == peer.scope(&bindings), "设备身份或关联已变化，请刷新");
                ensure!(!self.plugin_host.ringfind.impl_handle().remote_snapshots().iter().any(|op|
                    (op.target.eq_ignore_ascii_case(target) || op.target.eq_ignore_ascii_case(&peer.target)
                        || self.resolve_sdk_peer(&op.target).is_some_and(|id| id.to_string() == peer.target))
                    && !matches!(op.phase, RemoteRingPhase::Stopped | RemoteRingPhase::Failed | RemoteRingPhase::Unknown)
                ), "请先停止设备响铃");
                bindings.select(&peer.did, choice.as_deref(), &list)?;
                bindings.save(&peer.root)?;
                self.plugin_host.deviceprofile.forget_cloud_battery(&peer.target);
                self.changes.notify(crate::application_events::Domain::Device);
            }
            bindings
        };
        if let Some(fid) = bindings.target(&peer.did) {
            if let Some(item) = list.iter().find(|item| item.fid == fid) {
                peer.publish(self, item);
            }
        }
        ensure!(peer.active(self), "设备身份已变化，请刷新");
        Ok(bindings.options(&peer.did, peer.scope(&bindings), &list))
    }

    /// 只轮询已显式关联的设备，不在同步服务线程上等待网络。
    pub(super) fn refresh_cloud_batteries(self: &Arc<Self>, targets: Vec<String>) {
        if targets.is_empty() || self.device_mode() != DeviceMode::MacBook
            || !self.identity_data_dir().join("cloud-peers.json").is_file() { return; }
        let runtime = self.clone();
        async_rt::spawn(async move {
            for target in targets {
                let Ok(peer) = runtime.trusted_cloud_peer(&target) else { continue };
                let Ok(bindings) = Bindings::load(&peer.root) else { continue };
                let Some(fid) = bindings.target(&peer.did) else { continue };
                if let Ok(item) = peer.status(fid).await {
                    peer.publish(&runtime, &item);
                }
            }
        });
    }

    pub(super) fn send_cloud_ring(self: &Arc<Self>, target: String, token: RingToken, start: bool) {
        let runtime = self.clone();
        async_rt::spawn(async move {
            let ring = runtime.plugin_host.ringfind.impl_handle();
            let fail = |message| ring.remote_failure(&token, RemoteRingPhase::Failed, message);
            let Ok(peer) = runtime.trusted_cloud_peer(&target) else {
                return fail("请先登录云服务，并通过同账号认证连接设备");
            };
            let Ok(bindings) = Bindings::load(&peer.root) else {
                return fail("无法读取云设备关联，请重新关联");
            };
            let Some(fid) = bindings.target(&peer.did) else {
                return fail("请先在设备详情中关联小米云查找设备");
            };
            let current = || ring.remote_is_current(&token) && peer.bound(&runtime, fid);
            if !current() { return; }
            let Ok(item) = peer.status(fid).await else {
                return fail("云端查找不可用，请检查网络和手机的查找设备开关");
            };
            peer.publish(&runtime, &item);
            let Ok((component, cmd)) = cloud::ring_command(&item, start) else {
                return fail(if start { "设备离线或不支持云端响铃" } else { "设备不支持云端停止响铃" });
            };
            if !current() || !ring.remote_phase(&token, RemoteRingPhase::Sending) { return; }
            let result = peer.client.submit_find_command(&item.user_id, fid, component, cmd).await;
            if !current() { return; }
            let Ok(message_id) = result else {
                return ring.remote_failure(&token, RemoteRingPhase::Unknown, "云端命令结果未知，请检查手机状态");
            };
            ring.remote_phase(&token, RemoteRingPhase::AwaitingConfirmation);
            if let Some(message_id) = message_id {
                for _ in 0..6 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if !current() { return; }
                    let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(3), peer.status(fid)).await
                        else { continue };
                    if !current() { return; }
                    if cloud::confirmed(&item, &status, &message_id, component, start) {
                        ring.remote_phase(&token, if start { RemoteRingPhase::Ringing } else { RemoteRingPhase::Stopped });
                        return;
                    }
                }
            }
            if current() {
                ring.remote_failure(&token, RemoteRingPhase::Unknown, "云端已受理，未收到匹配的执行确认。可在设备详情尝试停止响铃");
            }
        });
    }
}

/// 活跃路由按完整凭据选择。离线时只能使用唯一的、当前认证库可验证的证书短标识。
pub(super) fn trusted_target(
    trust: &TrustedPeerStore, target: &str, active: Option<interconnect_core::sdk::PeerIdentity>,
) -> Result<(ShortDeviceId, String)> {
    let short = active.as_ref().map(|peer| peer.short_id)
        .or_else(|| ShortDeviceId::from_hex(target)).context("设备尚未认证")?;
    let mut matches = trust.credentials()
        .filter(|c| ShortDeviceId::from_cert_did(&c.did) == Some(short));
    let did = matches.next().context("请先通过同账号认证连接此设备")?.did.clone();
    ensure!(matches.next().is_none(), "无法唯一确定设备，请重新配对");
    if let Some(peer) = active {
        ensure!(peer.cert_did == did, "认证路由与可信凭据不一致");
    }
    Ok((short, did))
}
