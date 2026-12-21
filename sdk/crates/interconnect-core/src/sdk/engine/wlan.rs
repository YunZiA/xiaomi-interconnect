//! WLAN 运行代次的认证上下文、真实监听器与发现广告。

use super::{EngineInner, EngineState, HostSnapshot};
use crate::netbus::peer::ShortDeviceId;
use crate::sdk::{AuthenticatedTrust, ChannelDirection, EngineEvent, MediumKind};
use crate::{
    discovery::mdns::{bounded_advertisement_name, ContinuityAdvertiser, LyraAdvertisementConfig},
    driver_api::StopToken,
    identity::{
        bootstrap::BootstrapPaths, cert_enrol::DeviceIdentity, profile::LinuxDeviceProfile,
    },
    session::{
        identity::{build_local_trusted_device_info, current_device_info_state_version, IdentityStores},
        protocol::current_lyra_state_version,
        wlan_auth::{accept_authenticated_for_services, connect_authenticated_for_peer, AuthenticatedWlan},
        wlan_rpc::WlanRpcSession,
    },
    wire::{
        kcp::{XiaomiKcpListener, XiaomiKcpSession},
        sync_frame::TrustedDeviceInfoFrame,
    },
};
use anyhow::{ensure, Context, Result};
use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::{Arc, Mutex, atomic::{AtomicU8, Ordering}},
    time::{Duration, Instant},
};

pub(super) struct WlanGeneration {
    pub(super) endpoint: SocketAddr,
    pub(super) identity: DeviceIdentity,
    pub(super) profile: LinuxDeviceProfile,
    adv_key: [u8; 32],
    pub(super) published: Mutex<(String, TrustedDeviceInfoFrame)>,
    pub(super) stores: Mutex<IdentityStores>,
    advertiser: Mutex<Option<ContinuityAdvertiser>>,
    advertising_index: AtomicU8,
}

impl WlanGeneration {
    pub(super) fn prepare(
        inner: &EngineInner,
        snapshot: &HostSnapshot,
        stop: &StopToken,
    ) -> Result<Option<(Arc<Self>, XiaomiKcpListener)>> {
        if !inner.config.network.manage_wlan {
            return Ok(None);
        }
        let Some(account) = snapshot.account.as_ref() else {
            return Ok(None);
        };
        ensure!(
            account.account_hash
                == crate::identity::profile::account_hash_for_uid(&account.user_id),
            "宿主账号哈希与当前账号不一致"
        );
        let Some(identity) = inner.identity.available_enrolled_identity(account)? else {
            return Ok(None);
        };
        ensure!(
            identity.uid == account.user_id,
            "身份供应者返回了其他账号的证书"
        );
        let paths = BootstrapPaths::for_data_dir(&inner.config.data_dir);
        let profile =
            LinuxDeviceProfile::load_or_create(&paths.profile, &inner.host.hardware_descriptor())?;
        ensure!(
            identity.did == profile.device_id_hash_base64(),
            "本机身份与实例数据目录不一致"
        );
        ensure!(
            ShortDeviceId::from_hex(&profile.device_id_short_hex())
                == Some(snapshot.local_device.local_ble_short_id),
            "宿主 BLE 短标识与实例证书身份不一致"
        );
        let stores = IdentityStores::load_for_generation(paths, &identity, stop.clone())?;
        let listener = XiaomiKcpListener::bind(SocketAddr::from((
            [0, 0, 0, 0],
            inner.config.network.bind_port,
        )))?;
        let endpoint = listener.local_addr()?;
        let adv_key = *stores.adv_keys.local_key();
        let local_info = {
            let mut info = build_local_trusted_device_info(
                inner.host.as_ref(),
                snapshot,
                &profile,
                &identity,
                &adv_key,
                &inner.p2p,
            )?;
            info.kcp_port = u32::from(endpoint.port());
            info
        };
        let device_name = local_info.device_name.clone();
        let advertising_index = rand::random::<u8>();
        let advertiser = if inner.config.network.discovery_enabled {
            let mut config = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
                &profile,
                &identity,
                bounded_advertisement_name(&device_name),
                current_lyra_state_version()?,
                endpoint.port(),
                advertising_index,
            )?;
            config.advertise_p2p = inner.p2p.p2p_advertise_medium();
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
        Ok(Some((
            Arc::new(Self {
                endpoint,
                identity,
                profile,
                adv_key,
                published: Mutex::new((device_name, local_info)),
                stores: Mutex::new(stores),
                advertiser: Mutex::new(advertiser),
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
        let paths = BootstrapPaths::for_data_dir(&inner.config.data_dir);
        let mut stores = IdentityStores::load_for_generation(paths, &self.identity, stop.clone())?;
        let device_name = self.published.lock().unwrap().0.clone();
        let result = accept_authenticated_for_services(
            session,
            &self.identity,
            &self.profile,
            &device_name,
            &mut stores,
            &inner.p2p,
            stop,
            Duration::from_secs(20),
            &inner.registry,
        );
        stop.check()?;
        self.stores
            .lock()
            .unwrap()
            .reload_from_disk(&self.identity)?;
        result
    }

    pub(super) fn connect(
        &self,
        inner: &EngineInner,
        stop: &StopToken,
        endpoint: SocketAddr,
        expected: Option<ShortDeviceId>,
    ) -> Result<AuthenticatedWlan> {
        stop.check()?;
        let paths = BootstrapPaths::for_data_dir(&inner.config.data_dir);
        let mut stores = IdentityStores::load_for_generation(paths, &self.identity, stop.clone())?;
        let device_name = self.published.lock().unwrap().0.clone();
        let result = connect_authenticated_for_peer(
            endpoint,
            &self.identity,
            &self.profile,
            &device_name,
            &mut stores,
            &inner.p2p,
            stop,
            expected,
            Duration::from_secs(20),
        );
        stop.check()?;
        self.stores
            .lock()
            .unwrap()
            .reload_from_disk(&self.identity)?;
        result
    }

    pub(super) fn stop(&self) {
        self.advertiser.lock().unwrap().take();
    }

    pub(super) fn refresh(
        &self,
        inner: &EngineInner,
        snapshot: &HostSnapshot,
        stop: &StopToken,
    ) -> Result<()> {
        stop.check()?;
        let mut local_info = build_local_trusted_device_info(
            inner.host.as_ref(),
            snapshot,
            &self.profile,
            &self.identity,
            &self.adv_key,
            &inner.p2p,
        )?;
        local_info.kcp_port = self.endpoint.port().into();
        let device_name = local_info.device_name.clone();
        self.refresh_advertiser(inner, snapshot, &device_name, stop)?;
        stop.check()?;
        *self.published.lock().unwrap() = (device_name, local_info);
        Ok(())
    }

    fn refresh_advertiser(&self, inner: &EngineInner, snapshot: &HostSnapshot, device_name: &str, stop: &StopToken) -> Result<()> {
        if !inner.config.network.discovery_enabled { return Ok(()); }
        stop.check()?;
        let mut config = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
            &self.profile, &self.identity, bounded_advertisement_name(device_name),
            current_lyra_state_version()?, self.endpoint.port(),
            self.advertising_index.fetch_add(1, Ordering::Relaxed).wrapping_add(1),
        )?;
        config.advertise_p2p = inner.p2p.p2p_advertise_medium();
        config.extensions = snapshot.local_device.capabilities.mdns_extensions.clone();
        for specification in inner.registry.specifications() {
            config.extensions.extend(specification.mdns_extensions.into_iter().map(|record| (record.tag, record.payload)));
        }
        let mut advertiser = self.advertiser.lock().unwrap();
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

    /// 与旧桌面监听器相同，每五秒更新在线版本及广播序号，不重建证书或本机 AdvKey。
    fn refresh_periodic(&self, inner: &EngineInner, stop: &StopToken) -> Result<()> {
        stop.check()?;
        let snapshot = inner.host_snapshot.lock().unwrap().clone();
        ensure!(snapshot.account.as_ref().is_some_and(|account| account.user_id == self.identity.uid),
            "WLAN 广播账号已失效");
        let device_name = self.published.lock().unwrap().0.clone();
        self.refresh_advertiser(inner, &snapshot, &device_name, stop)?;
        let version = current_device_info_state_version();
        let mut published = self.published.lock().unwrap();
        published.1.state_version = version;
        published.1.mdns_online_code = version;
        published.1.online_codes.values_mut().for_each(|code| *code = version);
        Ok(())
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
                            let result =
                                wlan.accept(&inner, &worker_stop, session)
                                    .and_then(|connection| {
                                        inner.run_wlan_peer(
                                            generation,
                                            wlan,
                                            worker_stop,
                                            connection,
                                            None,
                                        )
                                    });
                            if let Err(error) = result {
                                tracing::debug!(%error, "WLAN 入站会话结束");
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
    ) -> Result<()> {
        stop.check()?;
        let peer = connection
            .peer_identity()
            .ok_or_else(|| anyhow::anyhow!("认证未提供可路由身份"))?;
        ensure!(
            expected.is_none_or(|id| id == peer.short_id),
            "认证对端与发现身份不匹配"
        );
        ensure!(self.host.allow_peer_connect(&peer), "宿主拒绝对端连接");
        let sessions = {
            let lifecycle = self.lifecycle.lock().unwrap();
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
        let registration = if message_center_root { sessions.register(&peer)? } else { sessions.register_direct_session(&peer)? };
        self.events
            .publish(EngineEvent::PeerAuthenticated { peer: peer.clone() });
        let mut router = WlanRpcSession::new(&connection);
        let mut ready_reported = false;
        let ready_deadline = Instant::now() + Duration::from_secs(20);
        let result = (|| -> Result<()> {
            let mut first_job = if message_center_root {
                None
            } else {
                let request = connection.take_accepted_root_request().context("直接业务根缺少已接受 Request")?;
                router.initialize_direct_root(&mut connection, request, &self.registry)?
            };
            while !stop.is_stopped() && sessions.is_active() {
                ensure!(
                    wlan.stores
                        .lock()
                        .unwrap()
                        .contains_verified_peer(connection.peer()),
                    "已认证 WLAN 对端的可信凭据已失效"
                );
                let local_info = wlan.published.lock().unwrap().1.clone();
                let publications = if message_center_root && router.topic_ready() {
                    registration.take_topics()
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
                        &mut connection, &wlan.identity.uid, &local_info, &self.registry, requests,
                        &self.topics, publications, &stop,
                    )?
                } else {
                    router.poll(&mut connection, &wlan.identity.uid, &local_info, &self.registry, Vec::new(), &stop)?
                };
                if let Some(job) = first_job.take() { jobs.push(job); }
                if !message_center_root && router.direct_root_finished() { break; }
                for update in router.take_networking_updates() {
                    stop.check()?;
                    match update {
                        crate::session::NetworkingUpdate::RemoteAdvKey(key) => {
                            wlan.stores.lock().unwrap().record_authenticated_adv_key(
                                &wlan.identity, connection.peer(), key,
                            )?;
                        }
                        crate::session::NetworkingUpdate::Metadata(metadata) => {
                            self.events.peer_metadata_updated(generation, peer.clone(), MediumKind::Wlan, metadata);
                        }
                    }
                }
                if message_center_root && router.topic_ready() && !ready_reported {
                    stop.check()?;
                    self.events.message_center_ready(generation, peer.clone(), MediumKind::Wlan);
                    ready_reported = true;
                } else if message_center_root && !router.topic_ready() && !ready_reported && Instant::now() >= ready_deadline {
                    anyhow::bail!("WLAN MessageCenter 设备信息与广播密钥交换超时");
                }
                for event in router.take_route_events() {
                    self.events.publish(event);
                }
                for negotiated in jobs {
                    let inner = self.clone();
                    let sessions = sessions.clone();
                    let job_stop = stop.clone();
                    let peer = peer.clone();
                    let account = wlan.identity.uid.clone();
                    let failed_service = negotiated.service_name.clone();
                    let failed_peer = peer.clone();
                    let direction = negotiated.direction;
                    let trust_level = negotiated.trust_level;
                    let failure_alive = negotiated.alive.clone();
                    let failure_lease = negotiated.sender.as_ref().map(|sender| sender.sender().lease_id());
                    let worker_lease = failure_lease.clone();
                    if let Err(error) = self.spawn_worker(generation, "interconnect-rpc-negotiate", move || {
                        let alive = negotiated.alive.clone();
                        let result = (|| -> Result<()> {
                            let (connection, fallback_key) = negotiated.job.complete_with_fallback(&job_stop)?;
                            job_stop.check()?;
                            let route = negotiated.sender.unwrap_or_else(|| {
                                sessions
                                    .routes
                                    .register(&peer.short_id.to_string(), &negotiated.service_name)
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
                                inner.events.publish(EngineEvent::LogicalChannelFailed { peer, service_name: negotiated.service_name, trust_level, status: None, detail: error.to_string(), lease_id });
                            }
                            tracing::debug!(%error, "WLAN RPC 通道协商结束");
                        }
                    }) {
                        failure_alive.store(false, std::sync::atomic::Ordering::Release);
                        if let Some(lease_id) = failure_lease.filter(|_| direction == ChannelDirection::Outbound && !stop.is_stopped()) {
                            self.events.publish(EngineEvent::LogicalChannelFailed { peer: failed_peer, service_name: failed_service, trust_level, status: None, detail: error.to_string(), lease_id });
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })();
        drop(router);
        drop(registration);
        if ready_reported {
            self.events.message_center_closed(generation, &peer, MediumKind::Wlan);
        }
        if sessions.peer_identity(peer.short_id).is_none() {
            self.events.publish(EngineEvent::PeerDisconnected { peer });
        }
        result
    }
}
