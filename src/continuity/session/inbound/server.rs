//! 小米入站服务的 UDP/KCP 监听与多设备会话分发入口。
use super::cli::InboundServiceOptions;
use super::constants::MAX_CONCURRENT_SESSIONS;
use super::identity::build_local_trusted_device_info;
use super::identity::IdentityStores;
use super::physical::error_chain_has_io_kind;
use super::physical::run_inbound_session;
use super::protocol::current_lyra_state_version;
use super::protocol::random_u8;
use crate::continuity::sdk::host_adapter::PublishedDeviceInfo;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::discovery::mdns::ContinuityAdvertiser;
use crate::continuity::discovery::mdns::LyraAdvertisementConfig;
use crate::continuity::discovery::mdns::LYRA_PC_DEVICE_TYPE;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::wire::kcp::XiaomiKcpListener;
use crate::continuity::session::service_events::XiaomiServiceConnectionTracker as ServiceConnectionTracker;
use crate::continuity::session::outbound_manager::spawn_realtime_outbound_manager;
use anyhow::bail;
use anyhow::Context;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

pub(super) struct SessionWorkerGuard {
    pub(super) active_workers: Arc<AtomicUsize>,
}

impl Drop for SessionWorkerGuard {
    fn drop(&mut self) {
        self.active_workers.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn reserve_session_worker(
    active_workers: &Arc<AtomicUsize>,
) -> Option<SessionWorkerGuard> {
    let mut current = active_workers.load(Ordering::Acquire);
    loop {
        if current >= MAX_CONCURRENT_SESSIONS {
            return None;
        }
        match active_workers.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                return Some(SessionWorkerGuard {
                    active_workers: Arc::clone(active_workers),
                });
            }
            Err(observed) => current = observed,
        }
    }
}

/// 在调用线程上通过进程内通道运行入站服务；所属运行时经 `service_bus` 接收事件并通过 `send_service_command` 下发指令。
pub(super) fn run(options: InboundServiceOptions) -> anyhow::Result<()> {
    let service_commands = Some(options.commands.clone());
    let bindings = options.bindings.clone();
    let config = Arc::new(options.config.clone());
    let host = options.host.clone();
    let snapshot = host.snapshot();
    let account = snapshot.account.as_ref().context("宿主未提供账号授权上下文")?;
    let data_dir = config.data_dir.clone();
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let profile = Arc::new(
        LinuxDeviceProfile::load_or_create(&paths.profile, &host.hardware_descriptor())
            .context("load Linux Xiaomi device profile")?,
    );
    let identity = Arc::new(
        options.identity_provider.enrolled_identity(account)
            .context("load enrolled Xiaomi PC identity before inbound probe")?,
    );
    if identity.uid != account.user_id
        || host.snapshot().identity_revision != snapshot.identity_revision
    {
        bail!("启动时宿主身份代次已变更");
    }
    if identity.did != profile.device_id_hash_base64() {
        bail!("local Xiaomi profile and enrolled certificate identity do not match");
    }
    if identity.device_type != u32::from(LYRA_PC_DEVICE_TYPE) {
        bail!("enrolled Xiaomi identity is not a PC identity");
    }
    let stores = IdentityStores::load_for_generation(paths, &identity, options.stop.clone())?;
    let local_adv_key = *stores.adv_keys.local_key();
    let stores = Arc::new(Mutex::new(stores));
    let bind_addr = config.network.bind_port;
    let mut listener =
        XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, bind_addr)))
            .context("bind phone-initiated Xiaomi KCP listener")?;
    let kcp_port = listener.local_addr()?.port();
    let mut local_device_info = build_local_trusted_device_info(
        host.as_ref(), &snapshot, &profile, &identity, &local_adv_key, &bindings.p2p.policy,
    )?;
    local_device_info.kcp_port = u32::from(kcp_port);
    let local_trusted_device_info = Arc::new(Mutex::new(PublishedDeviceInfo::new(
        &snapshot, local_device_info,
    )));
    let connection_tracker = Arc::new(ServiceConnectionTracker::with_events(bindings.events.clone()));
    let mut adv_index = random_u8();
    let mut advertisement = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
        &profile,
        &identity,
        snapshot.local_device.device_name.clone(),
        current_lyra_state_version()?,
        kcp_port,
        adv_index,
    )?;
    advertisement.advertise_p2p = bindings.p2p.policy.p2p_advertise_medium();
    advertisement.extensions = snapshot.local_device.capabilities.mdns_extensions;
    let advertiser_guard = Arc::new(Mutex::new(Some(ContinuityAdvertiser::register(
        &advertisement, host.as_ref(),
    )?)));
    {
        let guard = Arc::clone(&advertiser_guard);
        let profile = Arc::clone(&profile);
        let identity = Arc::clone(&identity);
        let host = Arc::clone(&host);
        let device_info_guard = Arc::clone(&local_trusted_device_info);
        let stop = options.stop.clone();
        let p2p = bindings.p2p.policy.clone();
        thread::spawn(move || loop {
            for _ in 0..10 {
                if stop.is_stopped() {
                    if let Ok(mut current) = guard.lock() {
                        current.take();
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(500));
            }
            if stop.is_stopped() {
                if let Ok(mut current) = guard.lock() {
                    current.take();
                }
                return;
            }
            let snapshot = host.snapshot();
            if snapshot.account.as_ref().is_none_or(|account| account.user_id != identity.uid) {
                stop.request_stop();
                if let Ok(mut current) = guard.lock() {
                    current.take();
                }
                return;
            }
            let device_name = snapshot.local_device.device_name.clone();
            let next_version = match current_lyra_state_version() {
                Ok(version) => version,
                Err(error) => {
                    println!("Lyra 广播刷新失败：{error:#}");
                    continue;
                }
            };
            adv_index = adv_index.wrapping_add(1);
            if let Ok(mut info) = device_info_guard.lock() {
                if stop.is_stopped() {
                    return;
                }
                info.revision = snapshot.revision;
                info.identity_revision = snapshot.identity_revision;
                let info = &mut info.frame;
                info.device_name.clone_from(&device_name);
                info.device_type = snapshot.local_device.device_type as i32;
                info.business_services = snapshot.local_device.capabilities.business_services;
                let ver = u32::from(next_version.unsigned_abs());
                info.state_version = ver;
                info.mdns_online_code = ver;
                for val in info.online_codes.values_mut() {
                    *val = ver;
                }
            }
            let mut next_config = match LyraAdvertisementConfig::from_profile_and_enrolled_identity(
                &profile,
                &identity,
                device_name.clone(),
                next_version,
                kcp_port,
                adv_index,
            ) {
                Ok(config) => config,
                Err(error) => {
                    println!("Lyra 广播刷新失败：{error:#}");
                    continue;
                }
            };
            next_config.advertise_p2p = p2p.p2p_advertise_medium();
            next_config.extensions = snapshot.local_device.capabilities.mdns_extensions;
            if let Ok(mut current) = guard.lock() {
                if let Some(advertiser) = current.as_mut() {
                    if advertiser.update(&next_config, host.as_ref()).is_ok() {
                        continue;
                    }
                }
                current.take();
                if let Ok(next) = ContinuityAdvertiser::register(&next_config, host.as_ref()) {
                    *current = Some(next);
                }
            }
        });
    }

    if let Some(commands) = service_commands.as_ref() {
        spawn_realtime_outbound_manager(
            options.shared_discovery.clone(),
            host.clone(),
            Arc::clone(&config),
            Arc::clone(&profile),
            Arc::clone(&identity),
            local_adv_key,
            Arc::clone(&local_trusted_device_info),
            Arc::clone(commands),
            Arc::clone(&connection_tracker),
            bindings.clone(),
        )?;
    }

    println!("Linux 小米 PC 身份与 Lyra 广播已就绪。");
    bindings.events.emit_xiaomi_service_state("listening");
    println!(
        "正在等待同账号小米设备主动建立 KCP 连接（单次等待最多 {} 秒，最多并发 {} 台）…",
        config.network.accept_timeout.as_secs(),
        MAX_CONCURRENT_SESSIONS,
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    // 已建立的路由在独立工作线程中运行，监听主循环持续接收新连接；
    // 监听器与各已连接套接字共享同一对外通告端口，由内核按对端地址分派数据报，避免单台手机独占所有设备的同步通道。
    let active_workers = Arc::new(AtomicUsize::new(0));
    let mut accepted = 0usize;
    loop {
        if options.stop.is_stopped() {
            break;
        }
        let session = match listener.accept_next(config.network.accept_timeout) {
            Ok(session) => session,
            Err(error) if error_chain_has_io_kind(&error, std::io::ErrorKind::TimedOut) => continue,
            Err(error) => {
                println!("小米入站 KCP 监听错误：{error}");
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        accepted = accepted.saturating_add(1);
        let Some(worker_guard) = reserve_session_worker(&active_workers) else {
            println!(
                "小米入站会话已达到安全并发上限 {}，忽略第 {accepted} 个候选连接。",
                MAX_CONCURRENT_SESSIONS,
            );
            continue;
        };

        println!(
            "已收到小米设备的 KCP 入站连接（第 {accepted} 个），正在并发验证物理设备信息同步。"
        );
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let identity = Arc::clone(&identity);
        let profile = Arc::clone(&profile);
        let stores = Arc::clone(&stores);
        let local_device_info = Arc::clone(&local_trusted_device_info);
        let service_commands = service_commands.clone();
        let connection_tracker = Arc::clone(&connection_tracker);
        let bindings = bindings.clone();
        let spawn = thread::Builder::new()
            .name(format!("xiaomi-inbound-{accepted}"))
            .spawn(move || {
                run_inbound_session(
                    session,
                    accepted,
                    identity,
                    profile,
                    stores,
                    local_device_info,
                    service_commands,
                    connection_tracker,
                    bindings,
                    worker_guard,
                );
            });
        if let Err(error) = spawn {
            println!("无法启动第 {accepted} 个小米会话工作线程：{error}");
        }
    }
    if let Ok(mut current) = advertiser_guard.lock() {
        current.take();
    }
    bindings.events.emit_xiaomi_service_state("stopped");
    Ok(())
}
