//! 局域网接收端与类型 21 主身份分时独占同一认证库，使用独立 SDK 实例和共享的互传业务。
//! 启停遵守宿主生命周期锁，接收端故障不得停止主身份或将入站请求转交主身份切网。

use super::{BootstrapPaths, DeviceMode, HostAdapter, Runtime};
use crate::application_events::Domain;
use crate::host::{device_profile::LanReceiverState, lock_policy::CriticalMutex};
use anyhow::{ensure, Context, Result};
use interconnect_core::sdk::{
    host_adapter::AccountIdentity, DriverSet, EngineConfig, InterconnectEngine, P2pPreference,
    RoutePolicy, ServiceRegistry, ShortDeviceId,
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

mod host;

pub(super) const DEVICE_TYPE: u32 = DeviceMode::OtherPc.device_type();

pub(super) fn root(data_dir: &Path, uid: &str) -> PathBuf {
    data_dir.join("identities").join("other_pc").join(hex::encode(Sha256::digest(uid.as_bytes())))
}

fn enabled(root: &Path) -> bool {
    let mut value = Vec::new();
    std::fs::File::open(root.join("enabled"))
        .and_then(|file| file.take(2).read_to_end(&mut value))
        .is_ok_and(|_| value == b"1")
}

enum Receiver {
    Listening { name: String, engine: Arc<InterconnectEngine> },
    /// 已撤销准入，但旧代次仍可能占用监听端口或正在提交认证库。
    Stopping(Arc<InterconnectEngine>),
}

#[derive(Default)]
struct Slot {
    // 下线后仍可能收到缓存的发现记录，主身份不能把它当作远端电脑。
    local_id: Option<ShortDeviceId>,
    receiver: Option<Receiver>,
}

impl Slot {
    fn listening(&self) -> Option<(&str, &Arc<InterconnectEngine>)> {
        let Receiver::Listening { name, engine } = self.receiver.as_ref()? else { return None };
        engine.stop_token().is_some_and(|stop| !stop.is_stopped()).then_some((name, engine))
    }
}

pub(in crate::runtime) struct LanReceiver(CriticalMutex<Slot>);

impl Default for LanReceiver {
    fn default() -> Self {
        Self(CriticalMutex::new(Slot::default(), "局域网接收端"))
    }
}

impl LanReceiver {
    pub(in crate::runtime) fn is_local(&self, id: &str) -> bool {
        let Some(id) = ShortDeviceId::from_hex(id) else { return false };
        self.0.lock().is_ok_and(|slot| slot.local_id == Some(id))
    }

    pub(in crate::runtime) fn engine(&self) -> Option<Arc<InterconnectEngine>> {
        self.0.lock().ok()?.listening().map(|(_, engine)| engine.clone())
    }

    /// 生命周期线程和业务线程都可能请求停止。先撤下可拨号的实例，再在锁外等待同一次清理。
    pub(in crate::runtime) fn stop(&self) -> Result<()> {
        let mut pending = None;
        self.0.teardown(|slot| {
            let engine = match &slot.receiver {
                Some(Receiver::Listening { engine, .. } | Receiver::Stopping(engine)) => engine.clone(),
                None => return,
            };
            slot.receiver = Some(Receiver::Stopping(engine.clone()));
            pending = Some(engine);
        });
        match pending {
            Some(engine) => self.finish_stop(&engine),
            None => Ok(()),
        }
    }

    fn finish_stop(&self, engine: &Arc<InterconnectEngine>) -> Result<()> {
        // 超时保留句柄，下次启动必须先等旧引擎停止。较晚返回的等待者只能移除自己的实例。
        engine.stop().with_context(|| {
            crate::runtime::CommandError::new("lan_receiver_stopping", "局域网接收端仍在停止，请稍后重试")
        })?;
        self.0.teardown(|slot| {
            if matches!(&slot.receiver, Some(Receiver::Stopping(old)) if Arc::ptr_eq(old, engine)) {
                slot.receiver = None;
            }
        });
        Ok(())
    }
}

impl Runtime {
    pub(super) fn lan_receiver_state(&self, account: Option<&AccountIdentity>) -> LanReceiverState {
        use LanReceiverState::*;
        let Some(account) = account else { return SignedOut };
        let dir = root(&self.config.data_dir, &account.user_id);
        if enabled(&dir) {
            if self.lan_receiver.engine().is_some_and(|engine| engine.config().data_dir == dir) {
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
        !self.is_closed() && self.sdk_host.assignment().is_none() && self.device_mode() == DeviceMode::XiaomiPc
            && self.sdk_host.identity_enrolled() && self.cross_device_flow_enabled()
            && self.transport.service_requested.load(Ordering::Acquire)
            && self.engine.stop_token().is_some_and(|stop| !stop.is_stopped())
    }

    /// 仅加载签发过的档案。旧窗口不能在账号切换后替新账号修改接收设置。
    pub(crate) fn set_lan_receiver(&self, generation: u64, enable: bool) -> Result<()> {
        let _account = self.account.credential_update.lock()?;
        self.set_lan_receiver_locked(generation, enable)
    }

    pub(super) fn set_lan_receiver_locked(&self, generation: u64, enable: bool) -> Result<()> {
        let _lifecycle = self.transport.lifecycle.lock()?;
        ensure!(!self.is_closed() && generation == self.account_session_generation()
            && self.sdk_host.assignment().is_none()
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
        if let Err(error) = self.identities.stop_all() {
            tracing::warn!(%error, "副身份尚未完全停止");
        }
        if let Err(error) = self.lan_receiver.stop() {
            tracing::warn!(%error, "局域网接收端尚未完全停止");
        }
        self.changes.notify(Domain::Settings);
    }

    /// 主引擎启停与设备改名时调用。失败只影响副身份，后续重启仍可恢复。
    pub(in crate::runtime) fn refresh_lan_receiver(&self) {
        if self.reconcile_lan_receiver(None).is_err() {
            tracing::warn!("局域网接收端状态更新失败，请检查档案与监听状态");
        }
        self.changes.notify(Domain::Settings);
    }

    fn reconcile_lan_receiver(&self, prepared: Option<host::ReceiverHost>) -> Result<()> {
        let Some(account) = self.sdk_host.snapshot().account.filter(|_| self.receiver_requested()) else {
            return self.lan_receiver.stop();
        };
        let dir = root(&self.config.data_dir, &account.user_id);
        if !enabled(&dir) {
            return self.lan_receiver.stop();
        }
        let name = self.device_name();
        if self.lan_receiver.0.lock()?.listening()
            .is_some_and(|(current, engine)| current == name && engine.config().data_dir == dir)
        {
            return Ok(());
        }
        self.lan_receiver.stop()?;
        ensure!(self.receiver_requested() && self.sdk_host.snapshot().account.as_ref() == Some(&account),
            "等待接收端停止期间账号或主服务已变化");
        let host = Arc::new(match prepared {
            Some(host) => host,
            None => host::ReceiverHost::load(self, &dir, &account)?,
        });
        let id = host.snapshot().local_device.local_ble_short_id;
        self.sdk_host.exclude_local(id);
        self.lan_receiver.0.lock()?.local_id = Some(id);
        let mut config = EngineConfig::new(dir);
        config.shutdown_timeout = self.engine.config().shutdown_timeout;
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
        let mut slot = self.lan_receiver.0.lock()?;
        if !self.receiver_requested() || self.sdk_host.snapshot().account.as_ref() != Some(&account)
            || engine.snapshot().wlan_endpoint.is_none()
        {
            slot.receiver = Some(Receiver::Stopping(engine.clone()));
            drop(slot);
            self.lan_receiver.finish_stop(&engine)?;
            anyhow::bail!("局域网接收端已失效或未能监听");
        }
        slot.receiver = Some(Receiver::Listening { name, engine });
        tracing::info!("独立局域网接收端已启动");
        Ok(())
    }
}
