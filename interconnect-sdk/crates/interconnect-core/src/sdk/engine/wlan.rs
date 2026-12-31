//! WLAN 运行代次的认证上下文、真实监听器与发现广告。

use super::{authenticated::AuthenticatedGeneration, EngineInner, EngineState, HostSnapshot};
use crate::netbus::peer::ShortDeviceId;
use crate::sdk::{AuthenticatedTrust, ChannelDirection, EngineEvent, MediumKind};
use crate::{
    channel_rpc::run_rpc_channel_with_poll,
    discovery::mdns::{bounded_advertisement_name, ContinuityAdvertiser, LyraAdvertisementConfig},
    driver_api::StopToken,
    netbus::session_registry::SessionHandle,
    sdk::{ChannelContext, CloseReason, ServiceChannelKind, ServiceRegistry},
    service_contract::inline::InlineBusinessRegistry,
    session::{
        identity::IdentityStores,
        p2p::{
            run_wlan_server_upgrade, run_wlan_upgrade, server_endpoint, P2pClient, P2pServices,
            P2pSocket, WlanP2pServerUpgradeRun, WlanP2pUpgradeRun,
        },
        protocol::current_lyra_state_version,
        wlan_auth::{accept_authenticated_for_services, connect_authenticated_for_peer_tracked, AuthenticatedWlan},
        wlan_rpc::WlanRpcSession,
    },
    wire::kcp::{KcpWaitWake, XiaomiKcpListener, XiaomiKcpSession},
    util::lock_policy::CriticalMutex,
};
use anyhow::{ensure, Context, Result};
use sha2::Digest as _;
use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::{Arc, atomic::{AtomicU8, Ordering}},
    time::{Duration, Instant},
};

pub(super) struct WlanGeneration {
    /// 未绑定时不可发布 WLAN 端口；认证身份的生命周期由共享代次持有。
    pub(super) endpoint: Option<SocketAddr>,
    pub(super) listener_error: Option<String>,
    pub(super) auth: Arc<AuthenticatedGeneration>,
    advertiser: CriticalMutex<Option<ContinuityAdvertiser>>,
    advertising_index: AtomicU8,
}

impl WlanGeneration {
    pub(super) fn prepare(
        inner: &EngineInner,
        snapshot: &HostSnapshot,
        stop: &StopToken,
        auth: Option<Arc<AuthenticatedGeneration>>,
    ) -> Result<Option<(Arc<Self>, Option<XiaomiKcpListener>)>> {
        if !inner.config.network.manage_wlan {
            return Ok(None);
        }
        let Some(auth) = auth else { return Ok(None); };
        let bound = XiaomiKcpListener::bind(SocketAddr::from((
            [0, 0, 0, 0],
            inner.config.network.bind_port,
        ))).and_then(|listener| Ok((listener.local_addr()?, listener)));
        let (endpoint, listener, listener_error) = match bound {
            Ok((endpoint, listener)) => (Some(endpoint), Some(listener), None),
            Err(error) if inner.drivers.ble.is_some() || inner.ble_extensions.driver_factory().is_some() => {
                tracing::warn!(%error, "WLAN 监听不可用，保留 BLE 的认证身份上下文");
                (None, None, Some(error.to_string()))
            }
            Err(error) => return Err(error),
        };
        let local_info = auth.build_info(inner, snapshot, endpoint.map(|addr| addr.port()))?;
        let device_name = local_info.device_name.clone();
        let advertising_index = rand::random::<u8>();
        let advertiser = if let Some(endpoint) = endpoint.filter(|_| inner.config.network.discovery_enabled) {
            let mut config = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
                &auth.profile,
                &auth.identity,
                bounded_advertisement_name(&device_name),
                current_lyra_state_version()?,
                endpoint.port(),
                advertising_index,
            )?;
            config.extensions = snapshot.local_device.capabilities.mdns_extensions.clone();
            for specification in inner.registry.specifications() {
                config.extensions.extend(
                    specification
                        .mdns_extensions
                        .into_iter()
                        .map(|record| (record.tag, record.payload)),
                );
            }
            match ContinuityAdvertiser::register(&config, inner.host.as_ref()) {
                Ok(advertiser) => Some(advertiser),
                Err(error) => {
                    // 无可用 LAN 地址时保留已绑定监听和 BLE 角色；周期刷新会重新尝试广播。
                    tracing::warn!(%error, "当前无法发布 WLAN 发现广播");
                    None
                }
            }
        } else {
            None
        };
        auth.publish_info(local_info, stop)?;
        Ok(Some((
            Arc::new(Self {
                endpoint,
                listener_error,
                auth,
                advertiser: CriticalMutex::new(advertiser, "WLAN mDNS 广播器"),
                advertising_index: AtomicU8::new(advertising_index),
            }),
            listener,
        )))
    }

    pub(super) fn accept(
        &self,
        inner: &EngineInner,
        stop: &StopToken,
        session: XiaomiKcpSession,
    ) -> Result<AuthenticatedWlan> {
        stop.check()?;
        // 网络握手不持有共享身份锁，否则双向同时连接会互相阻塞。
        let paths = self.auth.paths.clone();
        let mut stores = IdentityStores::load_for_generation(paths, &self.auth.identity, stop.clone())?;
        let device_name = self.auth.published.lock()?.0.clone();
        let result = accept_authenticated_for_services(
            session,
            &self.auth.identity,
            &self.auth.profile,
            &device_name,
            &mut stores,
            &inner.p2p,
            stop,
            Duration::from_secs(20),
            &inner.registry,
        );
        stop.check()?;
        self.auth.stores.lock()?.reload_from_disk(&self.auth.identity)?;
        result
    }

    pub(super) fn connect(
        &self,
        inner: &EngineInner,
        stop: &StopToken,
        endpoint: SocketAddr,
        expected: Option<ShortDeviceId>,
        task: &crate::sdk::ConnectionTask,
    ) -> Result<AuthenticatedWlan> {
        stop.check()?;
        let paths = self.auth.paths.clone();
        let mut stores = IdentityStores::load_for_generation(paths, &self.auth.identity, stop.clone())?;
        let device_name = self.auth.published.lock()?.0.clone();
        let result = connect_authenticated_for_peer_tracked(
            endpoint,
            &self.auth.identity,
            &self.auth.profile,
            &device_name,
            &mut stores,
            &inner.p2p,
            stop,
            expected,
            Duration::from_secs(20),
            &|| task.authenticating(),
        );
        stop.check()?;
        self.auth.stores.lock()?.reload_from_disk(&self.auth.identity)?;
        result
    }

    pub(super) fn stop(&self) {
        self.advertiser.teardown(|slot| {
            slot.take();
        });
    }

    pub(super) fn refresh(
        &self,
        inner: &EngineInner,
        snapshot: &HostSnapshot,
        stop: &StopToken,
    ) -> Result<()> {
        stop.check()?;
        let local_info = self.auth.build_info(inner, snapshot, self.endpoint.map(|addr| addr.port()))?;
        let device_name = local_info.device_name.clone();
        self.refresh_advertiser(inner, snapshot, &device_name, stop)?;
        self.auth.publish_info(local_info, stop)
    }

    fn refresh_advertiser(&self, inner: &EngineInner, snapshot: &HostSnapshot, device_name: &str, stop: &StopToken) -> Result<()> {
        if !inner.config.network.discovery_enabled { return Ok(()); }
        let Some(endpoint) = self.endpoint else { return Ok(()); };
        stop.check()?;
        let mut config = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
            &self.auth.profile, &self.auth.identity, bounded_advertisement_name(device_name),
            current_lyra_state_version()?, endpoint.port(),
            self.advertising_index.fetch_add(1, Ordering::Relaxed).wrapping_add(1),
        )?;
        config.extensions = snapshot.local_device.capabilities.mdns_extensions.clone();
        for specification in inner.registry.specifications() {
            config.extensions.extend(specification.mdns_extensions.into_iter().map(|record| (record.tag, record.payload)));
        }
        let mut advertiser = self.advertiser.lock()?;
        stop.check()?;
        if advertiser.as_mut().is_some_and(|current| current.update(&config, inner.host.as_ref()).is_ok()) {
            return Ok(());
        }
        advertiser.take();
        match ContinuityAdvertiser::register(&config, inner.host.as_ref()) {
            Ok(next) if !stop.is_stopped() => *advertiser = Some(next),
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "WLAN 发现广播暂不可用"),
        }
        Ok(())
    }

    /// 每五秒重建并发布最新本机设备信息与发现广播，不重建证书或本机 AdvKey。
    /// 后台网卡信息或业务服务在代次启动后变化时可即时同步至 `auth.published`，已连接会话仅在实质字段变化时重发。
    fn refresh_periodic(&self, inner: &EngineInner, stop: &StopToken) -> Result<()> {
        stop.check()?;
        let snapshot = inner.host_snapshot.lock()?.clone();
        ensure!(
            snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.user_id == self.auth.identity.uid),
            "WLAN 广播账号已失效"
        );
        self.refresh(inner, &snapshot, stop)
    }
}

impl EngineInner {
    pub(super) fn run_wlan_listener(
        self: Arc<Self>,
        generation: u64,
        wlan: Arc<WlanGeneration>,
        stop: StopToken,
        mut listener: XiaomiKcpListener,
    ) {
        let mut next_advertisement = Instant::now() + Duration::from_secs(5);
        while !stop.is_stopped() {
            if Instant::now() >= next_advertisement {
                if let Err(error) = wlan.refresh_periodic(&self, &stop) {
                    tracing::debug!(%error, "刷新 WLAN 发现广播未完成");
                }
                next_advertisement = Instant::now() + Duration::from_secs(5);
            }
            match listener.accept_next(self.config.network.accept_timeout) {
                Ok(session) => {
                    if stop.is_stopped() {
                        break;
                    }
                    let inner = self.clone();
                    let wlan = wlan.clone();
                    let worker_stop = stop.clone();
                    if let Err(error) =
                        self.spawn_worker(generation, "interconnect-wlan-accept", move || {
                            let started = Instant::now();
                            let log_stop = worker_stop.clone();
                            let result =
                                wlan.accept(&inner, &worker_stop, session)
                                    .and_then(|connection| {
                                        inner.run_wlan_peer(
                                            generation,
                                            wlan,
                                            worker_stop,
                                            connection,
                                            None,
                                            None,
                                        )
                                    });
                            if let Err(error) = result {
                                let elapsed_ms =
                                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                                let (code, status) =
                                    crate::errors::SdkError::session_diagnostics(&error);
                                if log_stop.is_stopped() {
                                    if let Some(status) = status {
                                        tracing::debug!(code, status, elapsed_ms, error = %format!("{error:#}"), "WLAN 入站会话结束");
                                    } else {
                                        tracing::debug!(code, elapsed_ms, error = %format!("{error:#}"), "WLAN 入站会话结束");
                                    }
                                } else if let Some(status) = status {
                                    tracing::warn!(code, status, elapsed_ms, error = %format!("{error:#}"), "WLAN 入站会话结束");
                                } else {
                                    tracing::warn!(code, elapsed_ms, error = %format!("{error:#}"), "WLAN 入站会话结束");
                                }
                            }
                        })
                    {
                        if stop.is_stopped() {
                            break;
                        }
                        tracing::debug!(%error, "跳过本次 WLAN 入站连接");
                    }
                }
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::TimedOut) => {}
                Err(error) => {
                    tracing::warn!(%error, "WLAN 监听暂时失败");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    pub(super) fn run_wlan_peer(
        self: &Arc<Self>,
        generation: u64,
        wlan: Arc<WlanGeneration>,
        stop: StopToken,
        mut connection: AuthenticatedWlan,
        expected: Option<ShortDeviceId>,
        task: Option<&crate::sdk::ConnectionTask>,
    ) -> Result<()> {
        stop.check()?;
        let peer = connection
            .peer_identity()
            .ok_or_else(|| anyhow::anyhow!("认证未提供可路由身份"))?;
        if !expected.is_none_or(|id| id == peer.short_id) {
            return Err(crate::domain::failure::HandshakeError::local_gate(
                crate::domain::failure::HandshakeErrorKind::AuthenticationFailed,
                crate::domain::failure::HandshakeRejectStage::PeerIdentityMismatch,
                "认证对端与发现身份不匹配",
            )
            .into());
        }
        ensure!(self.host.allow_peer_connect(&peer), "宿主拒绝对端连接");
        if let Some(task) = task { task.authenticated(&peer); }
        let sessions = {
            let lifecycle = self.lock_lifecycle()?;
            ensure!(
                lifecycle.generation == generation && lifecycle.state == EngineState::Running,
                "认证所属运行代次已结束"
            );
            lifecycle
                .run
                .as_ref()
                .expect("运行中存在代次")
                .sessions
                .clone()
        };
        let message_center_root = connection.is_message_center_root();
        let mut registration = if message_center_root { sessions.register_initializing_wlan(&peer)? } else { sessions.register_direct_session(&peer)? };
        let wake = Arc::new(KcpWaitWake::new()?);
        connection.transport().set_wait_wake(Some(Arc::clone(&wake)));
        let _stop_wake_guard = {
            let stop_wake = Arc::clone(&wake);
            stop.register_wake(Arc::new(move || stop_wake.notify()))
        };
        {
            let reg_wake = Arc::clone(&wake);
            registration.set_waker(Arc::new(move || reg_wake.notify()));
        }
        if let Some(task) = task { task.initializing(); }
        self.events
            .publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
        let mut router = WlanRpcSession::with_auth_context(
            &mut connection,
            wlan.auth.identity.clone(),
            wlan.auth.paths.clone(),
        )
        .with_p2p(self.p2p.clone(), self.host.clone());
        let mut ready_reported = false;
        let ready_deadline = Instant::now() + Duration::from_secs(20);
        let result = (|| -> Result<()> {
            let mut first_job = if message_center_root {
                None
            } else {
                let request = connection.take_accepted_root_request().context("直接业务根缺少已接受 Request")?;
                router.initialize_direct_root(&mut connection, request, &self.registry)?
            };
            let peer_public_key_sha256: [u8; 32] =
                sha2::Sha256::digest(connection.peer().public_key).into();
            while !stop.is_stopped() && sessions.is_active() {
                let seen_wake = wake.snapshot();
                ensure!(
                    wlan.auth
                        .stores
                        .lock()?
                        .contains_verified_peer_with_fingerprint(
                            connection.peer(),
                            &peer_public_key_sha256,
                        ),
                    "已认证 WLAN 对端的可信凭据已失效"
                );
                let local_info = wlan.auth.published.lock()?.1.clone();
                let publications = if message_center_root && router.topic_ready() {
                    registration.claim_topics()
                } else {
                    Vec::new()
                };
                let requests = if message_center_root && router.topic_ready() {
                    registration.take_open_requests()
                } else {
                    Vec::new()
                };
                let mut jobs = if message_center_root {
                    router.poll_with_topics(
                        &mut connection, &wlan.auth.identity.uid, &local_info, &self.registry, requests,
                        &self.topics, publications, &stop,
                    )?
                } else {
                    router.poll(&mut connection, &wlan.auth.identity.uid, &local_info, &self.registry, Vec::new(), &stop)?
                };
                if let Some(job) = first_job.take() { jobs.push(job); }
                if !message_center_root && router.direct_root_finished() { break; }
                for update in router.take_networking_updates() {
                    stop.check()?;
                    match update {
                        crate::session::NetworkingUpdate::RemoteAdvKey(key) => {
                            wlan.auth.stores.lock()?.record_authenticated_adv_key(
                                &wlan.auth.identity, connection.peer(), key,
                            )?;
                        }
                        crate::session::NetworkingUpdate::Metadata(metadata) => {
                            self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Wlan, metadata);
                        }
                    }
                }
                if message_center_root && router.topic_ready() && !ready_reported {
                    stop.check()?;
                    let mut commit = || {
                        registration.mark_message_center_ready(&peer)?;
                        self.events.message_center_ready(generation, peer.clone(), MediumKind::Wlan);
                        Ok(())
                    };
                    if let Some(task) = task {
                        task.commit_ready(commit)?;
                    } else {
                        commit()?;
                    }
                    ready_reported = true;
                } else if message_center_root && !router.topic_ready() && !ready_reported && Instant::now() >= ready_deadline {
                    return Err(crate::domain::failure::HandshakeError::local_gate(
                        crate::domain::failure::HandshakeErrorKind::Timeout,
                        crate::domain::failure::HandshakeRejectStage::NetworkingExchangeTimeout,
                        "WLAN MessageCenter 设备信息与广播密钥交换超时",
                    )
                    .into());
                }
                for event in router.take_route_events() {
                    self.events.publish(event);
                }
                for upgrade in router.take_p2p_upgrades() {
                    if let Err(error) = server_endpoint(&upgrade.config) {
                        tracing::warn!(
                            service = %upgrade.service_name,
                            logi_conn_id = upgrade.logi_conn_id,
                            %error,
                            "WLAN RPC 收到的 P2P ServerAvailable 端点无效，跳过升级"
                        );
                        continue;
                    }
                    let inner = self.clone();
                    let sessions = sessions.clone();
                    let worker_stop = stop.clone();
                    let peer = peer.clone();
                    let account = wlan.auth.identity.uid.clone();
                    let local_device_type = wlan.auth.identity.device_type;
                    let short_id = local_info.device_id_short.clone();
                    let local_name = local_info.device_name.clone();
                    let credential = local_info
                        .trusted_group
                        .as_ref()
                        .map(prost::Message::encode_to_vec)
                        .unwrap_or_default();
                    let service_name = upgrade.service_name.clone();
                    let worker_service = service_name.clone();
                    let wire_service = upgrade.wire_service.clone();
                    let logi_conn_id = upgrade.logi_conn_id;
                    if let Err(error) =
                        self.spawn_worker(generation, "interconnect-wlan-p2p-upgrade", move || {
                            let started = Instant::now();
                            // 单网卡切换至手机 P2P GO 期间，父级局域网 KCP 连接可能短暂断开；
                            // 预先为已认证对端注册独立会话，确保数据通道准入与回调期间对端身份保持有效。
                            let _direct_session = match sessions.register_direct_session(&peer) {
                                Ok(guard) => guard,
                                Err(error) => {
                                    tracing::warn!(
                                        service = %worker_service,
                                        wire_service = %wire_service,
                                        logi_conn_id,
                                        %error,
                                        "WLAN P2P 升级会话注册失败"
                                    );
                                    return;
                                }
                            };
                            let services = Arc::new(EngineP2pServices {
                                registry: inner.registry.clone(),
                                sessions: sessions.clone(),
                                stop: worker_stop.clone(),
                                account: account.clone(),
                            });
                            let inline = InlineBusinessRegistry::for_generation(
                                inner.registry.clone(),
                                worker_stop.clone(),
                                sessions.clone(),
                            );
                            let client = P2pClient::new(
                                inner.p2p.clone(),
                                worker_stop.clone(),
                                services,
                                inline,
                            );
                            let outcome = run_wlan_upgrade(WlanP2pUpgradeRun {
                                peer_on_lan: upgrade.peer_on_lan,
                                p2p_required_on_lan: upgrade.p2p_required_on_lan,
                                wire_service: upgrade.wire_service,
                                client,
                                config: upgrade.config,
                                local_id: upgrade.local_id,
                                peer_id: upgrade.peer_id,
                                id: upgrade.logi_conn_id,
                                short_id,
                                name: local_name,
                                local_device_type,
                                uid: account,
                                credential,
                                keys: upgrade.keys,
                                peer,
                                request: upgrade.request,
                                role_pair_type: upgrade.role_pair_type,
                            });
                            if let Err(error) = outcome {
                                let elapsed_ms =
                                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                                let (code, status) =
                                    crate::errors::SdkError::session_diagnostics(&error);
                                if worker_stop.is_stopped() {
                                    if let Some(status) = status {
                                        tracing::debug!(
                                            service = %worker_service,
                                            logi_conn_id,
                                            code,
                                            status,
                                            elapsed_ms,
                                            error = %format!("{error:#}"),
                                            "WLAN P2P 升级会话结束"
                                        );
                                    } else {
                                        tracing::debug!(
                                            service = %worker_service,
                                            logi_conn_id,
                                            code,
                                            elapsed_ms,
                                            error = %format!("{error:#}"),
                                            "WLAN P2P 升级会话结束"
                                        );
                                    }
                                } else if let Some(status) = status {
                                    tracing::warn!(
                                        service = %worker_service,
                                        logi_conn_id,
                                        code,
                                        status,
                                        elapsed_ms,
                                        error = %format!("{error:#}"),
                                        "WLAN P2P 升级会话失败"
                                    );
                                } else {
                                    tracing::warn!(
                                        service = %worker_service,
                                        logi_conn_id,
                                        code,
                                        elapsed_ms,
                                        error = %format!("{error:#}"),
                                        "WLAN P2P 升级会话失败"
                                    );
                                }
                            }
                        })
                    {
                        tracing::warn!(
                            service = %service_name,
                            logi_conn_id,
                            %error,
                            "启动 WLAN P2P 升级工作线程失败"
                        );
                    }
                }
                for server_upgrade in router.take_p2p_server_upgrades() {
                    let inner = self.clone();
                    let sessions = sessions.clone();
                    let worker_stop = stop.clone();
                    let peer = peer.clone();
                    let account = wlan.auth.identity.uid.clone();
                    let local_device_type = wlan.auth.identity.device_type;
                    let short_id = local_info.device_id_short.clone();
                    let local_name = local_info.device_name.clone();
                    let credential = local_info
                        .trusted_group
                        .as_ref()
                        .map(prost::Message::encode_to_vec)
                        .unwrap_or_default();
                    let service_name = server_upgrade.service_name.clone();
                    let worker_service = service_name.clone();
                    let wire_service = server_upgrade.wire_service.clone();
                    let logi_conn_id = server_upgrade.logi_conn_id;
                    let local_addr = server_upgrade.local_addr;
                    if let Err(error) = self.spawn_worker(
                        generation,
                        "interconnect-wlan-p2p-server-upgrade",
                        move || {
                            let started = Instant::now();
                            tracing::info!(
                                service = %worker_service,
                                wire_service = %wire_service,
                                logi_conn_id,
                                %local_addr,
                                "启动 WLAN P2P 本地 Autonomous GO 服务端工作线程"
                            );
                            let _direct_session = match sessions.register_direct_session(&peer) {
                                Ok(guard) => guard,
                                Err(error) => {
                                    tracing::warn!(
                                        service = %worker_service,
                                        wire_service = %wire_service,
                                        logi_conn_id,
                                        %error,
                                        "WLAN P2P 本地 Autonomous GO 服务端会话注册失败"
                                    );
                                    return;
                                }
                            };
                            let services = Arc::new(EngineP2pServices {
                                registry: inner.registry.clone(),
                                sessions: sessions.clone(),
                                stop: worker_stop.clone(),
                                account: account.clone(),
                            });
                            let inline = InlineBusinessRegistry::for_generation(
                                inner.registry.clone(),
                                worker_stop.clone(),
                                sessions.clone(),
                            );
                            let client = P2pClient::new(
                                inner.p2p.clone(),
                                worker_stop.clone(),
                                services,
                                inline,
                            );
                            let outcome = run_wlan_server_upgrade(WlanP2pServerUpgradeRun {
                                client,
                                listener: server_upgrade.listener,
                                go_guard: server_upgrade.go_guard,
                                local_id: server_upgrade.local_id,
                                peer_id: server_upgrade.peer_id,
                                id: server_upgrade.logi_conn_id,
                                short_id,
                                name: local_name,
                                local_device_type,
                                uid: account,
                                credential,
                                keys: server_upgrade.keys,
                                peer,
                                request: server_upgrade.request,
                            });
                            if let Err(error) = outcome {
                                let elapsed_ms =
                                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                                let (code, status) =
                                    crate::errors::SdkError::session_diagnostics(&error);
                                if worker_stop.is_stopped() {
                                    if let Some(status) = status {
                                        tracing::debug!(
                                            service = %worker_service,
                                            logi_conn_id,
                                            code,
                                            status,
                                            elapsed_ms,
                                            error = %format!("{error:#}"),
                                            "WLAN P2P 本地 Autonomous GO 服务端会话结束"
                                        );
                                    } else {
                                        tracing::debug!(
                                            service = %worker_service,
                                            logi_conn_id,
                                            code,
                                            elapsed_ms,
                                            error = %format!("{error:#}"),
                                            "WLAN P2P 本地 Autonomous GO 服务端会话结束"
                                        );
                                    }
                                } else if let Some(status) = status {
                                    tracing::warn!(
                                        service = %worker_service,
                                        logi_conn_id,
                                        code,
                                        status,
                                        elapsed_ms,
                                        error = %format!("{error:#}"),
                                        "WLAN P2P 本地 Autonomous GO 服务端会话失败"
                                    );
                                } else {
                                    tracing::warn!(
                                        service = %worker_service,
                                        logi_conn_id,
                                        code,
                                        elapsed_ms,
                                        error = %format!("{error:#}"),
                                        "WLAN P2P 本地 Autonomous GO 服务端会话失败"
                                    );
                                }
                            }
                        },
                    ) {
                        tracing::warn!(
                            service = %service_name,
                            logi_conn_id,
                            %error,
                            "启动 WLAN P2P 本地 Autonomous GO 服务端工作线程失败"
                        );
                    }
                }
                for negotiated in jobs {
                    let inner = self.clone();
                    let sessions = sessions.clone();
                    let job_stop = stop.clone();
                    let peer = peer.clone();
                    let account = wlan.auth.identity.uid.clone();
                    let failed_service = negotiated.service_name.clone();
                    let failed_peer = peer.clone();
                    let direction = negotiated.direction;
                    let trust_level = negotiated.trust_level;
                    let failure_alive = negotiated.alive.clone();
                    let failure_lease = negotiated.sender.as_ref().map(|sender| sender.sender().lease_id());
                    let worker_lease = failure_lease.clone();
                    match negotiated.job.into_transport() {
                        crate::session::wlan_rpc::RpcTransportJob::Proxy(endpoint) => {
                            let route = negotiated.sender.unwrap_or_else(|| {
                                sessions
                                    .routes
                                    .register(&peer.short_id.to_string(), &negotiated.service_name)
                            });
                            if let Err(error) = self.attach_authenticated_proxy_rpc_connection(
                                endpoint,
                                peer.clone(),
                                &negotiated.service_name,
                                direction,
                                MediumKind::Wlan,
                                AuthenticatedTrust::SameAccount,
                                route,
                                Some(negotiated.alive.clone()),
                            ) {
                                failure_alive.store(false, std::sync::atomic::Ordering::Release);
                                if let Some(lease_id) = failure_lease
                                    .filter(|_| direction == ChannelDirection::Outbound && !stop.is_stopped())
                                {
                                    lease_id.failed(None, error.to_string());
                                    self.events.publish(EngineEvent::LogicalChannelFailed {
                                        peer: failed_peer,
                                        service_name: failed_service,
                                        trust_level,
                                        status: None,
                                        detail: error.to_string(),
                                        lease_id,
                                    });
                                } else if !stop.is_stopped() {
                                    tracing::warn!(
                                        service = %negotiated.service_name,
                                        ?direction,
                                        %error,
                                        "WLAN RPC 代理通道挂载失败"
                                    );
                                }
                            }
                            continue;
                        }
                        crate::session::wlan_rpc::RpcTransportJob::Socket(socket_job) => {
                    if let Err(error) = self.spawn_worker(generation, "interconnect-rpc-negotiate", move || {
                        let alive = negotiated.alive.clone();
                        let mut pending = negotiated.sender;
                        let result = (|| -> Result<()> {
                            let (connection, fallback_key) = socket_job.complete_with_fallback(&job_stop)?;
                            job_stop.check()?;
                            let route = pending.take().unwrap_or_else(|| {
                                let id = peer.short_id.to_string();
                                let service = &negotiated.service_name;
                                if negotiated.direction == ChannelDirection::Inbound
                                    && inner.registry.channel_kind(service) == Some(ServiceChannelKind::Stream)
                                {
                                    sessions.routes.register_inbound_stream(&id, service)
                                } else {
                                    sessions.routes.register(&id, service)
                                }
                            });
                            inner.attach_negotiated_connection(
                                connection,
                                peer.clone(),
                                &negotiated.service_name,
                                negotiated.direction,
                                MediumKind::Wlan,
                                AuthenticatedTrust::SameAccount,
                                Some(account),
                                route,
                                Some(negotiated.alive),
                                fallback_key,
                            )
                        })();
                        if let Err(error) = result {
                            alive.store(false, std::sync::atomic::Ordering::Release);
                            if let Some(lease_id) = worker_lease.filter(|_| direction == ChannelDirection::Outbound && !job_stop.is_stopped()) {
                                lease_id.failed(None, error.to_string());
                                inner.events.publish(EngineEvent::LogicalChannelFailed { peer, service_name: negotiated.service_name.clone(), trust_level, status: None, detail: error.to_string(), lease_id });
                            }
                            if !job_stop.is_stopped() {
                                tracing::warn!(
                                    service = %negotiated.service_name,
                                    ?direction,
                                    %error,
                                    "WLAN RPC 数据通道协商失败"
                                );
                            }
                        }
                    }) {
                        failure_alive.store(false, std::sync::atomic::Ordering::Release);
                        if let Some(lease_id) = failure_lease.filter(|_| direction == ChannelDirection::Outbound && !stop.is_stopped()) {
                            lease_id.failed(None, error.to_string());
                            self.events.publish(EngineEvent::LogicalChannelFailed { peer: failed_peer, service_name: failed_service, trust_level, status: None, detail: error.to_string(), lease_id });
                        }
                    }
                        }
                    }
                }
                if connection.has_pending_messages() {
                    continue;
                }
                let now = Instant::now();
                let mut deadline = router.next_deadline(now);
                let mut cap = Duration::from_millis(500);
                if message_center_root && !ready_reported {
                    deadline = deadline.min(ready_deadline);
                    cap = cap.min(Duration::from_millis(10));
                }
                let max_wait = deadline.saturating_duration_since(now).min(cap);
                let wait = connection.transport().next_idle_wait(max_wait);
                connection
                    .transport()
                    .wait_readable_or_wake(&wake, seen_wake, wait);
            }
            if message_center_root && stop.is_stopped() {
                if let Ok(published) = wlan.auth.published.lock() {
                    let local_info = published.1.clone();
                    drop(published);
                    if let Err(error) = router.notify_shutdown_offline(&mut connection, &local_info) {
                        tracing::debug!(%error, "关闭 WLAN MessageCenter 时发送下线通知未完成");
                    }
                }
            }
            Ok(())
        })();
        drop(router);
        drop(registration);
        if ready_reported {
            self.events.message_center_closed(generation, &peer, MediumKind::Wlan);
        }
        if let Some(task) = task { task.finish(&result); }
        if sessions.peer_identity(peer.short_id).is_none() {
            self.events.publish(EngineEvent::PeerDisconnected { peer });
        }
        result
    }
}

/// 供已认证 WLAN 升级而来的 Wi-Fi Direct 会话同步服务注册表内的 Stream/RPC 处理器。
struct EngineP2pServices {
    registry: Arc<ServiceRegistry>,
    sessions: SessionHandle,
    stop: StopToken,
    account: String,
}

impl P2pServices for EngineP2pServices {
    fn accepts(&self, service: &str) -> bool {
        self.sessions.is_active()
            && self
                .registry
                .admitted_spec(service, AuthenticatedTrust::SameAccount, MediumKind::WifiP2p)
                .is_ok()
    }

    fn serve_socket(&self, mut socket: P2pSocket) -> Result<()> {
        ensure!(self.sessions.is_active(), "WLAN P2P 升级所属运行代次已结束");
        let peer = socket
            .peer
            .ok_or_else(|| anyhow::anyhow!("WLAN P2P 数据通道缺少已认证对端"))?;
        self.stop.check()?;
        let routes = &self.sessions.routes;
        let id = peer.short_id.to_string();
        let route = if self.registry.channel_kind(&socket.service_name) == Some(ServiceChannelKind::Stream) {
            routes.register_inbound_stream(&id, &socket.service_name)
        } else {
            routes.register(&id, &socket.service_name)
        };
        let ctx = ChannelContext {
            peer,
            service_name: socket.service_name.clone(),
            channel_id: socket.connection.server_channel_id,
            medium: MediumKind::WifiP2p,
            direction: ChannelDirection::Inbound,
            trust: AuthenticatedTrust::SameAccount,
            sender: route.sender(),
        };
        match self.registry.channel_kind(&socket.service_name) {
            Some(ServiceChannelKind::Stream) => self
                .registry
                .serve_authenticated_stream_for_account(
                    ctx,
                    &mut socket.connection,
                    &self.stop,
                    socket.route_alive,
                    Some(self.account.as_str()),
                ),
            Some(ServiceChannelKind::Rpc) => {
                let mut rpc = self.registry.attach_authenticated_rpc(ctx)?;
                let mut worker_poll = rpc.worker_poll();
                let outcome = run_rpc_channel_with_poll(
                    &mut socket.connection.session,
                    &socket.connection.transport_key,
                    None,
                    socket.connection.max_fragment_plaintext_len,
                    &route,
                    rpc.idle_timeout(),
                    false,
                    || {
                        !self.stop.is_stopped()
                            && rpc.is_open()
                            && socket.route_alive.load(Ordering::Acquire)
                    },
                    |payload| rpc.on_message(payload),
                    |payload, submitted| rpc.on_send_result(payload, submitted),
                    || worker_poll.as_mut().map_or_else(|| Ok(Vec::new()), |poll| poll()),
                );
                let reason = if self.stop.is_stopped() {
                    CloseReason::GenerationStopped
                } else if outcome.is_err() {
                    CloseReason::TransportError
                } else {
                    CloseReason::LocalClosed
                };
                rpc.close(reason);
                outcome
            }
            None => anyhow::bail!("WLAN P2P 数据通道目标服务未注册: {}", socket.service_name),
        }
    }

    fn renew_on_keepalive(&self, _primary: &str) -> bool {
        false
    }

    fn shared_link_active(
        &self,
        _peer: Option<&crate::domain::peer::PeerIdentity>,
        _endpoint: SocketAddr,
    ) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use crate::{
        domain::service::BusinessServiceInfo,
        identity::{
            account::ServiceToken,
            bootstrap::BootstrapPaths,
            cert_enrol::{local_test_identity::TestAuthority, DeviceIdentity},
            profile::{account_hash_for_uid, HardwareDescriptor},
        },
        sdk::{
            config::EngineConfig,
            host_adapter::{
                AccountIdentity, HostAdapter, LocalCapabilities, LocalDeviceDescriptor,
                LocalInterfaceInfo, LocalNetworkIdentity,
            },
            identity_provider::IdentityProvider,
            DriverSet, InterconnectEngine,
        },
    };

    struct MutableNetworkHost {
        snapshot: Mutex<HostSnapshot>,
        network: Mutex<(String, String, String, String)>,
    }

    impl HostAdapter for MutableNetworkHost {
        fn snapshot(&self) -> HostSnapshot {
            self.snapshot.lock().unwrap().clone()
        }

        fn hardware_descriptor(&self) -> HardwareDescriptor {
            ["fixture", "fixture", "fixture", "fixture"]
                .map(String::from)
                .into()
        }

        fn local_interfaces(&self) -> Vec<LocalInterfaceInfo> {
            Vec::new()
        }

        fn local_network_identity(&self) -> LocalNetworkIdentity {
            let (bluetooth_mac, wifi_mac, ip, ssid) = self.network.lock().unwrap().clone();
            LocalNetworkIdentity {
                bluetooth_mac,
                wifi_mac,
                ip,
                ssid,
            }
        }
    }

    struct FixtureIdentityProvider(DeviceIdentity);

    impl IdentityProvider for FixtureIdentityProvider {
        fn enrolled_identity(&self, account: &AccountIdentity) -> Result<DeviceIdentity> {
            ensure!(account.user_id == self.0.uid, "测试账号不匹配");
            Ok(self.0.clone())
        }

        fn enrollment_credential(&self, _: &AccountIdentity) -> Result<ServiceToken> {
            anyhow::bail!("本地证书测试不访问云服务")
        }
    }

    #[test]
    fn refresh_periodic_publishes_updated_network_and_service_fields_when_name_is_unchanged() {
        let authority = TestAuthority::new();
        let (profile, identity) = authority.identity("10001");
        let root = std::env::temp_dir().join(format!(
            "sdk-wlan-periodic-refresh-{}",
            uuid::Uuid::new_v4()
        ));
        profile
            .save(&BootstrapPaths::for_data_dir(&root).profile)
            .unwrap();

        let initial_snapshot = HostSnapshot {
            revision: 1,
            identity_revision: 1,
            local_device: LocalDeviceDescriptor {
                device_id: profile.did().into(),
                device_name: "测试主机".into(),
                device_type: identity.device_type,
                local_ble_short_id: ShortDeviceId::from_hex(&profile.device_id_short_hex()).unwrap(),
                model_name: "测试机型".into(),
                capabilities: LocalCapabilities {
                    business_services: Vec::new(),
                    mdns_extensions: Vec::new(),
                },
            },
            account: Some(AccountIdentity {
                user_id: identity.uid.clone(),
                account_hash: account_hash_for_uid(&identity.uid),
            }),
        };

        let host = Arc::new(MutableNetworkHost {
            snapshot: Mutex::new(initial_snapshot.clone()),
            network: Mutex::new((String::new(), String::new(), String::new(), String::new())),
        });
        let mut config = EngineConfig::new(root.clone());
        config.network.discovery_enabled = false;
        config.network.bind_port = 0;

        let engine = InterconnectEngine::new(
            config,
            host.clone(),
            Arc::new(FixtureIdentityProvider(identity)),
            DriverSet::default(),
        )
        .unwrap();
        let stop = StopToken::default();
        let auth = AuthenticatedGeneration::prepare(&engine.inner, &initial_snapshot, &stop)
            .unwrap()
            .expect("认证代次应成功准备");
        let (wlan, _listener) =
            WlanGeneration::prepare(&engine.inner, &initial_snapshot, &stop, Some(auth))
                .unwrap()
                .expect("WLAN 代次应成功准备");

        {
            let published = wlan.auth.published.lock().unwrap();
            assert!(published.1.ip.is_empty());
            assert!(published.1.ssid.is_empty());
            assert!(published.1.wifi_mac.is_empty());
            assert!(published.1.br_mac.is_empty());
            assert!(published.1.business_services.is_empty());
        }

        // 模拟代次启动后网卡属性与业务服务列表更新，同时设备名称保持不变。
        *host.network.lock().unwrap() = (
            "02:00:00:00:00:01".into(),
            "02:00:00:00:00:02".into(),
            "192.0.2.10".into(),
            "FixtureSSID".into(),
        );
        let mut updated_snapshot = initial_snapshot.clone();
        updated_snapshot.revision = 2;
        updated_snapshot
            .local_device
            .capabilities
            .business_services
            .push(BusinessServiceInfo {
                service_name: "fixture.pkg:cast".into(),
                package_name: "fixture.pkg".into(),
                service_data: Vec::new(),
                flag: 1,
                customized_app_name: String::new(),
            });
        *host.snapshot.lock().unwrap() = updated_snapshot.clone();
        *engine.inner.host_snapshot.lock().unwrap() = updated_snapshot;

        wlan.refresh_periodic(&engine.inner, &stop).unwrap();

        let published = wlan.auth.published.lock().unwrap();
        assert_eq!(published.1.device_name, "测试主机");
        assert_eq!(published.1.br_mac, "02:00:00:00:00:01");
        assert_eq!(published.1.wifi_mac, "02:00:00:00:00:02");
        assert_eq!(published.1.ip, "192.0.2.10");
        assert_eq!(published.1.ssid, "FixtureSSID");
        assert_eq!(published.1.business_services.len(), 1);
        assert_eq!(
            published.1.business_services[0].service_name,
            "fixture.pkg:cast"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wlan_wait_wake_responds_fast_to_stop_token_and_outbound_registration_events() {
        use crate::netbus::peer::PeerIdentity;
        use crate::netbus::session_registry::RoutePolicy;

        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let mut client = XiaomiKcpSession::connect(endpoint).unwrap();
        client.send_message(b"wake-bootstrap").unwrap();
        let mut server = listener.accept(Duration::from_secs(1)).unwrap();
        assert_eq!(server.receive_message(Duration::from_secs(1)).unwrap(), b"wake-bootstrap");
        client.wait_send_drained(Duration::from_secs(1)).unwrap();

        let stop = StopToken::default();
        let sessions = SessionHandle::new(Arc::new(RoutePolicy::new(&[], &["fixture-rpc"])));
        let peer = PeerIdentity::from_authenticated(Some("A1B2C3D4"), "fixture-did", None).unwrap();
        let registration = sessions.register(&peer).unwrap();

        let wake = Arc::new(KcpWaitWake::new().unwrap());
        let _stop_wake_guard = {
            let stop_wake = Arc::clone(&wake);
            stop.register_wake(Arc::new(move || stop_wake.notify()))
        };
        {
            let reg_wake = Arc::clone(&wake);
            registration.set_waker(Arc::new(move || reg_wake.notify()));
        }

        // 1. 出站 topic 入队应在远小于 500ms 超时的时间内唤醒等待。
        let seen = wake.snapshot();
        let sessions_for_topic = sessions.clone();
        let peer_id = peer.short_id;
        let topic_sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            sessions_for_topic
                .enqueue_topic(
                    peer_id,
                    crate::domain::topic::TopicEnvelope {
                        key: crate::domain::topic::TopicKey::Static(7),
                        sequence: 1,
                        base_data: vec![1],
                        extend_data: vec![2],
                    },
                )
                .unwrap();
            triggered_at
        });
        let started = Instant::now();
        client.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let topic_elapsed = woken_at.saturating_duration_since(started);
        let triggered_at = topic_sender.join().unwrap();
        let topic_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            topic_wake_latency < Duration::from_millis(150)
                && topic_elapsed < Duration::from_millis(250),
            "出站 topic 唤醒耗时过长: wake={topic_wake_latency:?}, total={topic_elapsed:?}"
        );
        assert_eq!(registration.claim_topics().len(), 1);

        // 2. 出站 channel open 应在远小于 500ms 超时的时间内唤醒等待。
        let seen = wake.snapshot();
        let sessions_for_open = sessions.clone();
        let open_sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            let _ = sessions_for_open
                .open_channel(peer_id, "fixture-rpc", None, None)
                .unwrap();
            triggered_at
        });
        let started = Instant::now();
        client.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let open_elapsed = woken_at.saturating_duration_since(started);
        let triggered_at = open_sender.join().unwrap();
        let open_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            open_wake_latency < Duration::from_millis(150)
                && open_elapsed < Duration::from_millis(250),
            "出站 channel open 唤醒耗时过长: wake={open_wake_latency:?}, total={open_elapsed:?}"
        );
        assert_eq!(registration.take_open_requests().len(), 1);

        // 3. StopToken 停止应在远小于 500ms 超时的时间内唤醒等待。
        let seen = wake.snapshot();
        let stop_bg = stop.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            let triggered_at = Instant::now();
            stop_bg.signal_stop();
            triggered_at
        });
        let started = Instant::now();
        client.wait_readable_or_wake(&wake, seen, Duration::from_millis(500));
        let woken_at = Instant::now();
        let stop_elapsed = woken_at.saturating_duration_since(started);
        let triggered_at = stopper.join().unwrap();
        let stop_wake_latency = woken_at.saturating_duration_since(triggered_at);
        assert!(
            stop_wake_latency < Duration::from_millis(150)
                && stop_elapsed < Duration::from_millis(250),
            "StopToken 停止唤醒耗时过长: wake={stop_wake_latency:?}, total={stop_elapsed:?}"
        );
    }
}
