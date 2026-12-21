//! Linux /dev/uinput driver and cross-screen edge crossing detector for Synergy.
//!
//! Provides:
//! - Kernel-level virtual input device creation (`/dev/uinput`).
//! - Virtual mouse (relative and absolute) and keyboard event injection.
//! - Screen boundary collision and crossing detection for seamless PC-to-phone cursor migration.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use tracing::{debug, info, warn};

// Linux input event types and codes from <linux/input.h> and <linux/uinput.h>
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

pub const UI_SET_EVBIT: libc::c_ulong = 0x40045564;
pub const UI_SET_KEYBIT: libc::c_ulong = 0x40045565;
pub const UI_SET_RELBIT: libc::c_ulong = 0x40045566;
pub const UI_DEV_CREATE: libc::c_ulong = 0x5501;
pub const UI_DEV_DESTROY: libc::c_ulong = 0x5502;

/// Screen edge on which the remote device is physically positioned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Boundary crossing state of the mouse cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorBoundaryState {
    LocalActive,
    CrossingToRemote { edge: ScreenEdge },
    RemoteActive,
}

/// Screen bounds and geometry for edge crossing calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenGeometry {
    pub width: i32,
    pub height: i32,
    pub active_edge: ScreenEdge,
    pub trigger_threshold_px: i32,
}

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

/// Boundary collision and crossing detector.
pub struct BoundaryCrossingDetector {
    geometry: ScreenGeometry,
    current_state: CursorBoundaryState,
    cursor_x: i32,
    cursor_y: i32,
}

impl BoundaryCrossingDetector {
    pub fn new(geometry: ScreenGeometry) -> Self {
        Self {
            geometry,
            current_state: CursorBoundaryState::LocalActive,
            cursor_x: geometry.width / 2,
            cursor_y: geometry.height / 2,
        }
    }

    /// Update cursor position and evaluate edge crossing.
    /// Returns `Some(state)` if crossing state changed.
    pub fn update_cursor(&mut self, dx: i32, dy: i32) -> Option<CursorBoundaryState> {
        self.cursor_x = (self.cursor_x + dx).clamp(0, self.geometry.width);
        self.cursor_y = (self.cursor_y + dy).clamp(0, self.geometry.height);

        let previous_state = self.current_state;

        match self.geometry.active_edge {
            ScreenEdge::Right => {
                if self.cursor_x >= self.geometry.width - self.geometry.trigger_threshold_px {
                    self.current_state = CursorBoundaryState::CrossingToRemote {
                        edge: ScreenEdge::Right,
                    };
                } else if self.cursor_x < self.geometry.width - 50 {
                    self.current_state = CursorBoundaryState::LocalActive;
                }
            }
            ScreenEdge::Left => {
                if self.cursor_x <= self.geometry.trigger_threshold_px {
                    self.current_state = CursorBoundaryState::CrossingToRemote {
                        edge: ScreenEdge::Left,
                    };
                } else if self.cursor_x > 50 {
                    self.current_state = CursorBoundaryState::LocalActive;
                }
            }
            ScreenEdge::Top => {
                if self.cursor_y <= self.geometry.trigger_threshold_px {
                    self.current_state = CursorBoundaryState::CrossingToRemote {
                        edge: ScreenEdge::Top,
                    };
                } else if self.cursor_y > 50 {
                    self.current_state = CursorBoundaryState::LocalActive;
                }
            }
            ScreenEdge::Bottom => {
                if self.cursor_y >= self.geometry.height - self.geometry.trigger_threshold_px {
                    self.current_state = CursorBoundaryState::CrossingToRemote {
                        edge: ScreenEdge::Bottom,
                    };
                } else if self.cursor_y < self.geometry.height - 50 {
                    self.current_state = CursorBoundaryState::LocalActive;
                }
            }
        }

        if self.current_state != previous_state {
            Some(self.current_state)
        } else {
            None
        }
    }

    pub fn current_state(&self) -> CursorBoundaryState {
        self.current_state
    }

    pub fn set_remote_active(&mut self) {
        self.current_state = CursorBoundaryState::RemoteActive;
    }

    pub fn set_local_active(&mut self) {
        self.current_state = CursorBoundaryState::LocalActive;
    }
}

/// Linux `/dev/uinput` virtual mouse and keyboard controller.
pub struct VirtualInputDevice {
    device_file: Option<File>,
    is_created: Arc<AtomicBool>,
}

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
