//! Linux /dev/uinput driver and cross-screen edge crossing detector for Synergy.
//!
//! Provides:
//! - Kernel-level virtual input device creation (`/dev/uinput`).
//! - Virtual mouse (relative and absolute) and keyboard event injection.
//! - Screen boundary collision and crossing detection for seamless PC-to-phone cursor migration.

#[cfg(target_os = "linux")]
use std::fs::{File, OpenOptions};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

use anyhow::{bail, Result};

// Linux input event types and codes from <linux/input.h> and <linux/uinput.h>
#[cfg(target_os = "linux")]
pub const EV_SYN: u16 = 0x00;
#[cfg(target_os = "linux")]
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;

#[cfg(target_os = "linux")]
pub const SYN_REPORT: u16 = 0x00;

#[cfg(target_os = "linux")]
pub const REL_X: u16 = 0x00;
#[cfg(target_os = "linux")]
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

#[cfg(target_os = "linux")]
pub const UI_SET_EVBIT: libc::c_ulong = 0x40045564;
#[cfg(target_os = "linux")]
pub const UI_SET_KEYBIT: libc::c_ulong = 0x40045565;
#[cfg(target_os = "linux")]
pub const UI_SET_RELBIT: libc::c_ulong = 0x40045566;
#[cfg(target_os = "linux")]
pub const UI_DEV_CREATE: libc::c_ulong = 0x5501;
#[cfg(target_os = "linux")]
pub const UI_DEV_DESTROY: libc::c_ulong = 0x5502;

/// Screen edge on which the remote device is physically positioned.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Screen bounds and geometry for edge crossing calculations.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenGeometry {
    pub width: i32,
    pub height: i32,
    pub active_edge: ScreenEdge,
    pub trigger_threshold_px: i32,
}

#[cfg(target_os = "linux")]
impl Default for ScreenGeometry {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            active_edge: ScreenEdge::Right,
            trigger_threshold_px: 2,
        }
    }
}


#[cfg(target_os = "linux")]
/// Linux `/dev/uinput` virtual mouse and keyboard controller.
pub struct VirtualInputDevice {
    device_file: Option<File>,
    is_created: Arc<AtomicBool>,
}

#[cfg(not(target_os = "linux"))]
/// Stub virtual input controller for non-Linux platforms.
pub struct VirtualInputDevice;

#[cfg(not(target_os = "linux"))]
impl VirtualInputDevice {
#[cfg(target_os = "linux")]
    pub fn is_available() -> bool { false }
    pub fn create(_device_name: &str) -> Result<Self> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_event(&self, _event_type: u16, _code: u16, _value: i32) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_mouse_motion(&self, _dx: i32, _dy: i32) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_mouse_button(&self, _button_code: u16, _pressed: bool) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_key(&self, _key_code: u16, _pressed: bool) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
}

#[cfg(target_os = "linux")]
impl VirtualInputDevice {
    /// Check if `/dev/uinput` is accessible on this host.
    pub fn is_available() -> bool {
        Path::new("/dev/uinput").exists()
    }

    /// Open `/dev/uinput` and configure a virtual input device.
    pub fn create(device_name: &str) -> Result<Self> {
        if !Self::is_available() {
            bail!("/dev/uinput not found; ensure uinput kernel module is loaded");
        }

        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
        {
            Ok(f) => f,
            Err(err) => {
                warn!(
                    ?err,
                    "Cannot open /dev/uinput; user may need input/uinput group permissions"
                );
                bail!("Failed to open /dev/uinput: {}", err);
            }
        };

        let fd = file.as_raw_fd();

        unsafe {
            // Enable key events
            if libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) < 0 {
                bail!("Failed to enable EV_KEY");
            }
            // Enable relative motion events
            if libc::ioctl(fd, UI_SET_EVBIT, EV_REL as libc::c_int) < 0 {
                bail!("Failed to enable EV_REL");
            }

            // Enable mouse axes and buttons
            libc::ioctl(fd, UI_SET_RELBIT, REL_X as libc::c_int);
            libc::ioctl(fd, UI_SET_RELBIT, REL_Y as libc::c_int);
            libc::ioctl(fd, UI_SET_RELBIT, REL_WHEEL as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_LEFT as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_RIGHT as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_MIDDLE as libc::c_int);

            // Enable common keyboard keys (1-255)
            for key in 1..256 {
                libc::ioctl(fd, UI_SET_KEYBIT, key as libc::c_int);
            }

            // Create virtual device
            if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                bail!("Failed to create uinput device");
            }
        }

        info!(
            device_name,
            "Created virtual uinput device for Synergy input redirection"
        );
        Ok(Self {
            device_file: Some(file),
            is_created: Arc::new(AtomicBool::new(true)),
        })
    }

    /// Emit an input event sequence and flush with EV_SYN.
    pub fn emit_event(&self, event_type: u16, code: u16, value: i32) -> Result<()> {
        let Some(ref file) = self.device_file else {
            return Ok(());
        };
        let fd = file.as_raw_fd();

        #[repr(C)]
        struct InputEvent {
            tv_sec: libc::time_t,
            tv_usec: libc::suseconds_t,
            type_: u16,
            code: u16,
            value: i32,
        }

        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: event_type,
            code,
            value,
        };

        let syn = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };

        unsafe {
            let ev_ptr = &ev as *const _ as *const libc::c_void;
            let syn_ptr = &syn as *const _ as *const libc::c_void;
            let size = std::mem::size_of::<InputEvent>();
            libc::write(fd, ev_ptr, size);
            libc::write(fd, syn_ptr, size);
        }

        Ok(())
    }

    /// Move virtual relative mouse cursor.
    pub fn emit_mouse_motion(&self, dx: i32, dy: i32) -> Result<()> {
        self.emit_event(EV_REL, REL_X, dx)?;
        self.emit_event(EV_REL, REL_Y, dy)?;
        Ok(())
    }

    /// Emit mouse button press or release.
    pub fn emit_mouse_button(&self, button_code: u16, pressed: bool) -> Result<()> {
        self.emit_event(EV_KEY, button_code, if pressed { 1 } else { 0 })
    }

    /// Emit keyboard key press or release.
    pub fn emit_key(&self, key_code: u16, pressed: bool) -> Result<()> {
        self.emit_event(EV_KEY, key_code, if pressed { 1 } else { 0 })
    }
}

#[cfg(target_os = "linux")]
impl Drop for VirtualInputDevice {
    fn drop(&mut self) {
        if let Some(file) = self.device_file.take() {
            if self.is_created.load(Ordering::Acquire) {
                unsafe {
                    libc::ioctl(file.as_raw_fd(), UI_DEV_DESTROY);
                }
                debug!("Destroyed virtual uinput device");
            }
        }
    }
}
