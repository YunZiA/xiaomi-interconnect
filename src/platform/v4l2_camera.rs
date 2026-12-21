//! Linux V4L2loopback virtual camera driver interface.
//!
//! Provides:
//! - Virtual video input device `/dev/videoX` creation & format configuration.
//! - Ingestion of phone Camera2 YUV420P / NV12 video stream.
//! - Seamless exposure to desktop video conferencing applications (OBS, Teams, etc.).

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Video frame format for virtual camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraPixelFormat {
    Yuv420p,
    Yuyv,
    Nv12,
}

/// Camera resolution and frame rate capability.
#[derive(Debug, Clone)]
pub struct CameraConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: CameraPixelFormat,
    pub device_node: PathBuf,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 30,
            format: CameraPixelFormat::Yuv420p,
            device_node: PathBuf::from("/dev/video10"),
        }
    }
}

/// Linux V4L2 virtual camera manager.
pub struct V4l2VirtualCamera {
    config: CameraConfig,
    is_streaming: Arc<AtomicBool>,
    /// Holds the open `/dev/videoX` descriptor for the lifetime of the sink.
    device_file: Option<File>,
}

impl V4l2VirtualCamera {
    /// Detect if a v4l2loopback virtual device exists on the system.
    pub fn is_v4l2loopback_available() -> bool {
        // Look for any /dev/video* devices
        if let Ok(entries) = std::fs::read_dir("/dev") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("video") {
                    return true;
                }
            }
        }
        false
    }

    fn fourcc(format: CameraPixelFormat) -> u32 {
        let bytes: &[u8; 4] = match format {
            CameraPixelFormat::Yuv420p => b"I420",
            CameraPixelFormat::Yuyv => b"YUYV",
            CameraPixelFormat::Nv12 => b"NV12",
        };
        u32::from_le_bytes(*bytes)
    }

    /// Open and configure the V4L2 virtual camera node.
    ///
    /// This issues a real `VIDIOC_S_FMT` against the device so the negotiated
    /// pixel format is visible to consumers (v4l2loopback or a real device).
    pub fn open(config: CameraConfig) -> Result<Self> {
        if !Self::is_v4l2loopback_available() {
            bail!("No /dev/video* nodes detected; ensure v4l2loopback kernel module is loaded");
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&config.device_node)
            .context(format!(
                "open V4L2 device {:?}; check v4l2loopback and permissions",
                config.device_node
            ))?;

        // VIDIOC_S_FMT: struct v4l2_format { type; fmt.pix { width, height,
        // pixelformat, field, bytesperline, sizeimage, colorspace } }
        const VIDIOC_S_FMT: libc::c_ulong = 0xc0cc5605;
        const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
        const V4L2_FIELD_NONE: u32 = 1;
        const V4L2_COLORSPACE_DEFAULT: u32 = 0;
        #[repr(C)]
        struct V4l2PixFormat {
            width: u32,
            height: u32,
            pixelformat: u32,
            field: u32,
            bytesperline: u32,
            sizeimage: u32,
            colorspace: u32,
            priv_: u32,
            flags: u32,
            ycbcr_enc: u32,
            quantization: u32,
            xfer_func: u32,
        }
        #[repr(C)]
        struct V4l2Format {
            type_: u32,
            fmt: [u8; 200],
        }
        let sizeimage = (config.width * config.height * 3 / 2) as u32;
        let bytesperline = match config.format {
            CameraPixelFormat::Yuyv => config.width * 2,
            _ => config.width,
        };
        let pix = V4l2PixFormat {
            width: config.width,
            height: config.height,
            pixelformat: Self::fourcc(config.format),
            field: V4L2_FIELD_NONE,
            bytesperline,
            sizeimage,
            colorspace: V4L2_COLORSPACE_DEFAULT,
            priv_: 0,
            flags: 0,
            ycbcr_enc: 0,
            quantization: 0,
            xfer_func: 0,
        };
        let mut fmt = V4l2Format {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            fmt: [0u8; 200],
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &pix as *const V4l2PixFormat as *const u8,
                fmt.fmt.as_mut_ptr(),
                std::mem::size_of::<V4l2PixFormat>(),
            );
            let rc = libc::ioctl(file.as_raw_fd(), VIDIOC_S_FMT, &mut fmt);
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                warn!(
                    ?err,
                    node = ?config.device_node,
                    "VIDIOC_S_FMT failed; continuing with driver default format"
                );
            }
        }

        info!(
            node = ?config.device_node,
            width = config.width,
            height = config.height,
            fps = config.fps,
            "V4L2 virtual camera node opened"
        );
        Ok(Self {
            config,
            is_streaming: Arc::new(AtomicBool::new(false)),
            device_file: Some(file),
        })
    }

    /// Write decoded YUV frame into the virtual video device buffer.
    pub fn push_frame(&mut self, yuv_data: &[u8]) -> Result<()> {
        let expected_size = (self.config.width * self.config.height * 3 / 2) as usize;
        if yuv_data.len() < expected_size {
            bail!(
                "YUV frame buffer too small: {} < {}",
                yuv_data.len(),
                expected_size
            );
        }
        let Some(file) = self.device_file.as_mut() else {
            bail!("V4L2 device is not open");
        };
        use std::io::Write;
        file.write_all(&yuv_data[..expected_size])
            .context("write YUV frame to V4L2 device")?;
        file.flush().ok();
        self.is_streaming.store(true, Ordering::Release);
        debug!(
            bytes = expected_size,
            "Wrote YUV frame to V4L2 camera node"
        );
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.is_streaming.load(Ordering::Acquire)
    }

    pub fn stop(&mut self) {
        self.is_streaming.store(false, Ordering::Release);
        info!("Stopped V4L2 virtual camera stream");
    }
}
