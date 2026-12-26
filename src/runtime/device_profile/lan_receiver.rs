//! 同账号的局域网接收端独占 SDK 实例与认证库，只共享互传业务的确认、进度和文件保存。
//! 启停遵守宿主生命周期锁，接收端故障不得停止主身份或将入站请求转交主身份切网。

use super::{BootstrapPaths, DeviceMode, HostAdapter, Runtime};
use crate::application_events::Domain;
use crate::host::{device_profile::LanReceiverState, lock_policy::lock_required};
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    host_adapter::AccountIdentity, DriverSet, EngineConfig, InterconnectEngine, P2pPreference,
    RoutePolicy, ServiceRegistry, ShortDeviceId,
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc, Mutex},
};

mod host;

pub(super) const DEVICE_TYPE: u32 = 21;

pub(super) fn root(data_dir: &Path, uid: &str) -> PathBuf {
    data_dir.join("identities").join("other_pc").join(hex::encode(Sha256::digest(uid.as_bytes())))
}

fn enabled(root: &Path) -> bool {
    let mut value = Vec::new();
    std::fs::File::open(root.join("enabled"))
        .and_then(|file| file.take(2).read_to_end(&mut value))
        .is_ok_and(|_| value == b"1")
}

struct Running {
    root: PathBuf,
    name: String,
    engine: Arc<InterconnectEngine>,
}

#[derive(Default)]
struct Slot {
    // 下线后仍可能收到缓存的发现记录，主身份不能把它当作远端电脑。
    local_id: Option<ShortDeviceId>,
    running: Option<Running>,
}

#[derive(Default)]
pub(in crate::runtime) struct LanReceiver(Mutex<Slot>);

impl LanReceiver {
    pub(in crate::runtime) fn is_local(&self, id: &str) -> bool {
        let Some(id) = ShortDeviceId::from_hex(id) else { return false };
        self.0.lock().is_ok_and(|slot| slot.local_id == Some(id))
    }

    pub(in crate::runtime) fn engine(&self) -> Option<Arc<InterconnectEngine>> {
        self.0.lock().ok()?.running.as_ref().map(|live| live.engine.clone())
    }
}

impl Runtime {
    pub(super) fn lan_receiver_state(&self, account: Option<&AccountIdentity>) -> LanReceiverState {
        use LanReceiverState::*;
        let Some(account) = account else { return SignedOut };
        let dir = root(&self.config.data_dir, &account.user_id);
        if enabled(&dir) {
            if self.lan_receiver.engine().is_some_and(|engine| {
                engine.config().data_dir == dir && engine.stop_token().is_some_and(|stop| !stop.is_stopped())
            }) {
                return Listening;
            }
            return if self.receiver_requested() { Failed } else { Waiting };
        }
        let paths = BootstrapPaths::for_data_dir(&dir);
        if paths.profile.is_file() && paths.identity.is_file() {
            Disabled
        } else if !paths.profile.exists() && !paths.identity.exists() {
            Missing
        } else {
            Invalid
        }
    }

    fn receiver_requested(&self) -> bool {
        !self.is_closed() && self.device_mode() == DeviceMode::XiaomiPc
            && self.sdk_host.identity_enrolled() && self.cross_device_flow_enabled()
            && self.transport.service_requested.load(Ordering::Acquire)
            && self.engine.stop_token().is_some_and(|stop| !stop.is_stopped())
    }

    /// 仅加载签发过的档案。旧窗口不能在账号切换后替新账号修改接收设置。
    pub(crate) fn set_lan_receiver(&self, generation: u64, enable: bool) -> Result<()> {
        let _account = lock_required(&self.account.credential_update, "账号更新事务")?;
        self.set_lan_receiver_locked(generation, enable)
    }

    pub(super) fn set_lan_receiver_locked(&self, generation: u64, enable: bool) -> Result<()> {
        let _lifecycle = lock_required(&self.transport.lifecycle, "互联服务生命周期")?;
        ensure!(!self.is_closed() && generation == self.account_session_generation()
            && self.device_mode() == DeviceMode::XiaomiPc, "账号或身份已变化");
        let account = self.sdk_host.snapshot().account.context("请先登录")?;
        let dir = root(&self.config.data_dir, &account.user_id);
        let prepared = if enable {
            ensure!(self.sdk_host.identity_enrolled(), "小米电脑身份未就绪");
            Some(host::ReceiverHost::load(self, &dir, &account)?)
        } else {
            None
        };
        crate::host::atomic_file::write(&dir.join("enabled"), if enable { b"1" } else { b"0" })?;
        let result = self.reconcile_lan_receiver(prepared);
        self.changes.notify(Domain::Settings);
        result
    }

    pub(in crate::runtime) fn stop_lan_receiver(&self) {
        let previous = self.lan_receiver.0.lock().unwrap_or_else(|e| e.into_inner()).running.take();
        if let Some(live) = previous {
            live.engine.request_stop();
            if let Err(error) = live.engine.stop() {
                tracing::warn!(code = error.code().as_str(), "局域网接收端尚未完全停止");
            }
            self.changes.notify(Domain::Settings);
        }
    }

    /// 主引擎启停与设备改名时调用。失败只影响副身份，后续重启仍可恢复。
    pub(in crate::runtime) fn refresh_lan_receiver(&self) {
        if self.reconcile_lan_receiver(None).is_err() {
            tracing::warn!("独立局域网接收端启动失败，请检查档案与监听状态");
        }
        self.changes.notify(Domain::Settings);
    }

    fn reconcile_lan_receiver(&self, prepared: Option<host::ReceiverHost>) -> Result<()> {
        let Some(account) = self.sdk_host.snapshot().account.filter(|_| self.receiver_requested()) else {
            self.stop_lan_receiver();
            return Ok(());
        };
        let dir = root(&self.config.data_dir, &account.user_id);
        if !enabled(&dir) {
            self.stop_lan_receiver();
            return Ok(());
        }
        let name = self.device_name();
        if lock_required(&self.lan_receiver.0, "局域网接收端")?.running.as_ref().is_some_and(|live|
            live.root == dir && live.name == name && live.engine.stop_token().is_some_and(|stop| !stop.is_stopped())
        ) {
            return Ok(());
        }
        self.stop_lan_receiver();
        let host = Arc::new(match prepared {
            Some(host) => host,
            None => host::ReceiverHost::load(self, &dir, &account)?,
        });
        let id = host.snapshot().local_device.local_ble_short_id;
        lock_required(&self.lan_receiver.0, "局域网接收端")?.local_id = Some(id);
        let mut config = EngineConfig::new(dir.clone());
        config.network.discovery_enabled = self.engine.config().network.discovery_enabled;
        // 由系统分配独立端口，SDK 把实际端口同步到 mDNS 和可信设备信息。
        config.network.bind_port = 0;
        config.network.p2p_preference = P2pPreference::Never;
        let registry = Arc::new(ServiceRegistry::default());
        crate::services::file_transfer::channel_adapter::register_lan_receiver(&registry, self.file_transfer.clone())?;
        let engine = Arc::new(InterconnectEngine::with_registry(
            config, host.clone(), host, DriverSet::default(), registry, Arc::new(RoutePolicy::default()),
        )?);
        engine.start()?;
        let mut slot = lock_required(&self.lan_receiver.0, "局域网接收端")?;
        if !self.receiver_requested() || self.sdk_host.snapshot().account.as_ref() != Some(&account)
            || engine.snapshot().wlan_endpoint.is_none()
        {
            drop(slot);
            engine.stop()?;
            anyhow::bail!("局域网接收端已失效或未能监听");
        }
        slot.running = Some(Running { root: dir, name, engine });
        tracing::info!("独立局域网接收端已启动");
        Ok(())
    }
}
