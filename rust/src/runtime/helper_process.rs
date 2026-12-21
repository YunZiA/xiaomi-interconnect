//! helper process operations on an explicitly owned runtime.

use super::Runtime;
use super::XiaomiInboundProcess;
use anyhow::Context;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub(super) fn xiaomi_inbound_helper_path() -> anyhow::Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CLIPBOARD_SYNC_XIAOMI_HELPER") {
        candidates.push(PathBuf::from(path));
    }
    if let Ok(executable) = std::env::current_exe() {
        if let Some(bundle) = executable.parent() {
            candidates.push(bundle.join("lib/xiaomi_inbound_service"));
            candidates.push(bundle.join("xiaomi_inbound_service"));
            candidates.push(bundle.join("lib/xiaomi_inbound_probe"));
            candidates.push(bundle.join("xiaomi_inbound_probe"));
        }
    }
    if let Ok(current_dir) = std::env::current_dir() {
        candidates.push(current_dir.join("rust/target/release/xiaomi_inbound_service"));
        candidates.push(current_dir.join("target/release/xiaomi_inbound_service"));
        candidates.push(current_dir.join("rust/target/release/xiaomi_inbound_probe"));
        candidates.push(current_dir.join("target/release/xiaomi_inbound_probe"));
    }
    candidates.push(PathBuf::from("rust/target/release/xiaomi_inbound_service"));
    candidates.push(PathBuf::from("rust/target/release/xiaomi_inbound_probe"));

    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| anyhow::anyhow!("Xiaomi inbound helper executable was not found"))
}

impl Runtime {
    pub(super) fn inbound_process_is_running(
        self: &Arc<Self>,
        slot: &mut Option<XiaomiInboundProcess>,
    ) -> bool {
        let should_remove = match slot.as_mut() {
            Some(process) => match process.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(_)) => true,
                Err(_) => {
                    let _ = process.child.kill();
                    true
                }
            },
            None => return false,
        };
        if should_remove {
            self.transport
                .helper_running
                .store(false, Ordering::Release);
            if let Some(mut process) = slot.take() {
                let _ = process.child.wait();
            }
        }
        false
    }

    pub(super) fn start_xiaomi_inbound_process(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut slot = self.transport.xiaomi_inbound.lock().unwrap();
        if self.is_closed() {
            anyhow::bail!("runtime is closed");
        }
        if self.inbound_process_is_running(&mut slot) {
            return Ok(());
        }

        let helper = xiaomi_inbound_helper_path()?;
        let mut command = Command::new(helper);
        command
            .arg("--accept-seconds")
            .arg("300")
            .arg("--observe-seconds")
            .arg("300")
            .env("XIAOMI_INBOUND_SERVICE_MODE", "1")
            .env("CLIPBOARD_SYNC_DATA_DIR", &self.config.data_dir)
            // Do not defer the initial DeviceInfo/AdvKey exchange. Newer HyperOS
            // devices (including Xiaomi 17) authenticate the route but do not
            // publish universalClipboard until the PC actively initializes the
            // Networking module. Older devices also accept this canonical flow.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("/tmp/xiaomi_inbound_probe.log")
                    .map(Stdio::from)
                    .unwrap_or_else(|_| Stdio::null()),
            );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let expected_parent = unsafe { libc::getpid() };
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() != expected_parent {
                        return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .spawn()
            .context("start Xiaomi inbound MessageCenter helper")?;
        let stdin = child
            .stdin
            .take()
            .context("open Xiaomi helper command stream")?;
        let stdout = child
            .stdout
            .take()
            .context("open Xiaomi helper event stream")?;
        let generation = self
            .transport
            .xiaomi_inbound_generation
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        let owner = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("xiaomi-inbound-events".into())
            .spawn(move || owner.read_xiaomi_service_output(stdout, generation))
        {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("start Xiaomi helper event reader: {error}");
        }
        *slot = Some(XiaomiInboundProcess { child, stdin });
        self.transport.helper_running.store(true, Ordering::Release);
        self.transport
            .helper_start_count
            .fetch_add(1, Ordering::AcqRel);
        *self.last_error.lock().unwrap() = None;
        Ok(())
    }

    pub(super) fn stop_xiaomi_inbound_process(self: &Arc<Self>) {
        self.transport
            .xiaomi_inbound_generation
            .fetch_add(1, Ordering::AcqRel);
        self.transport
            .helper_running
            .store(false, Ordering::Release);
        if let Some(mut process) = self.transport.xiaomi_inbound.lock().unwrap().take() {
            let _ = process.child.kill();
            let _ = process.child.wait();
        }
        self.transport
            .connected_xiaomi_devices
            .lock()
            .unwrap()
            .clear();
        self.transport
            .client
            .lock()
            .unwrap()
            .mark_transport_disconnected();
    }
}
