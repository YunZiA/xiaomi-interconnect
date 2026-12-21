//! Linux platform integration modules for Xiaomi HyperOS Interconnect.
//!
//! Subsystems:
//! - Wi-Fi Direct P2P controller (`wifi_p2p`)
//! - Linux /dev/uinput input driver (`uinput`)
//! - Intel / AMD VA-API video hardware acceleration (`video_vaapi`)
//! - PipeWire virtual audio node integration (`audio_pipewire`)
//! - Linux V4L2 virtual camera integration (`v4l2_camera`)

pub mod audio_pipewire;
pub mod uinput;
pub mod v4l2_camera;
pub mod video_vaapi;
pub mod wifi_p2p;
