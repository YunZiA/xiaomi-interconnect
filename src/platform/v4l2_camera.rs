//! Linux V4L2loopback 虚拟摄像头驱动接口。
//!
//! 负责打开并配置 `/dev/videoX` 虚拟视频设备格式，写入手机 Camera2 的 YUV420P / NV12 视频帧，
//! 供桌面视频会议应用（OBS、Teams 等）直接采集。

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// 虚拟摄像头输出的视频像素格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraPixelFormat {
    Yuv420p,
    Yuyv,
    Nv12,
}

/// 虚拟摄像头分辨率、帧率与设备节点配置。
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

/// Linux V4L2 虚拟摄像头管理器。
pub struct V4l2VirtualCamera {
    config: CameraConfig,
    is_streaming: Arc<AtomicBool>,
    /// 持有打开的 `/dev/videoX` 文件描述符，生命周期与当前节点实例绑定。
    device_file: Option<File>,
}

impl V4l2VirtualCamera {
    /// 检测系统中是否存在 `/dev/video*`（v4l2loopback）设备节点。
    pub fn is_v4l2loopback_available() -> bool {
        // 扫描 `/dev/video*` 设备节点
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

    /// 打开并配置 V4L2 虚拟摄像头节点；通过真实 `VIDIOC_S_FMT` ioctl 使消费端可见协商后的像素格式。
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

        // `VIDIOC_S_FMT` 对应 `struct v4l2_format`（type + fmt.pix，含宽高、像素格式、步幅等）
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

    /// 将解码后的 YUV 视频帧写入虚拟视频设备缓冲区。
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
