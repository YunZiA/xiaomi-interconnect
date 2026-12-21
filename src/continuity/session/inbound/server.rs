//! server responsibilities of the Xiaomi inbound service.
use super::cli::InboundServiceOptions;
use super::constants::MAX_CONCURRENT_SESSIONS;
use super::identity::build_local_trusted_device_info;
use super::identity::IdentityStores;
use super::physical::error_chain_has_io_kind;
use super::physical::run_inbound_session;
use super::protocol::current_lyra_state_version;
use super::protocol::random_u8;
use crate::host::config::AppConfig;
use crate::continuity::identity::bootstrap::load_enrolled_identity;
use crate::continuity::identity::bootstrap::BootstrapPaths;
use crate::continuity::discovery::mdns::ContinuityAdvertiser;
use crate::continuity::discovery::mdns::LyraAdvertisementConfig;
use crate::continuity::discovery::mdns::LYRA_PC_DEVICE_TYPE;
use crate::continuity::identity::profile::LinuxDeviceProfile;
use crate::continuity::identity::profile::LinuxHardwareDescriptor;
use crate::continuity::wire::kcp::XiaomiKcpListener;
use crate::runtime::service_bus::emit_xiaomi_service_state as emit_service_state;
use crate::runtime::service_bus::start_xiaomi_service_command_reader as start_service_command_reader;
use crate::runtime::service_bus::XiaomiServiceConnectionTracker as ServiceConnectionTracker;
use crate::continuity::channel_rpc::OutboundClipboardHistory;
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

/// Runs the inbound service on the calling thread using in-process channels.
/// The owning runtime publishes events through `service_bus` and pushes commands
/// through `send_service_command`; there is no child process and no stdio.
pub(super) fn run(options: InboundServiceOptions) -> anyhow::Result<()> {
    let service_commands = start_service_command_reader();
    let data_dir = options.data_dir.clone();
    let app_config = Arc::new(AppConfig::load_or_default(data_dir.clone()));
    let paths = BootstrapPaths::for_data_dir(&data_dir);
    let profile = Arc::new(
        LinuxDeviceProfile::load_or_create(&paths.profile, &LinuxHardwareDescriptor::detect())
            .context("load Linux Xiaomi device profile")?,
    );
    let identity = Arc::new(
        load_enrolled_identity(&data_dir)
            .context("load enrolled Xiaomi PC identity before inbound probe")?,
    );
    if identity.did != profile.device_id_hash_base64() {
        bail!("local Xiaomi profile and enrolled certificate identity do not match");
    }
    if identity.device_type != u32::from(LYRA_PC_DEVICE_TYPE) {
        bail!("enrolled Xiaomi identity is not a PC identity");
    }
    let stores = IdentityStores::load(paths, &identity)?;
    let local_adv_key = *stores.adv_keys.local_key();
    let stores = Arc::new(Mutex::new(stores));
    let local_trusted_device_info = Arc::new(Mutex::new(build_local_trusted_device_info(
        &app_config,
        &profile,
        &identity,
        &local_adv_key,
    )?));
    let connection_tracker = Arc::new(ServiceConnectionTracker::default());
    // In-process the GUI runtime already installed the process-wide plugin
    // host; only a standalone run (tests) needs to create one.
    if crate::runtime::plugins::plugin_host().is_none() {
        let plugin_host = crate::runtime::plugins::PluginHost::new(profile.device_id_short_hex());
        crate::runtime::plugins::install_plugin_host(plugin_host);
    }
    let outbound_clipboards = OutboundClipboardHistory::new();

    let bind_addr = options.bind_port;
    let mut listener =
        XiaomiKcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, bind_addr)))
            .context("bind phone-initiated Xiaomi KCP listener")?;
    let kcp_port = listener.local_addr()?.port();
    let mut adv_index = random_u8();
    let advertisement = LyraAdvertisementConfig::from_profile_and_enrolled_identity(
        &profile,
        &identity,
        app_config.device_name.clone(),
        current_lyra_state_version()?,
        kcp_port,
        adv_index,
    )?;
    let advertiser_guard = Arc::new(Mutex::new(Some(ContinuityAdvertiser::register(
        &advertisement,
    )?)));
    {
        let guard = Arc::clone(&advertiser_guard);
        let profile = Arc::clone(&profile);
        let identity = Arc::clone(&identity);
        let app_config = Arc::clone(&app_config);
        let device_info_guard = Arc::clone(&local_trusted_device_info);
        thread::spawn(move || loop {
            for _ in 0..10 {
                if crate::runtime::service_bus::service_stop_requested() {
                    if let Ok(mut current) = guard.lock() {
                        current.take();
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(500));
            }
            if crate::runtime::service_bus::service_stop_requested() {
                if let Ok(mut current) = guard.lock() {
                    current.take();
                }
                return;
            }
            let device_name = app_config.current_device_name();
            let device_type = app_config.current_trusted_device_type();
            let business_services =
                crate::continuity::wire::sync_frame::linux_pc_business_services_for(
                    app_config.current_notification_relay_enabled(),
                    app_config.current_mirror_relay_enabled(),
                );
            if let Ok(mut info) = device_info_guard.lock() {
                info.device_name.clone_from(&device_name);
                info.device_type = device_type;
                info.business_services = business_services;
            }
            let next_version = match current_lyra_state_version() {
                Ok(version) => version,
                Err(error) => {
                    println!("Lyra 广播刷新失败：{error:#}");
                    continue;
                }
            };
            adv_index = adv_index.wrapping_add(1);
            if let Ok(mut info) = device_info_guard.lock() {
                let ver = u32::from(next_version.unsigned_abs());
                info.state_version = ver;
                info.mdns_online_code = ver;
                for val in info.online_codes.values_mut() {
                    *val = ver;
                }
            }
            let next_config = match LyraAdvertisementConfig::from_profile_and_enrolled_identity(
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
            if let Ok(mut current) = guard.lock() {
                if let Some(advertiser) = current.as_mut() {
                    if advertiser.update(&next_config).is_ok() {
                        continue;
                    }
                }
                current.take();
                if let Ok(next) = ContinuityAdvertiser::register(&next_config) {
                    *current = Some(next);
                }
            }
        });
    }

    if let Some(commands) = service_commands.as_ref() {
        spawn_realtime_outbound_manager(
            Arc::clone(&app_config),
            Arc::clone(&profile),
            Arc::clone(&identity),
            local_adv_key,
            Arc::clone(&local_trusted_device_info),
            Arc::clone(commands),
            Arc::clone(&connection_tracker),
            outbound_clipboards.clone(),
        )?;
    }

    println!("Linux 小米 PC 身份与 Lyra 广播已就绪。");
    emit_service_state("listening");
    println!(
        "正在等待同账号小米设备主动建立 KCP 连接（单次等待最多 {} 秒，最多并发 {} 台）…",
        options.accept_timeout.as_secs(),
        MAX_CONCURRENT_SESSIONS,
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    // Keep accepting while established routes run in independent workers. The
    // listener and each connected socket share the advertised local port; the
    // kernel dispatches datagrams by peer address, so one phone can no longer
    // monopolize Xiaomi clipboard sync for every other device.
    let active_workers = Arc::new(AtomicUsize::new(0));
    let mut accepted = 0usize;
    loop {
        if crate::runtime::service_bus::service_stop_requested() {
            break;
        }
        let session = match listener.accept_next(options.accept_timeout) {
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
        let app_config = Arc::clone(&app_config);
        let identity = Arc::clone(&identity);
        let profile = Arc::clone(&profile);
        let stores = Arc::clone(&stores);
        let local_device_info = Arc::clone(&local_trusted_device_info);
        let service_commands = service_commands.clone();
        let connection_tracker = Arc::clone(&connection_tracker);
        let outbound_clipboards = outbound_clipboards.clone();
        let spawn = thread::Builder::new()
            .name(format!("xiaomi-inbound-{accepted}"))
            .spawn(move || {
                run_inbound_session(
                    session,
                    accepted,
                    app_config,
                    identity,
                    profile,
                    stores,
                    local_device_info,
                    service_commands,
                    connection_tracker,
                    outbound_clipboards,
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
    emit_service_state("stopped");
    Ok(())
}
