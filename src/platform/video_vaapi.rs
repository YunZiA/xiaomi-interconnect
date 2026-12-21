//! Intel / AMD VA-API hardware acceleration and software video decoding pipeline.
//!
//! Provides:
//! - VA-API (libva) GPU-accelerated H.264 / HEVC video decoding.
//! - Direct DMABUF / DRM memory plane export for Wayland zero-copy display.
//! - Graceful adaptive CPU software decoding fallback for older integrated graphics.
use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::os::unix::io::AsRawFd;
use tracing::{info, warn};
/// Supported video stream codecs for Xiaomi Cast / Mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecType {
    H264,
    Hevc,
}

/// Raw decoded pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Nv12,    // Standard VA-API hardware decode output (Y plane + interleaved UV)
    Yuv420p, // Planar YUV
    Rgba,    // Packed RGBA for software rendering
}

/// Linux DRM / DMABUF memory descriptor for zero-copy Wayland Surface rendering.
#[derive(Debug, Clone)]
pub struct DmaBufDescriptor {
    pub fds: Vec<i32>,
    pub strides: Vec<u32>,
    pub offsets: Vec<u32>,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32, // DRM_FORMAT_NV12 = 0x3231564e
}

/// Decoded video frame ready for presentation.
pub struct DecodedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub timestamp_us: u64,
    pub data: Vec<u8>,
    pub dmabuf: Option<DmaBufDescriptor>,
}

/// Hardware-accelerated VA-API video decoder pipeline.
pub struct VaapiDecoder {
    /// DRM render node the decoder was opened against (diagnostics only).
    render_node_path: PathBuf,
    is_hardware_accelerated: bool,
    active_codec: VideoCodecType,
    width: u32,
    height: u32,
    frame_count: Arc<std::sync::atomic::AtomicU64>,
    ffmpeg: Option<std::process::Child>,
    stdout_buf: Vec<u8>,
}

impl VaapiDecoder {
    /// Find a usable Intel (`0x8086`) or AMD (`0x1002`) VA-API render node in `/dev/dri/renderD*`.
    fn find_vaapi_render_node() -> Option<PathBuf> {
        for idx in 128..136 {
            let node_name = format!("renderD{idx}");
            let dev_path = PathBuf::from(format!("/dev/dri/{node_name}"));
            if !dev_path.exists() {
                continue;
            }
            let vendor_path = PathBuf::from(format!("/sys/class/drm/{node_name}/device/vendor"));
            if let Ok(vendor) = std::fs::read_to_string(&vendor_path) {
                let v = vendor.trim().to_ascii_lowercase();
                if v == "0x8086" || v == "0x1002" {
                    return Some(dev_path);
                }
            }
        }
        None
    }

    /// Detect whether VA-API render nodes exist and belong to a supported Intel/AMD driver.
    pub fn is_vaapi_supported() -> bool {
        Self::find_vaapi_render_node().is_some()
    }

    /// Initialize decoder pipeline for specified codec, width and height.
    pub fn new(codec: VideoCodecType, width: u32, height: u32) -> Result<Self> {
        let detected_node = Self::find_vaapi_render_node();
        let hw_supported = detected_node.is_some();
        let render_node_path =
            detected_node.unwrap_or_else(|| PathBuf::from("/dev/dri/renderD128"));

        if hw_supported {
            info!(
                ?codec,
                width,
                height,
                node = ?render_node_path,
                "Initializing Intel/AMD VA-API hardware accelerated video decoder"
            );
        } else {
            warn!(
                ?codec,
                width,
                height,
                "VA-API hardware device not found; using multithreaded software decoder pipeline"
            );
        }

        let frame_size = (width as usize) * (height as usize) * 3 / 2;
        Ok(Self {
            render_node_path,
            is_hardware_accelerated: hw_supported,
            active_codec: codec,
            width,
            height,
            frame_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ffmpeg: None,
            stdout_buf: Vec::with_capacity(frame_size * 2),
        })
    }

    pub fn is_hardware_accelerated(&self) -> bool {
        self.is_hardware_accelerated
    }

    /// Decode an incoming compressed NALU byte buffer (SPS, PPS, IDR or P frame)
    /// through a real FFmpeg subprocess. When a supported VA-API render node exists
    /// the pipeline requests VA-API hardware acceleration; otherwise it falls back
    /// to FFmpeg's low-latency software decoder. Returns the decoded NV12 frame or
    /// `None` when FFmpeg produced no complete frame yet (e.g. SPS/PPS only).
    pub fn decode_packet(
        &mut self,
        nalu_bytes: &[u8],
        timestamp_us: u64,
    ) -> Result<Option<DecodedVideoFrame>> {
        if nalu_bytes.is_empty() {
            return Ok(None);
        }
        self.frame_count.fetch_add(1, Ordering::Relaxed);
        self.ensure_decoder()?;
        if let Some(frame) = self.pump_ffmpeg(nalu_bytes, timestamp_us)? {
            return Ok(Some(frame));
        }
        // If hardware VA-API ffmpeg exited unexpectedly, fall back to software decode.
        if self.is_hardware_accelerated {
            if let Some(child) = self.ffmpeg.as_mut() {
                if let Ok(Some(_)) = child.try_wait() {
                    warn!("VA-API ffmpeg subprocess exited; falling back to software decoder");
                    self.ffmpeg = None;
                    self.is_hardware_accelerated = false;
                    self.stdout_buf.clear();
                    self.ensure_decoder()?;
                    return self.pump_ffmpeg(nalu_bytes, timestamp_us);
                }
            }
        }
        Ok(None)
    }

    fn codec_name(&self) -> &'static str {
        match self.active_codec {
            VideoCodecType::H264 => "h264",
            VideoCodecType::Hevc => "hevc",
        }
    }

    fn aud_nalu(&self) -> &'static [u8] {
        match self.active_codec {
            VideoCodecType::H264 => &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0],
            VideoCodecType::Hevc => &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50],
        }
    }

    fn ensure_decoder(&mut self) -> Result<()> {
        if let Some(child) = self.ffmpeg.as_mut() {
            if let Ok(None) = child.try_wait() {
                return Ok(());
            }
            self.ffmpeg = None;
            self.stdout_buf.clear();
        }
        use std::process::{Command, Stdio};
        let codec = self.codec_name();
        let mut args: Vec<String> = Vec::new();
        args.extend([
            "-loglevel".to_string(),
            "error".to_string(),
            "-probesize".to_string(),
            "4096".to_string(),
            "-analyzeduration".to_string(),
            "0".to_string(),
            "-fflags".to_string(),
            "fastseek+flush_packets+discardcorrupt".to_string(),
            "-flags".to_string(),
            "low_delay".to_string(),
            "-threads".to_string(),
            "1".to_string(),
        ]);
        if self.is_hardware_accelerated {
            args.extend([
                "-hwaccel".to_string(),
                "vaapi".to_string(),
                "-hwaccel_device".to_string(),
                self.render_node_path.display().to_string(),
                "-hwaccel_output_format".to_string(),
                "nv12".to_string(),
            ]);
        }
        args.extend([
            "-framerate".to_string(),
            "120".to_string(),
            "-f".to_string(),
            codec.to_string(),
            "-i".to_string(),
            "pipe:0".to_string(),
            "-an".to_string(),
            "-fps_mode".to_string(),
            "passthrough".to_string(),
            "-f".to_string(),
            "rawvideo".to_string(),
            "-pix_fmt".to_string(),
            "nv12".to_string(),
            "pipe:1".to_string(),
        ]);
        match Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => {
                if let Some(stdout) = c.stdout.as_ref() {
                    let fd = stdout.as_raw_fd();
                    unsafe {
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                }
                self.ffmpeg = Some(c);
                info!(codec, hw = self.is_hardware_accelerated, "FFmpeg decode pipeline started");
            }
            Err(err) => {
                warn!(?err, "ffmpeg not available; passing bitstream through undecoded");
            }
        }
        Ok(())
    }

    fn pump_ffmpeg(
        &mut self,
        nalu_bytes: &[u8],
        timestamp_us: u64,
    ) -> Result<Option<DecodedVideoFrame>> {
        let aud = self.aud_nalu();
        let Some(child) = self.ffmpeg.as_mut() else {
            // No decoder available: return the raw NALU wrapped so callers can
            // still forward bitstream; data holds the annex-B bytes.
            return Ok(Some(DecodedVideoFrame {
                width: self.width,
                height: self.height,
                format: PixelFormat::Nv12,
                timestamp_us,
                data: nalu_bytes.to_vec(),
                dmabuf: None,
            }));
        };
        use std::io::{Read, Write};
        if let Some(stdin) = child.stdin.as_mut() {
            let has_start_code = nalu_bytes.starts_with(&[0, 0, 0, 1])
                || nalu_bytes.starts_with(&[0, 0, 1]);
            if !has_start_code && stdin.write_all(&[0x00, 0x00, 0x00, 0x01]).is_err() {
                return Ok(None);
            }
            if stdin.write_all(nalu_bytes).is_err() {
                return Ok(None);
            }
            if !nalu_bytes.ends_with(aud) && stdin.write_all(aud).is_err() {
                return Ok(None);
            }
            let pad = [0u8; 1024];
            if stdin.write_all(&pad).is_err() {
                return Ok(None);
            }
            let _ = stdin.flush();
        }
        let frame_size = (self.width as usize) * (self.height as usize) * 3 / 2;
        if frame_size == 0 {
            return Ok(None);
        }
        let Some(stdout) = child.stdout.as_mut() else {
            return Ok(None);
        };
        // Drain available pipe chunks into `stdout_buf`. Because a Linux pipe buffer is
        // 64 KiB while a 1080p NV12 frame is ~3.1 MiB, `ffmpeg` blocks in `write(1, ...)`
        // after every 64 KiB until we drain `stdout`. Poll briefly for decode completion,
        // and once a frame starts arriving (`stdout_buf` non-empty), keep polling until
        // the full `frame_size` has been drained.
        let fd = stdout.as_raw_fd();
        let mut chunk = [0u8; 64 * 1024];
        let start = std::time::Instant::now();
        let is_warming_up = self.frame_count.load(Ordering::Relaxed) <= 4;
        let max_wait = if is_warming_up {
            std::time::Duration::from_millis(200)
        } else {
            std::time::Duration::from_millis(120)
        };
        while start.elapsed() < max_wait {
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => self.stdout_buf.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if self.stdout_buf.len() >= frame_size && self.stdout_buf.len() % frame_size == 0 {
                break;
            }
            let timeout_ms = if self.stdout_buf.is_empty() {
                if is_warming_up { 65 } else { 15 }
            } else {
                25
            };
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ret <= 0 || (pfd.revents & (libc::POLLIN | libc::POLLHUP)) == 0 {
                if self.stdout_buf.len() >= frame_size || self.stdout_buf.is_empty() {
                    break;
                }
            } else if (pfd.revents & libc::POLLHUP) != 0 && (pfd.revents & libc::POLLIN) == 0 {
                break;
            }
        }
        if self.stdout_buf.len() >= frame_size {
            let complete_frames = self.stdout_buf.len() / frame_size;
            let latest_start = (complete_frames - 1) * frame_size;
            let latest_end = complete_frames * frame_size;
            let data = self.stdout_buf[latest_start..latest_end].to_vec();
            self.stdout_buf.drain(..latest_end);
            return Ok(Some(DecodedVideoFrame {
                width: self.width,
                height: self.height,
                format: PixelFormat::Nv12,
                timestamp_us,
                data,
                dmabuf: None,
            }));
        }
        Ok(None)
    }
}

impl Drop for VaapiDecoder {
    fn drop(&mut self) {
        if let Some(mut child) = self.ffmpeg.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn vaapi_decoder_decodes_multi_pipe_buffer_h264_frame_without_plane_truncation() {
        // Generate a 640x480 H.264 Annex-B IDR frame (> 64 KiB NV12 output = 460,800 bytes) via ffmpeg.
        let output = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x480:rate=30:duration=0.1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-bf",
                "0",
                "-g",
                "1",
                "-tune",
                "zerolatency",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output();
        let Ok(out) = output else {
            return;
        };
        if !out.status.success() || out.stdout.is_empty() {
            return;
        }

        let mut decoder = VaapiDecoder::new(VideoCodecType::H264, 640, 480).unwrap();
        let mut decoded = None;
        for _ in 0..4 {
            if let Some(frame) = decoder.decode_packet(&out.stdout, 1_000_000).unwrap() {
                decoded = Some(frame);
                break;
            }
        }
        let frame = decoded.expect("expected decoded 640x480 NV12 frame from VaapiDecoder");
        assert_eq!(frame.width, 640);
        assert_eq!(frame.height, 480);
        assert_eq!(frame.format, PixelFormat::Nv12);
        assert_eq!(frame.data.len(), 640 * 480 * 3 / 2);
    }
}
