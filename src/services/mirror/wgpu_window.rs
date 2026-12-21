//! Dedicated native mirror window with `wgpu` YUV420P WGSL hardware rendering,
//! bottom Android navigation bar (`◁ 返回` / `○ 主页` / `□ 多任务`),
//! reverse touch/scroll/key injection, and zero-pipe in-memory video decoding:
//! - Linux: dynamic `libavcodec.so` + `libavutil.so` low-delay decoder (with `ffmpeg` pipe fallback)
//! - Windows: native Media Foundation `IMFTransform` H.264/HEVC low-latency decoder (with `ffmpeg` pipe fallback)

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tracing::debug;
use tracing::{info, warn};

use super::protocol::{
    command_type, FingerCoord, MirrorCastMessage, ProtoCommand, ProtoFinger,
};
use super::rtp_receiver::VideoCodec;

const DEFAULT_WINDOW_WIDTH: u32 = 720;
const DEFAULT_WINDOW_HEIGHT: u32 = 1736; // 68px top bar + 720x1600 (9:20 video) + 68px bottom nav bar

/// 全局递增的投屏窗口序号，用于多设备并发投屏时错开初始窗口坐标，避免多窗口完全重叠。
static MIRROR_WINDOW_CASCADE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 当前处于打开状态的投屏子窗口所属设备 IP 集合；投屏会话生命周期严格跟随子窗口。
static ACTIVE_MIRROR_WINDOW_IPS: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashSet::new()));

fn register_mirror_window_open(source_ip: &str) {
    let trimmed = source_ip.trim();
    if !trimmed.is_empty() {
        ACTIVE_MIRROR_WINDOW_IPS
            .write()
            .unwrap()
            .insert(trimmed.to_string());
    }
}

/// 当投屏子窗口关闭时立即终止对应设备的 RTSP 接收线程、下发 `DESTROY_SCREEN` 并清理会话状态。
pub(crate) fn notify_mirror_window_closed(source_ip: &str) {
    let trimmed = source_ip.trim();
    if !trimmed.is_empty() {
        ACTIVE_MIRROR_WINDOW_IPS.write().unwrap().remove(trimmed);
    }
    if let Some(host) = crate::runtime::plugins::plugin_host() {
        // 关闭投屏窗口前先将声音切回手机扬声器，确保手机侧立即恢复外放。
        let restore_sound = MirrorCastMessage::SimpleEvent(
            super::protocol::ProtoSimpleEvent::pad_sound_routing(0, false),
        );
        host.mirror_cast.queue_message_for(trimmed, &restore_sound);
        let destroy = MirrorCastMessage::ScreenAction(
            super::protocol::ProtoScreenAction::destroy_screen(0),
        );
        host.mirror_cast.queue_message_for(trimmed, &destroy);
        let _ = host.flush_outbound();
        host.cast.stop_device(trimmed);
        host.mirror_cast.clear_session_for(trimmed);
    }
}

/// 查询当前投屏源是否启用了电脑端播放声音（默认 `true`）。
fn query_mirror_audio_enabled(source_ip: &str) -> bool {
    let Some(host) = crate::runtime::plugins::plugin_host() else {
        return true;
    };
    if let Some(sink) = host.cast.miplay_sink() {
        return sink.is_audio_enabled_for(source_ip);
    }
    host.mirror_cast.is_audio_to_sink_for(source_ip)
}

/// 返回当前所有打开了投屏子窗口的设备 IP 列表。
pub fn active_mirror_window_ips() -> Vec<String> {
    ACTIVE_MIRROR_WINDOW_IPS
        .read()
        .unwrap()
        .iter()
        .cloned()
        .collect()
}

fn chrome_bar_height_for_window(win_h: f32) -> f32 {
    (win_h * 0.040).round().clamp(42.0, 72.0)
}

fn query_protocol_video_aspect(source_ip: &str) -> Option<f32> {
    let host = crate::runtime::plugins::plugin_host()?;
    if let Some(cfg) = host.mirror_cast.screen_config_for_target(source_ip) {
        let r = cfg.aspect_ratio();
        if r.is_finite() && r > 0.1 {
            return Some(r);
        }
    }
    if let Some(sink) = host.cast.miplay_sink() {
        if let Some(r) = sink.stats_for(source_ip).and_then(|s| s.screen_aspect_ratio) {
            if r.is_finite() && r > 0.1 {
                return Some(r);
            }
        }
    }
    None
}

/// 根据设备通过 `ProtoScreenConfigurationChanged` 上报的 `rounded_corner_radius` 计算当前视频区域的四角半径；
/// 若对端未上报或尚未建立 `mirror:cast` 会话，则回退至按画面短边 `8.2%` 估算的默认圆角。
fn compute_screen_corner_radii(source_ip: &str, video_w: f32, video_h: f32) -> [f32; 4] {
    if let Some(host) = crate::runtime::plugins::plugin_host() {
        if let Some(cfg) = host.mirror_cast.screen_config_for_target(source_ip) {
            if let Some(radii) = cfg.scaled_corner_radii(video_w, video_h) {
                return radii;
            }
        }
    }
    let fallback_r = (video_w.min(video_h) * 0.082).clamp(20.0, 74.0);
    [fallback_r; 4]
}

fn compute_window_size_for_aspect(
    screen_w: u32,
    screen_h: u32,
    video_aspect: f32,
    zoom_scale: f32,
) -> (u32, u32) {
    let aspect = if video_aspect.is_finite() && video_aspect > 0.1 {
        video_aspect
    } else {
        9.0 / 20.0
    };
    let scale = zoom_scale.clamp(0.5, 2.0);
    let eff_screen_w = if screen_w > 0 { screen_w } else { 1920 };
    let eff_screen_h = if screen_h > 0 { screen_h } else { 1080 };

    if aspect > 1.0 {
        // 横屏模式：按屏幕宽度约 58% 计算视频区域宽度，并限制高度不超过屏幕高度 76%
        let max_video_w = ((eff_screen_w as f32) * 0.88).max(720.0);
        let max_video_h = ((eff_screen_h as f32) * 0.76).max(420.0);
        let mut video_w = (((eff_screen_w as f32) * 0.58) * scale)
            .round()
            .clamp(720.0, max_video_w);
        let mut video_h = (video_w / aspect).round().max(320.0);
        if video_h > max_video_h {
            video_h = max_video_h;
            video_w = (video_h * aspect).round();
        }
        // 经过一次不动点迭代使窗口总高对应的 bar_h 与 video_h 严格闭合
        let mut bar_h = chrome_bar_height_for_window(video_h + 96.0);
        let win_h = (video_h + bar_h * 2.0).round() as u32;
        bar_h = chrome_bar_height_for_window(win_h as f32);
        let final_win_h = (video_h + bar_h * 2.0).round().max(404.0) as u32;
        let final_win_w = (video_w.round() as u32).saturating_add(4).max(640);
        (final_win_w, final_win_h)
    } else {
        // 竖屏模式：按屏幕高度约 82% 计算窗口总高，再由视频区高度推导窗口宽度
        let max_win_h = ((eff_screen_h as f32) * 0.92).max(860.0) as u32;
        let win_h = (((eff_screen_h as f32) * 0.82 * scale).round() as u32)
            .clamp(780, max_win_h.min(1880));
        let bar_h = chrome_bar_height_for_window(win_h as f32) as u32;
        let video_h = win_h.saturating_sub(bar_h * 2).max(600);
        let video_w = ((video_h as f32 * aspect).round() as u32).max(340);
        let win_w = video_w + 4;
        (win_w, win_h)
    }
}

fn compute_initial_window_geometry(
    screen_w: u32,
    screen_h: u32,
    initial_aspect: f32,
) -> (u32, u32, i32, i32) {
    let slot = (MIRROR_WINDOW_CASCADE_SEQ.fetch_add(1, Ordering::Relaxed) % 5) as i32;
    let offset_x = slot * 56;
    let offset_y = slot * 36;
    let (win_w, win_h) = compute_window_size_for_aspect(screen_w, screen_h, initial_aspect, 1.0);
    if screen_w == 0 || screen_h == 0 {
        return (win_w, win_h, 160 + offset_x, 80 + offset_y);
    }
    let base_x = ((screen_w.saturating_sub(win_w)) / 2) as i32;
    let base_y = ((screen_h.saturating_sub(win_h)) / 2) as i32;
    let max_x = screen_w.saturating_sub(win_w) as i32;
    let max_y = screen_h.saturating_sub(win_h) as i32;
    let x = (base_x + offset_x).clamp(0, max_x.max(0));
    let y = (base_y + offset_y).clamp(0, max_y.max(0));
    (win_w, win_h, x, y)
}
/// Tightly-packed planar YUV420P (I420) decoded video frame ready for GPU texture upload.
#[derive(Clone)]
pub struct DecodedYuvFrame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
}

/// 解码工作线程与 `wgpu` 渲染线程共享的最新帧投递信箱。
///
/// 在 Linux 上内置非阻塞 `eventfd`，与 X11 连接文件描述符一同交由 `poll(2)` 监听，
/// 使新解码帧就绪或收到输入事件时可在微秒级立即唤醒渲染线程，消除 `4~5ms` 轮询休眠抖动；
/// 其他平台通过 `Condvar` 实现亚毫秒级事件唤醒。
struct LatestFrameMailbox {
    seq: AtomicU64,
    frame: Mutex<Option<DecodedYuvFrame>>,
    wake_cvar: Condvar,
    #[cfg(target_os = "linux")]
    wake_fd: libc::c_int,
}

impl Default for LatestFrameMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestFrameMailbox {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            frame: Mutex::new(None),
            wake_cvar: Condvar::new(),
            #[cfg(target_os = "linux")]
            wake_fd: unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) },
        }
    }

    #[inline]
    fn notify_waiters(&self) {
        self.wake_cvar.notify_all();
        #[cfg(target_os = "linux")]
        if self.wake_fd >= 0 {
            let val: u64 = 1;
            unsafe {
                let _ = libc::write(
                    self.wake_fd,
                    &val as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                );
            }
        }
    }

    fn publish(&self, frame: DecodedYuvFrame) {
        if let Ok(mut slot) = self.frame.lock() {
            *slot = Some(frame);
            self.seq.fetch_add(1, Ordering::Release);
        }
        self.notify_waiters();
    }

    #[inline]
    fn has_newer(&self, last_seq: u64) -> bool {
        self.seq.load(Ordering::Acquire) != last_seq
    }

    fn take_if_newer(&self, last_seq: &mut u64) -> Option<DecodedYuvFrame> {
        let cur = self.seq.load(Ordering::Acquire);
        if cur == *last_seq {
            return None;
        }
        if let Ok(mut slot) = self.frame.lock() {
            if let Some(frame) = slot.take() {
                *last_seq = self.seq.load(Ordering::Acquire).max(cur);
                return Some(frame);
            }
        }
        None
    }

    #[cfg(not(target_os = "linux"))]
    fn wait_for_newer(&self, last_seq: u64, timeout: Duration) {
        if self.has_newer(last_seq) {
            return;
        }
        if let Ok(guard) = self.frame.lock() {
            if !self.has_newer(last_seq) && guard.is_none() {
                let _ = self.wake_cvar.wait_timeout(guard, timeout);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    fn wake_fd(&self) -> libc::c_int {
        self.wake_fd
    }

    #[cfg(target_os = "linux")]
    #[inline]
    fn drain_wake_fd(&self) {
        if self.wake_fd >= 0 {
            let mut sink: u64 = 0;
            unsafe {
                while libc::read(
                    self.wake_fd,
                    &mut sink as *mut u64 as *mut libc::c_void,
                    std::mem::size_of::<u64>(),
                ) == std::mem::size_of::<u64>() as isize
                {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LatestFrameMailbox {
    fn drop(&mut self) {
        if self.wake_fd >= 0 {
            unsafe {
                let _ = libc::close(self.wake_fd);
            }
        }
    }
}

// ============================================================================
// 1. Cross-Platform In-Memory H.264 / HEVC -> YUV420P Decoder
// ============================================================================

pub enum MirrorVideoDecoder {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    LibAvCodec(LinuxAvCodecDecoder),
    #[cfg(target_os = "windows")]
    MediaFoundation(WindowsMfDecoder),
    FfmpegPipe(FfmpegYuvPipeDecoder),
}

impl MirrorVideoDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if let Some(dec) = LinuxAvCodecDecoder::new(codec) {
                info!(?codec, "Using in-memory libavcodec low-delay video decoder");
                return Some(Self::LibAvCodec(dec));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(dec) = WindowsMfDecoder::new(codec) {
                info!(?codec, "Using Windows Media Foundation IMFTransform low-latency video decoder");
                return Some(Self::MediaFoundation(dec));
            }
        }
        if let Some(pipe_dec) = FfmpegYuvPipeDecoder::new(codec) {
            info!(?codec, "Using background ffmpeg YUV420P pipe video decoder");
            return Some(Self::FfmpegPipe(pipe_dec));
        }
        None
    }

    pub fn decode_annex_b(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        self.decode_annex_b_opts(annex_b, true, out)
    }

    /// 解码单个 Annex-B 访问单元；当 `emit_yuv = false` 时仅推进解码器参考帧状态而不拷出 YUV 平面，
    /// 用于突发积压追赶时跳过中间过期 P 帧的大块内存分配与拷贝。
    pub fn decode_annex_b_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::LibAvCodec(dec) => dec.decode_opts(annex_b, emit_yuv, out),
            #[cfg(target_os = "windows")]
            Self::MediaFoundation(dec) => dec.decode_opts(annex_b, emit_yuv, out),
            Self::FfmpegPipe(dec) => dec.decode(annex_b, out),
        }
    }
}

/// Extract tightly-packed YUV420P planes from either 3-plane I420 (`YUV420P` / `YUVJ420P`)
/// or 2-plane `NV12` (`Y` + interleaved `UV`).
unsafe fn copy_avframe_to_yuv420p(
    width: u32,
    height: u32,
    format: i32,
    data: &[*mut u8; 8],
    linesize: &[i32; 8],
) -> Option<DecodedYuvFrame> {
    if width == 0 || height == 0 || data[0].is_null() {
        return None;
    }
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let cw = w / 2;
    let ch = h / 2;

    let y_stride = linesize[0] as usize;
    if y_stride < w {
        return None;
    }
    let mut y_plane = vec![0u8; w * h];
    for row in 0..h {
        let src = unsafe { std::slice::from_raw_parts(data[0].add(row * y_stride), w) };
        y_plane[row * w..(row + 1) * w].copy_from_slice(src);
    }

    let mut u_plane = vec![128u8; cw * ch];
    let mut v_plane = vec![128u8; cw * ch];

    // AV_PIX_FMT_NV12 == 23
    if format == 23 && !data[1].is_null() {
        let uv_stride = linesize[1] as usize;
        if uv_stride >= cw * 2 {
            for row in 0..ch {
                let src =
                    unsafe { std::slice::from_raw_parts(data[1].add(row * uv_stride), cw * 2) };
                let u_row = &mut u_plane[row * cw..(row + 1) * cw];
                let v_row = &mut v_plane[row * cw..(row + 1) * cw];
                for i in 0..cw {
                    u_row[i] = src[i * 2];
                    v_row[i] = src[i * 2 + 1];
                }
            }
        }
    } else if !data[1].is_null() && !data[2].is_null() {
        // AV_PIX_FMT_YUV420P (0) or AV_PIX_FMT_YUVJ420P (12)
        let u_stride = linesize[1] as usize;
        let v_stride = linesize[2] as usize;
        if u_stride >= cw && v_stride >= cw {
            for row in 0..ch {
                let u_src = unsafe { std::slice::from_raw_parts(data[1].add(row * u_stride), cw) };
                let v_src = unsafe { std::slice::from_raw_parts(data[2].add(row * v_stride), cw) };
                u_plane[row * cw..(row + 1) * cw].copy_from_slice(u_src);
                v_plane[row * cw..(row + 1) * cw].copy_from_slice(v_src);
            }
        }
    } else {
        return None;
    }

    Some(DecodedYuvFrame {
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
    })
}

// ----------------------------------------------------------------------------
// 1A. Linux Dynamic `libavcodec.so` In-Memory Decoder
// ----------------------------------------------------------------------------

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
struct AvFramePrefix {
    data: [*mut u8; 8],
    linesize: [libc::c_int; 8],
    extended_data: *mut *mut u8,
    width: libc::c_int,
    height: libc::c_int,
    nb_samples: libc::c_int,
    format: libc::c_int,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
struct AvPacketPrefix {
    buf: *mut libc::c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: libc::c_int,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct LinuxAvCodecDecoder {
    _avcodec_lib: *mut libc::c_void,
    _avutil_lib: *mut libc::c_void,
    ctx: *mut libc::c_void,
    pkt: *mut libc::c_void,
    frame: *mut libc::c_void,
    padded_buf: Vec<u8>,
    avcodec_send_packet: unsafe extern "C" fn(*mut libc::c_void, *const libc::c_void) -> libc::c_int,
    avcodec_receive_frame: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int,
    avcodec_flush_buffers: Option<unsafe extern "C" fn(*mut libc::c_void)>,
    avcodec_free_context: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_packet_free: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_frame_free: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_frame_unref: unsafe extern "C" fn(*mut libc::c_void),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe impl Send for LinuxAvCodecDecoder {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LinuxAvCodecDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        unsafe {
            let avcodec_candidates = [
                b"libavcodec.so.62\0".as_slice(),
                b"libavcodec.so.61\0".as_slice(),
                b"libavcodec.so.60\0".as_slice(),
                b"libavcodec.so.59\0".as_slice(),
                b"libavcodec.so.58\0".as_slice(),
                b"libavcodec.so\0".as_slice(),
                b"/opt/homebrew/lib/libavcodec.dylib\0".as_slice(),
                b"/usr/local/lib/libavcodec.dylib\0".as_slice(),
                b"libavcodec.dylib\0".as_slice(),
            ];
            let avutil_candidates = [
                b"libavutil.so.60\0".as_slice(),
                b"libavutil.so.59\0".as_slice(),
                b"libavutil.so.58\0".as_slice(),
                b"libavutil.so.57\0".as_slice(),
                b"libavutil.so.56\0".as_slice(),
                b"libavutil.so\0".as_slice(),
                b"/opt/homebrew/lib/libavutil.dylib\0".as_slice(),
                b"/usr/local/lib/libavutil.dylib\0".as_slice(),
                b"libavutil.dylib\0".as_slice(),
            ];

            let mut avutil_lib = std::ptr::null_mut();
            for cand in avutil_candidates {
                let handle = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY | libc::RTLD_GLOBAL);
                if !handle.is_null() {
                    avutil_lib = handle;
                    break;
                }
            }
            if avutil_lib.is_null() {
                return None;
            }

            let mut avcodec_lib = std::ptr::null_mut();
            for cand in avcodec_candidates {
                let handle = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY);
                if !handle.is_null() {
                    avcodec_lib = handle;
                    break;
                }
            }
            if avcodec_lib.is_null() {
                return None;
            }

            type FindDecoderFn = unsafe extern "C" fn(libc::c_int) -> *const libc::c_void;
            type AllocContext3Fn = unsafe extern "C" fn(*const libc::c_void) -> *mut libc::c_void;
            type Open2Fn = unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_void,
                *mut *mut libc::c_void,
            ) -> libc::c_int;
            type SendPacketFn =
                unsafe extern "C" fn(*mut libc::c_void, *const libc::c_void) -> libc::c_int;
            type ReceiveFrameFn =
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int;
            type FlushBuffersFn = unsafe extern "C" fn(*mut libc::c_void);
            type FreeContextFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type PacketAllocFn = unsafe extern "C" fn() -> *mut libc::c_void;
            type PacketFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type FrameAllocFn = unsafe extern "C" fn() -> *mut libc::c_void;
            type FrameFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type FrameUnrefFn = unsafe extern "C" fn(*mut libc::c_void);
            type DictSetFn = unsafe extern "C" fn(
                *mut *mut libc::c_void,
                *const libc::c_char,
                *const libc::c_char,
                libc::c_int,
            ) -> libc::c_int;
            type DictFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);

            let find_decoder: FindDecoderFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_find_decoder\0".as_ptr() as _));
            let alloc_context3: AllocContext3Fn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_alloc_context3\0".as_ptr() as _));
            let open2: Open2Fn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_open2\0".as_ptr() as _));
            let avcodec_send_packet: SendPacketFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_send_packet\0".as_ptr() as _));
            let avcodec_receive_frame: ReceiveFrameFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_receive_frame\0".as_ptr() as _));
            let flush_buffers_sym =
                libc::dlsym(avcodec_lib, b"avcodec_flush_buffers\0".as_ptr() as _);
            let avcodec_flush_buffers: Option<FlushBuffersFn> = if flush_buffers_sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(flush_buffers_sym))
            };
            let avcodec_free_context: FreeContextFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"avcodec_free_context\0".as_ptr() as _));
            let packet_alloc: PacketAllocFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"av_packet_alloc\0".as_ptr() as _));
            let av_packet_free: PacketFreeFn =
                std::mem::transmute(libc::dlsym(avcodec_lib, b"av_packet_free\0".as_ptr() as _));

            let frame_alloc: FrameAllocFn =
                std::mem::transmute(libc::dlsym(avutil_lib, b"av_frame_alloc\0".as_ptr() as _));
            let av_frame_free: FrameFreeFn =
                std::mem::transmute(libc::dlsym(avutil_lib, b"av_frame_free\0".as_ptr() as _));
            let av_frame_unref: FrameUnrefFn =
                std::mem::transmute(libc::dlsym(avutil_lib, b"av_frame_unref\0".as_ptr() as _));
            let dict_set: DictSetFn =
                std::mem::transmute(libc::dlsym(avutil_lib, b"av_dict_set\0".as_ptr() as _));
            let dict_free: DictFreeFn =
                std::mem::transmute(libc::dlsym(avutil_lib, b"av_dict_free\0".as_ptr() as _));

            if (find_decoder as *const ()).is_null()
                || (alloc_context3 as *const ()).is_null()
                || (open2 as *const ()).is_null()
                || (avcodec_send_packet as *const ()).is_null()
                || (avcodec_receive_frame as *const ()).is_null()
                || (avcodec_free_context as *const ()).is_null()
                || (packet_alloc as *const ()).is_null()
                || (av_packet_free as *const ()).is_null()
                || (frame_alloc as *const ()).is_null()
                || (av_frame_free as *const ()).is_null()
                || (av_frame_unref as *const ()).is_null()
            {
                return None;
            }

            // AV_CODEC_ID_H264 = 27, AV_CODEC_ID_HEVC = 173
            let codec_id = match codec {
                VideoCodec::H264 => 27,
                VideoCodec::Hevc => 173,
            };
            let av_codec = find_decoder(codec_id);
            if av_codec.is_null() {
                return None;
            }
            let ctx = alloc_context3(av_codec);
            if ctx.is_null() {
                return None;
            }

            let mut opts: *mut libc::c_void = std::ptr::null_mut();
            if !(dict_set as *const ()).is_null() {
                dict_set(
                    &mut opts,
                    b"flags\0".as_ptr() as _,
                    b"+low_delay\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"flags2\0".as_ptr() as _,
                    b"+fast\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"err_recognition\0".as_ptr() as _,
                    b"explode\0".as_ptr() as _,
                    0,
                );
                // 仅启用零帧缓冲的条带级并行（FF_THREAD_SLICE），禁用会产生多帧流水线延迟的帧级并行（FF_THREAD_FRAME）。
                dict_set(
                    &mut opts,
                    b"thread_type\0".as_ptr() as _,
                    b"slice\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"threads\0".as_ptr() as _,
                    b"4\0".as_ptr() as _,
                    0,
                );
            }

            let open_res = open2(ctx, av_codec, &mut opts);
            if !(dict_free as *const ()).is_null() && !opts.is_null() {
                dict_free(&mut opts);
            }
            if open_res < 0 {
                let mut ctx_mut = ctx;
                avcodec_free_context(&mut ctx_mut);
                return None;
            }

            let pkt = packet_alloc();
            let frame = frame_alloc();
            if pkt.is_null() || frame.is_null() {
                if !pkt.is_null() {
                    let mut p = pkt;
                    av_packet_free(&mut p);
                }
                if !frame.is_null() {
                    let mut f = frame;
                    av_frame_free(&mut f);
                }
                let mut c = ctx;
                avcodec_free_context(&mut c);
                return None;
            }

            Some(Self {
                _avcodec_lib: avcodec_lib,
                _avutil_lib: avutil_lib,
                ctx,
                pkt,
                frame,
                padded_buf: Vec::with_capacity(256 * 1024),
                avcodec_send_packet,
                avcodec_receive_frame,
                avcodec_flush_buffers,
                avcodec_free_context,
                av_packet_free,
                av_frame_free,
                av_frame_unref,
            })
        }
    }

    pub fn decode(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        self.decode_opts(annex_b, true, out)
    }

    pub fn decode_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        if annex_b.is_empty() {
            return true;
        }
        // AV_INPUT_BUFFER_PADDING_SIZE = 64
        self.padded_buf.clear();
        self.padded_buf.reserve(annex_b.len() + 64);
        self.padded_buf.extend_from_slice(annex_b);
        self.padded_buf.resize(annex_b.len() + 64, 0);

        unsafe {
            let pkt_prefix = &mut *(self.pkt as *mut AvPacketPrefix);
            pkt_prefix.data = self.padded_buf.as_mut_ptr();
            pkt_prefix.size = annex_b.len() as libc::c_int;

            let send_rc = (self.avcodec_send_packet)(self.ctx, self.pkt);
            pkt_prefix.data = std::ptr::null_mut();
            pkt_prefix.size = 0;

            if send_rc < 0 {
                debug!(send_rc, "avcodec_send_packet rejected Annex-B AU; flushing decoder");
                if let Some(flush_fn) = self.avcodec_flush_buffers {
                    flush_fn(self.ctx);
                }
                return false;
            }

            let mut any_error = false;
            loop {
                let recv_rc = (self.avcodec_receive_frame)(self.ctx, self.frame);
                if recv_rc != 0 {
                    // -EAGAIN (-11) 或 AVERROR_EOF (-541478725) 表示就绪帧已全部取出
                    if recv_rc != -libc::EAGAIN && recv_rc != -541478725 {
                        any_error = true;
                    }
                    break;
                }
                if emit_yuv {
                    let f = &*(self.frame as *const AvFramePrefix);
                    if let Some(yuv) = copy_avframe_to_yuv420p(
                        f.width.max(0) as u32,
                        f.height.max(0) as u32,
                        f.format,
                        &f.data,
                        &f.linesize,
                    ) {
                        out.push(yuv);
                    }
                }
                (self.av_frame_unref)(self.frame);
            }
            if any_error {
                out.clear();
                if let Some(flush_fn) = self.avcodec_flush_buffers {
                    flush_fn(self.ctx);
                }
                return false;
            }
            true
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxAvCodecDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                (self.av_frame_free)(&mut self.frame);
            }
            if !self.pkt.is_null() {
                (self.av_packet_free)(&mut self.pkt);
            }
            if !self.ctx.is_null() {
                (self.avcodec_free_context)(&mut self.ctx);
            }
        }
    }
}

// ----------------------------------------------------------------------------
// 1B. Windows Native Media Foundation (`IMFTransform`) Decoder
// ----------------------------------------------------------------------------

#[cfg(target_os = "windows")]
pub struct WindowsMfDecoder {
    transform: windows::Win32::Media::MediaFoundation::IMFTransform,
    out_width: u32,
    out_height: u32,
    out_is_nv12: bool,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WindowsMfDecoder {}

#[cfg(target_os = "windows")]
impl WindowsMfDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use windows::core::GUID;
        use windows::Win32::Media::MediaFoundation::{
            CLSID_MSH264DecoderMFT, IMFMediaType, IMFTransform, MFCreateMediaType, MFStartup,
            MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_IYUV,
            MFVideoFormat_NV12, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFSTARTUP_NOSOCKET, MF_API_VERSION,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup((2 << 16) | MF_API_VERSION, MFSTARTUP_NOSOCKET).ok()?;

            // CLSID_CMSH265DecoderMFT: {420A51A3-D605-430C-B4FC-45274FA6C562}
            const CLSID_CMSH265_DECODER_MFT: GUID =
                GUID::from_u128(0x420a51a3_d605_430c_b4fc_45274fa6c562);
            // CODECAPI_AVLowLatencyMode: {9C27891A-ED7A-40E1-88E8-B22727A024EE}
            const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
                GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

            let clsid = match codec {
                VideoCodec::H264 => CLSID_MSH264DecoderMFT,
                VideoCodec::Hevc => CLSID_CMSH265_DECODER_MFT,
            };

            let transform: IMFTransform =
                CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER).ok()?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
            }

            let input_type: IMFMediaType = MFCreateMediaType().ok()?;
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            let subtype = match codec {
                VideoCodec::H264 => MFVideoFormat_H264,
                VideoCodec::Hevc => MFVideoFormat_HEVC,
            };
            input_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok()?;
            transform.SetInputType(0, &input_type, 0).ok()?;

            let mut dec = Self {
                transform,
                out_width: 1080,
                out_height: 2400,
                out_is_nv12: true,
            };
            let _ = dec.negotiate_output_type();
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            let _ = (MFVideoFormat_IYUV, MFVideoFormat_NV12);
            Some(dec)
        }
    }

    unsafe fn negotiate_output_type(&mut self) -> Option<()> {
        use windows::Win32::Media::MediaFoundation::{
            MFVideoFormat_IYUV, MFVideoFormat_NV12, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
        };

        let mut idx = 0u32;
        while let Ok(out_type) = unsafe { self.transform.GetOutputAvailableType(0, idx) } {
            idx += 1;
            if let Ok(sub) = unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) } {
                if sub == MFVideoFormat_IYUV || sub == MFVideoFormat_NV12 {
                    if unsafe { self.transform.SetOutputType(0, &out_type, 0) }.is_ok() {
                        self.out_is_nv12 = sub == MFVideoFormat_NV12;
                        if let Ok(packed_size) = unsafe { out_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
                            let w = (packed_size >> 32) as u32;
                            let h = (packed_size & 0xFFFF_FFFF) as u32;
                            if w > 0 && h > 0 {
                                self.out_width = w;
                                self.out_height = h;
                            }
                        }
                        return Some(());
                    }
                }
            }
        }
        None
    }

    pub fn decode(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        self.decode_opts(annex_b, true, out)
    }

    pub fn decode_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaBuffer, IMFSample, MFCreateMemoryBuffer, MFCreateSample,
            MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
            MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        };

        if annex_b.is_empty() {
            return true;
        }
        unsafe {
            let Ok(in_buf): Result<IMFMediaBuffer, _> = MFCreateMemoryBuffer(annex_b.len() as u32)
            else {
                return false;
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            if in_buf.Lock(&mut ptr, None, None).is_ok() && !ptr.is_null() {
                std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
                let _ = in_buf.Unlock();
                let _ = in_buf.SetCurrentLength(annex_b.len() as u32);
            }
            let Ok(in_sample): Result<IMFSample, _> = MFCreateSample() else {
                return false;
            };
            let _ = in_sample.AddBuffer(&in_buf);
            if self.transform.ProcessInput(0, &in_sample, 0).is_err() {
                return false;
            }

            loop {
                let Ok(stream_info) = self.transform.GetOutputStreamInfo(0) else {
                    break;
                };
                let provides_samples =
                    (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

                let out_sample = if !provides_samples {
                    let alloc_size = stream_info
                        .cbSize
                        .max(self.out_width * self.out_height * 3 / 2)
                        .max(1080 * 2400 * 3 / 2);
                    let Ok(buf) = MFCreateMemoryBuffer(alloc_size) else {
                        break;
                    };
                    let Ok(samp) = MFCreateSample() else {
                        break;
                    };
                    let _ = samp.AddBuffer(&buf);
                    Some(samp)
                } else {
                    None
                };

                let mut output_buffer = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(out_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self
                    .transform
                    .ProcessOutput(0, &mut output_buffer, &mut status);

                let sample_opt = ManuallyDrop::take(&mut output_buffer[0].pSample);
                let _events_opt = ManuallyDrop::take(&mut output_buffer[0].pEvents);

                if let Err(err) = res {
                    if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                        let _ = self.negotiate_output_type();
                        continue;
                    }
                    if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                        break;
                    }
                    break;
                }

                if let Some(sample) = sample_opt.filter(|_| emit_yuv) {
                    if let Ok(contig) = sample.ConvertToContiguousBuffer() {
                        let mut raw_ptr: *mut u8 = std::ptr::null_mut();
                        let mut cur_len: u32 = 0;
                        if contig.Lock(&mut raw_ptr, None, Some(&mut cur_len)).is_ok()
                            && !raw_ptr.is_null()
                        {
                            let w = (self.out_width & !1) as usize;
                            let h = (self.out_height & !1) as usize;
                            let expected = w * h * 3 / 2;
                            if w > 0 && h > 0 && (cur_len as usize) >= expected {
                                let slice = std::slice::from_raw_parts(raw_ptr, expected);
                                let y_plane = slice[0..w * h].to_vec();
                                let cw = w / 2;
                                let ch = h / 2;
                                let mut u_plane = vec![0u8; cw * ch];
                                let mut v_plane = vec![0u8; cw * ch];
                                if self.out_is_nv12 {
                                    let uv = &slice[w * h.. expected];
                                    for i in 0..(cw * ch) {
                                        u_plane[i] = uv[i * 2];
                                        v_plane[i] = uv[i * 2 + 1];
                                    }
                                } else {
                                    u_plane.copy_from_slice(&slice[w * h..w * h + cw * ch]);
                                    v_plane.copy_from_slice(&slice[w * h + cw * ch..expected]);
                                }
                                out.push(DecodedYuvFrame {
                                    width: w as u32,
                                    height: h as u32,
                                    y_plane,
                                    u_plane,
                                    v_plane,
                                });
                            }
                            let _ = contig.Unlock();
                        }
                    }
                }
            }
            true
        }
    }
}

// ----------------------------------------------------------------------------
// 1C. Universal Background `ffmpeg` YUV420P Pipe Fallback Decoder
// ----------------------------------------------------------------------------

pub struct FfmpegYuvPipeDecoder {
    codec: VideoCodec,
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: std::sync::mpsc::Receiver<DecodedYuvFrame>,
}

impl FfmpegYuvPipeDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let codec_fmt = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
        };
        let out_w = 540u32;
        let out_h = 1200u32;
        let size_arg = format!("{out_w}x{out_h}");

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-loglevel",
            "error",
            "-flags",
            "low_delay",
            "-err_recognition",
            "explode",
            "-fflags",
            "nobuffer+fastseek+flush_packets+discardcorrupt",
            "-probesize",
            "4096",
            "-analyzeduration",
            "0",
            "-threads",
            "1",
            "-f",
            codec_fmt,
            "-i",
            "pipe:0",
            "-an",
            "-fps_mode",
            "passthrough",
            "-s",
            &size_arg,
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take()?;

        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        std::thread::Builder::new()
            .name("mirror-ffmpeg-yuv-reader".into())
            .spawn(move || {
                let y_len = (out_w * out_h) as usize;
                let uv_len = ((out_w / 2) * (out_h / 2)) as usize;
                let total_len = y_len + uv_len * 2;
                let mut buf = vec![0u8; total_len];
                while stdout.read_exact(&mut buf).is_ok() {
                    let frame = DecodedYuvFrame {
                        width: out_w,
                        height: out_h,
                        y_plane: buf[0..y_len].to_vec(),
                        u_plane: buf[y_len..y_len + uv_len].to_vec(),
                        v_plane: buf[y_len + uv_len..total_len].to_vec(),
                    };
                    let _ = tx.try_send(frame);
                }
            })
            .ok()?;

        Some(Self {
            codec,
            child,
            stdin,
            rx,
        })
    }

    pub fn decode(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        use std::io::Write;
        const ZERO_PAD: [u8; 1024] = [0u8; 1024];
        let aud: &[u8] = match self.codec {
            VideoCodec::H264 => &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0],
            VideoCodec::Hevc => &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50],
        };
        if let Some(stdin) = self.stdin.as_mut() {
            if stdin.write_all(annex_b).is_err() {
                return false;
            }
            if !annex_b.ends_with(aud) && stdin.write_all(aud).is_err() {
                return false;
            }
            // 追加 1024B 零填充以立即冲刷 `libavformat/rawdec.c` 与裸流解析器，避免当前帧滞留到下一帧到达。
            if stdin.write_all(&ZERO_PAD).is_err() {
                return false;
            }
            let _ = stdin.flush();
        }
        while let Ok(frame) = self.rx.try_recv() {
            out.push(frame);
        }
        if out.is_empty() {
            if let Ok(frame) = self.rx.recv_timeout(Duration::from_millis(3)) {
                out.push(frame);
            }
        }
        true
    }
}

impl Drop for FfmpegYuvPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ============================================================================
// 2. `wgpu` YUV420P + Vector Navigation Bar Shader & Renderer
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct MirrorUniforms {
    win_width: f32,
    win_height: f32,
    bar_height: f32,
    has_video: u32,
    video_rect: [f32; 4],   // [x0, y0, width, height] in physical window pixels
    corner_radii: [f32; 4], // [top_left, top_right, bottom_left, bottom_right] in physical window pixels
    hover_id: i32,          // -1 = 无；0..2 = 底部导航键（菜单/主页/返回）；10..12 = 窗口控制；20 = 刷新；21 = 置顶；22 = 声音
    pressed_id: i32,
    is_srgb_surface: u32,
    is_pinned: u32,
    chrome_anim: f32,     // 0.0 = fully retracted/hidden, 1.0 = fully slid out/visible
    is_audio_on: u32,     // 1 = 电脑端播放投屏声音，0 = 手机扬声器播放
    _pad: [u32; 2],
}

const MIRROR_WGSL_SHADER: &str = r#"
struct Uniforms {
    win_width: f32,
    win_height: f32,
    bar_height: f32,
    has_video: u32,
    video_rect: vec4<f32>,
    corner_radii: vec4<f32>,
    hover_id: i32,
    pressed_id: i32,
    is_srgb_surface: u32,
    is_pinned: u32,
    chrome_anim: f32,
    is_audio_on: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var uv = vec2<f32>(f32((vid << 1u) & 2u), f32(vid & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    out.uv = uv;
    return out;
}

fn sd_rounded_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r, r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - r;
}

fn sd_rounded_box4(p: vec2<f32>, b: vec2<f32>, r: vec4<f32>) -> f32 {
    let rx = select(r.x, r.y, p.x > 0.0);
    let rw = select(r.z, r.w, p.x > 0.0);
    let rad = select(rx, rw, p.y > 0.0);
    let q = abs(p) - b + vec2<f32>(rad, rad);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - rad;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    return pow(max(c, vec3<f32>(0.0)), vec3<f32>(2.2));
}

fn format_shell_pixel_anim(srgb: vec3<f32>, outer_d: f32, anim_alpha: f32) -> vec4<f32> {
    if (outer_d > 0.9 || anim_alpha <= 0.001) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let outer_alpha = (1.0 - smoothstep(-0.75, 0.75, outer_d)) * clamp(anim_alpha, 0.0, 1.0);
    // Subtle 1px outer border (#C8C8C8) along the outer rounded window edge
    let border_mix = smoothstep(-1.5, -0.35, outer_d);
    let bordered_srgb = mix(srgb, vec3<f32>(0.78, 0.78, 0.79), border_mix * 0.75);
    var linear_or_srgb = bordered_srgb;
    if (u.is_srgb_surface != 0u) {
        linear_or_srgb = srgb_to_linear(bordered_srgb);
    }
    return vec4<f32>(linear_or_srgb * outer_alpha, outer_alpha);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let px = in.uv.x * u.win_width;
    let py = in.uv.y * u.win_height;
    let s = clamp(u.bar_height / 42.0, 1.0, 2.2);
    let is_pinned = u.is_pinned != 0u;
    let pos = clamp(u.chrome_anim, 0.0, 1.0);
    let ease_alpha = smoothstep(0.02, 0.92, pos);
    let slide_px = (1.0 - pos) * (u.bar_height * 0.58);

    let vx0 = u.video_rect.x;
    let vy0 = u.video_rect.y;
    let vw = max(1.0, u.video_rect.z);
    let vh = max(1.0, u.video_rect.w);

    // Outer shell tightly wraps `video_rect` + top/bottom bars so there is never detached dead space
    let sx0 = max(0.0, vx0 - 2.0);
    let sx1 = min(u.win_width, vx0 + vw + 2.0);
    let sw = max(1.0, sx1 - sx0);
    let sy0 = max(0.0, vy0 - u.bar_height);
    let sy1 = min(u.win_height, vy0 + vh + u.bar_height);
    let sh = max(1.0, sy1 - sy0);
    let shell_center = vec2<f32>(sx0 + sw * 0.5, sy0 + sh * 0.5);

    let outer_r = clamp(min(sw, sh) * 0.055, 18.0, 38.0);
    // Shift the top/bottom outer shell boundary inward by `slide_px` so the bars physically slide out/in
    let py_shell = select(py + slide_px, py - slide_px, py < shell_center.y);
    let outer_d = sd_rounded_box(
        vec2<f32>(px, py_shell) - shell_center,
        vec2<f32>(sw * 0.5 - 1.0, sh * 0.5 - 1.0),
        outer_r,
    );

    // Light silver-gray shell matching Xiaomi MiPlay desktop window (#EDEDED)
    let shell_bg = vec3<f32>(0.929, 0.929, 0.929);
    var col = shell_bg;

    // 1. Top Header Bar (Anchored directly above `video_rect`: `sy0 .. vy0`)
    if (py < vy0) {
        let top_py = (py - sy0) - slide_px;
        if (py < sy0 || px < sx0 || px > sx1 || ease_alpha <= 0.002 || top_py < 0.0 || outer_d > 0.9) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let cy = (vy0 - sy0) * 0.52;
        // Left Icon 21: Pushpin (Always-on-Top toggle, tilted 45 degrees)
        let c_pin = vec2<f32>(sx0 + 24.0 * s, cy);
        let rel_pin0 = (vec2<f32>(px, top_py) - c_pin) / s;
        if (abs(rel_pin0.x) < 16.0 && abs(rel_pin0.y) < 14.0) {
            if (u.hover_id == 21 || u.pressed_id == 21 || is_pinned) {
                let pill = sd_rounded_box(rel_pin0, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    col = select(vec3<f32>(0.85, 0.85, 0.85), vec3<f32>(0.80, 0.85, 0.94), is_pinned);
                }
            }
            let k = 0.70710678;
            let rp = vec2<f32>(rel_pin0.x * k + rel_pin0.y * k, -rel_pin0.x * k + rel_pin0.y * k);
            let d_head = sd_segment(rp, vec2<f32>(-3.6, -5.8), vec2<f32>(3.6, -5.8)) - 0.75;
            let d_left = sd_segment(rp, vec2<f32>(-2.4, -5.8), vec2<f32>(-3.4, 1.0)) - 0.7;
            let d_right = sd_segment(rp, vec2<f32>(2.4, -5.8), vec2<f32>(3.4, 1.0)) - 0.7;
            let d_base = sd_segment(rp, vec2<f32>(-4.8, 1.0), vec2<f32>(4.8, 1.0)) - 0.75;
            let d_needle = sd_segment(rp, vec2<f32>(0.0, 1.0), vec2<f32>(0.0, 7.2)) - 0.75;
            let d_pin = min(min(min(d_head, d_left), min(d_right, d_base)), d_needle);
            let a_pin = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_pin);
            var pin_c = vec3<f32>(0.24, 0.24, 0.26);
            if (is_pinned) {
                pin_c = vec3<f32>(0.08, 0.38, 0.88);
            }
            col = mix(col, pin_c, a_pin);
        }

        // Left Icon 20: Overlapping rounded squares (Refresh IDR / Multi-window icon)
        let c_sq = vec2<f32>(sx0 + 58.0 * s, cy);
        let rel_sq = (vec2<f32>(px, top_py) - c_sq) / s;
        if (abs(rel_sq.x) < 16.0 && abs(rel_sq.y) < 14.0) {
            if (u.hover_id == 20 || u.pressed_id == 20) {
                let pill = sd_rounded_box(rel_sq, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    col = vec3<f32>(0.85, 0.85, 0.85);
                }
            }
            let front_box = sd_rounded_box(rel_sq - vec2<f32>(-1.8, 1.8), vec2<f32>(5.6, 5.6), 2.0);
            let front_stroke = abs(front_box) - 0.75;
            let back_box = sd_rounded_box(rel_sq - vec2<f32>(2.2, -2.2), vec2<f32>(5.4, 5.4), 2.0);
            let back_stroke = max(abs(back_box) - 0.75, -front_box - 0.8);
            let d_icon = min(front_stroke, back_stroke);
            let a_icon = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_icon);
            let icon_c = select(vec3<f32>(0.42, 0.42, 0.45), vec3<f32>(0.18, 0.18, 0.20), u.hover_id == 20);
            col = mix(col, icon_c, a_icon);
        }

        // Left Icon 22: Speaker / Audio Routing Toggle (电脑发声 <-> 手机发声)
        let is_audio_on = u.is_audio_on != 0u;
        let c_spk = vec2<f32>(sx0 + 92.0 * s, cy);
        let rel_spk = (vec2<f32>(px, top_py) - c_spk) / s;
        if (abs(rel_spk.x) < 16.0 && abs(rel_spk.y) < 14.0) {
            if (u.hover_id == 22 || u.pressed_id == 22 || is_audio_on) {
                let pill = sd_rounded_box(rel_spk, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    if (is_audio_on) {
                        col = select(vec3<f32>(0.83, 0.88, 0.96), vec3<f32>(0.78, 0.84, 0.94), u.hover_id == 22);
                    } else {
                        col = vec3<f32>(0.85, 0.85, 0.85);
                    }
                }
            }
            // 扬声器箱体 + 锥盆轮廓
            let d_box = abs(sd_rounded_box(rel_spk - vec2<f32>(-5.0, 0.0), vec2<f32>(1.8, 2.5), 0.6)) - 0.72;
            let d_cone_t = sd_segment(rel_spk, vec2<f32>(-3.4, -2.3), vec2<f32>(0.4, -5.2)) - 0.72;
            let d_cone_b = sd_segment(rel_spk, vec2<f32>(-3.4, 2.3), vec2<f32>(0.4, 5.2)) - 0.72;
            let d_cone_r = sd_segment(rel_spk, vec2<f32>(0.4, -5.2), vec2<f32>(0.4, 5.2)) - 0.72;
            var d_spk = min(min(d_box, d_cone_t), min(d_cone_b, d_cone_r));
            if (is_audio_on) {
                let arc_c = rel_spk - vec2<f32>(0.2, 0.0);
                let r1 = length(arc_c);
                var d_w1 = 99.0;
                if (arc_c.x > 1.0 && abs(arc_c.y) < 3.1) {
                    d_w1 = abs(r1 - 3.6) - 0.68;
                }
                var d_w2 = 99.0;
                if (arc_c.x > 1.8 && abs(arc_c.y) < 5.2) {
                    d_w2 = abs(r1 - 6.2) - 0.68;
                }
                d_spk = min(d_spk, min(d_w1, d_w2));
            } else {
                let d_x1 = sd_segment(rel_spk, vec2<f32>(2.8, -2.5), vec2<f32>(6.8, 2.5)) - 0.72;
                let d_x2 = sd_segment(rel_spk, vec2<f32>(2.8, 2.5), vec2<f32>(6.8, -2.5)) - 0.72;
                d_spk = min(d_spk, min(d_x1, d_x2));
            }
            let a_spk = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_spk);
            var spk_c = vec3<f32>(0.44, 0.44, 0.47);
            if (is_audio_on) {
                spk_c = vec3<f32>(0.08, 0.38, 0.88);
            } else if (u.hover_id == 22) {
                spk_c = vec3<f32>(0.20, 0.20, 0.22);
            }
            col = mix(col, spk_c, a_spk);
        }

        // Right Linux Standard Window Controls: Minimize (11), Maximize/Zoom (12), Close (10)
        let r_btn = 11.5 * s;

        // Button 11: Minimize ('─')
        let c_min = vec2<f32>(sx1 - 92.0 * s, cy);
        let d_min = length(vec2<f32>(px, top_py) - c_min) - r_btn;
        if (d_min < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            if (u.pressed_id == 11) {
                btn_bg = vec3<f32>(0.78, 0.78, 0.78);
            } else if (u.hover_id == 11) {
                btn_bg = vec3<f32>(0.83, 0.83, 0.83);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_min));
            let rel = (vec2<f32>(px, top_py) - c_min) / s;
            let m_d = sd_segment(rel, vec2<f32>(-4.2, 1.0), vec2<f32>(4.2, 1.0)) - 0.8;
            let m_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, m_d);
            col = mix(col, vec3<f32>(0.18, 0.18, 0.20), m_a);
        }

        // Button 12: Maximize / Zoom ('□')
        let c_max = vec2<f32>(sx1 - 58.0 * s, cy);
        let d_max = length(vec2<f32>(px, top_py) - c_max) - r_btn;
        if (d_max < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            if (u.pressed_id == 12) {
                btn_bg = vec3<f32>(0.78, 0.78, 0.78);
            } else if (u.hover_id == 12) {
                btn_bg = vec3<f32>(0.83, 0.83, 0.83);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_max));
            let rel = (vec2<f32>(px, top_py) - c_max) / s;
            let b_d = abs(sd_rounded_box(rel, vec2<f32>(3.8, 3.8), 0.8)) - 0.75;
            let b_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, b_d);
            col = mix(col, vec3<f32>(0.18, 0.18, 0.20), b_a);
        }

        // Button 10: Close ('×')
        let c_cls = vec2<f32>(sx1 - 24.0 * s, cy);
        let d_cls = length(vec2<f32>(px, top_py) - c_cls) - r_btn;
        if (d_cls < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            var fg_col = vec3<f32>(0.18, 0.18, 0.20);
            if (u.pressed_id == 10) {
                btn_bg = vec3<f32>(0.78, 0.20, 0.20);
                fg_col = vec3<f32>(1.0, 1.0, 1.0);
            } else if (u.hover_id == 10) {
                btn_bg = vec3<f32>(0.898, 0.224, 0.208);
                fg_col = vec3<f32>(1.0, 1.0, 1.0);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_cls));
            let rel = (vec2<f32>(px, top_py) - c_cls) / s;
            let x_d = min(
                sd_segment(rel, vec2<f32>(-3.6, -3.6), vec2<f32>(3.6, 3.6)),
                sd_segment(rel, vec2<f32>(-3.6, 3.6), vec2<f32>(3.6, -3.6))
            ) - 0.8;
            let x_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, x_d);
            col = mix(col, fg_col, x_a);
        }

        return format_shell_pixel_anim(col, outer_d, ease_alpha);
    }

    // 2. Bottom Android Navigation Bar (Anchored directly below `video_rect`: `vy0 + vh .. sy1`)
    let bottom_y0 = vy0 + vh;
    if (py >= bottom_y0) {
        let bot_py = py + slide_px;
        if (py > sy1 || px < sx0 || px > sx1 || ease_alpha <= 0.002 || bot_py >= sy1 || outer_d > 0.9) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let local_y = bot_py - bottom_y0;
        let third_w = sw / 3.0;
        let btn_idx = i32(clamp(floor((px - sx0) / third_w), 0.0, 2.0));
        let btn_cx = sx0 + (f32(btn_idx) + 0.5) * third_w;
        let btn_cy = (sy1 - bottom_y0) * 0.5;
        let rel = (vec2<f32>(px - btn_cx, local_y - btn_cy)) / s;

        // Subtle pill hover / press feedback on light bar
        let pill_d = sd_rounded_box(rel, vec2<f32>(min((third_w / s) * 0.36, 48.0), 14.0), 7.0);
        if (pill_d < 0.0) {
            if (u.pressed_id == btn_idx) {
                col = vec3<f32>(0.82, 0.82, 0.82);
            } else if (u.hover_id == btn_idx) {
                col = vec3<f32>(0.875, 0.875, 0.875);
            }
        }

        var icon_d = 100.0;
        if (btn_idx == 0) {
            // Left: '≡' Three horizontal lines (Menu / Recents)
            let l1 = sd_segment(rel, vec2<f32>(-6.2, -4.6), vec2<f32>(6.2, -4.6)) - 0.85;
            let l2 = sd_segment(rel, vec2<f32>(-6.2, 0.0), vec2<f32>(6.2, 0.0)) - 0.85;
            let l3 = sd_segment(rel, vec2<f32>(-6.2, 4.6), vec2<f32>(6.2, 4.6)) - 0.85;
            icon_d = min(min(l1, l2), l3);
        } else if (btn_idx == 1) {
            // Center: '▢' Rounded square (Home)
            icon_d = abs(sd_rounded_box(rel, vec2<f32>(6.0, 6.0), 2.2)) - 0.9;
        } else {
            // Right: '<' Left chevron (Back)
            let d1 = sd_segment(rel, vec2<f32>(3.2, -6.0), vec2<f32>(-3.2, 0.0)) - 0.9;
            let d2 = sd_segment(rel, vec2<f32>(-3.2, 0.0), vec2<f32>(3.2, 6.0)) - 0.9;
            icon_d = min(d1, d2);
        }

        let icon_alpha = 1.0 - smoothstep(-0.45 / s, 0.55 / s, icon_d);
        let icon_col = vec3<f32>(0.20, 0.20, 0.22);
        col = mix(col, icon_col, icon_alpha);
        return format_shell_pixel_anim(col, outer_d, ease_alpha);
    }

    // 3. Middle Phone Display Area with Xiaomi Device Rounded Corners
    let screen_center = vec2<f32>(vx0 + vw * 0.5, vy0 + vh * 0.5);
    let screen_d = sd_rounded_box4(
        vec2<f32>(px, py) - screen_center,
        vec2<f32>(vw * 0.5, vh * 0.5),
        u.corner_radii,
    );

    if (screen_d > 1.8) {
        if (ease_alpha > 0.002 && outer_d <= 0.9) {
            return format_shell_pixel_anim(shell_bg, outer_d, ease_alpha);
        }
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }

    var screen_rgb = vec3<f32>(0.08, 0.09, 0.11);
    if (u.has_video == 0u) {
        let ph_half = select(vec2<f32>(36.0 * s, 64.0 * s), vec2<f32>(64.0 * s, 36.0 * s), vw > vh);
        let d = abs(sd_rounded_box(vec2<f32>(px, py) - screen_center, ph_half, 8.0 * s)) - 1.5;
        let a = 1.0 - smoothstep(-0.5, 0.8, d);
        screen_rgb = mix(vec3<f32>(0.09, 0.10, 0.12), vec3<f32>(0.32, 0.36, 0.44), a);
    } else {
        let v_uv = clamp(vec2<f32>((px - vx0) / vw, (py - vy0) / vh), vec2<f32>(0.0), vec2<f32>(1.0));
        let y_raw = textureSampleLevel(tex_y, samp, v_uv, 0.0).r;
        let u_raw = textureSampleLevel(tex_u, samp, v_uv, 0.0).r - 0.5;
        let v_raw = textureSampleLevel(tex_v, samp, v_uv, 0.0).r - 0.5;

        // BT.709 YUV420P -> sRGB conversion
        let y_val = max(0.0, (y_raw - 0.062745) * 1.164384);
        let r = y_val + 1.792741 * v_raw;
        let g = y_val - 0.213249 * u_raw - 0.532909 * v_raw;
        let b = y_val + 2.112402 * u_raw;
        screen_rgb = clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    let bezel_col = vec3<f32>(0.83, 0.83, 0.83);
    let inner_edge = smoothstep(-0.7, 0.5, screen_d);
    let with_bezel = mix(screen_rgb, bezel_col, inner_edge);

    let outer_edge = smoothstep(0.5, 1.6, screen_d);
    let screen_alpha = 1.0 - outer_edge;
    let spandrel_alpha = clamp((1.0 - smoothstep(-0.75, 0.75, outer_d)) * ease_alpha, 0.0, 1.0);
    let final_alpha = mix(screen_alpha, spandrel_alpha, outer_edge);
    let final_srgb = mix(with_bezel, shell_bg, outer_edge * ease_alpha);
    var c = final_srgb;
    if (u.is_srgb_surface != 0u) {
        c = srgb_to_linear(final_srgb);
    }
    return vec4<f32>(c * final_alpha, final_alpha);
}
"#;

struct WgpuMirrorRenderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    tex_width: u32,
    tex_height: u32,
    tex_y: wgpu::Texture,
    tex_u: wgpu::Texture,
    tex_v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    has_video: bool,
    is_srgb_surface: bool,
    source_ip: String,
    video_aspect: f32,
    last_corner_radii: [f32; 4],
    hover_id: i32,
    pressed_id: i32,
    is_pinned: bool,
    last_audio_on: bool,
    chrome_anim: f32,
}

impl WgpuMirrorRenderer {
    unsafe fn new(
        raw_display: raw_window_handle::RawDisplayHandle,
        raw_window: raw_window_handle::RawWindowHandle,
        win_width: u32,
        win_height: u32,
    ) -> anyhow::Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::GL,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });

        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(raw_display),
            raw_window_handle: raw_window,
        };
        let surface = unsafe { instance.create_surface_unsafe(target)? };

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))?;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mirror_wgpu_device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults()
                .using_resolution(adapter.limits())
                .using_alignment(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))?;

        let caps = surface.get_capabilities(&adapter);
        if caps.formats.is_empty() {
            anyhow::bail!("wgpu surface reported no supported texture formats");
        }
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);
        let is_srgb_surface = format.is_srgb();

        // 在桌面合成器环境下优先选用 `Immediate` 直接提交，避免 `Mailbox` 交换链额外等待一个 VBlank 周期。
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let alpha_mode = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::Inherit,
        ]
        .into_iter()
        .find(|m| caps.alpha_modes.contains(m))
        .unwrap_or(caps.alpha_modes[0]);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: win_width.max(1),
            height: win_height.max(1),
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &surface_config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mirror_yuv_shader"),
            source: wgpu::ShaderSource::Wgsl(MIRROR_WGSL_SHADER.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mirror_yuv_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mirror_yuv_pl"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mirror_yuv_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mirror_yuv_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mirror_uniforms"),
            size: std::mem::size_of::<MirrorUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let init_w = 1080u32;
        let init_h = 2400u32;
        let (tex_y, tex_u, tex_v, bind_group) = Self::create_yuv_textures(
            &device,
            &bind_group_layout,
            &sampler,
            &uniform_buf,
            init_w,
            init_h,
        );

        Ok(Self {
            surface,
            device,
            queue,
            surface_config,
            pipeline,
            bind_group_layout,
            sampler,
            uniform_buf,
            tex_width: init_w,
            tex_height: init_h,
            tex_y,
            tex_u,
            tex_v,
            bind_group,
            has_video: false,
            is_srgb_surface,
            source_ip: String::new(),
            video_aspect: 9.0 / 20.0,
            last_corner_radii: [0.0; 4],
            hover_id: -1,
            pressed_id: -1,
            is_pinned: false,
            last_audio_on: true,
            chrome_anim: 1.0,
        })
    }

    fn create_yuv_textures(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        uniform_buf: &wgpu::Buffer,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::Texture, wgpu::Texture, wgpu::BindGroup) {
        let mk_tex = |label: &str, w: u32, h: u32| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w.max(2),
                    height: h.max(2),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };

        let tex_y = mk_tex("mirror_tex_y", width, height);
        let tex_u = mk_tex("mirror_tex_u", width / 2, height / 2);
        let tex_v = mk_tex("mirror_tex_v", width / 2, height / 2);

        let view_y = tex_y.create_view(&wgpu::TextureViewDescriptor::default());
        let view_u = tex_u.create_view(&wgpu::TextureViewDescriptor::default());
        let view_v = tex_v.create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mirror_yuv_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view_y),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view_u),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view_v),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniform_buf.as_entire_binding(),
                },
            ],
        });

        (tex_y, tex_u, tex_v, bind_group)
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.surface_config.width == width && self.surface_config.height == height {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    fn upload_frame(&mut self, frame: &DecodedYuvFrame) {
        if frame.width < 2 || frame.height < 2 {
            return;
        }
        if self.tex_width != frame.width || self.tex_height != frame.height {
            let (ty, tu, tv, bg) = Self::create_yuv_textures(
                &self.device,
                &self.bind_group_layout,
                &self.sampler,
                &self.uniform_buf,
                frame.width,
                frame.height,
            );
            self.tex_y = ty;
            self.tex_u = tu;
            self.tex_v = tv;
            self.bind_group = bg;
            self.tex_width = frame.width;
            self.tex_height = frame.height;
        }
        self.video_aspect = (frame.width as f32) / (frame.height as f32);

        let cw = frame.width / 2;
        let ch = frame.height / 2;

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex_y,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.y_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.width),
                rows_per_image: Some(frame.height),
            },
            wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex_u,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.u_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(cw),
                rows_per_image: Some(ch),
            },
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex_v,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.v_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(cw),
                rows_per_image: Some(ch),
            },
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        self.has_video = true;
    }

    fn compute_video_rect(&self) -> [f32; 4] {
        let win_w = (self.surface_config.width as f32).max(1.0);
        let bar_h = chrome_bar_height_for_window(self.surface_config.height as f32);
        let win_h = (self.surface_config.height as f32).max(bar_h * 2.0 + 1.0);
        let pad_x = 2.0;
        let avail_w = (win_w - pad_x * 2.0).max(1.0);
        let avail_h = (win_h - bar_h * 2.0).max(1.0);
        let canvas_aspect = avail_w / avail_h;

        let (vw, vh) = if canvas_aspect > self.video_aspect {
            let vh = avail_h;
            let vw = vh * self.video_aspect;
            (vw, vh)
        } else {
            let vw = avail_w;
            let vh = vw / self.video_aspect;
            (vw, vh)
        };
        let vx0 = (win_w - vw) * 0.5;
        let vy0 = bar_h + (avail_h - vh) * 0.5;
        [vx0, vy0, vw.max(1.0), vh.max(1.0)]
    }

    fn current_corner_radii(&self, video_rect: [f32; 4]) -> [f32; 4] {
        compute_screen_corner_radii(&self.source_ip, video_rect[2], video_rect[3])
    }

    fn poll_corner_radii_changed(&self) -> bool {
        let rect = self.compute_video_rect();
        let next = self.current_corner_radii(rect);
        let audio_changed = query_mirror_audio_enabled(&self.source_ip) != self.last_audio_on;
        audio_changed
            || next
                .iter()
                .zip(self.last_corner_radii.iter())
                .any(|(a, b)| (a - b).abs() > 0.25)
    }

    fn render_frame(&mut self) {
        let video_rect = self.compute_video_rect();
        let corner_radii = self.current_corner_radii(video_rect);
        let audio_on = query_mirror_audio_enabled(&self.source_ip);
        self.last_corner_radii = corner_radii;
        self.last_audio_on = audio_on;
        let uniforms = MirrorUniforms {
            win_width: self.surface_config.width as f32,
            win_height: self.surface_config.height as f32,
            bar_height: chrome_bar_height_for_window(self.surface_config.height as f32),
            has_video: u32::from(self.has_video),
            video_rect,
            corner_radii,
            hover_id: self.hover_id,
            pressed_id: self.pressed_id,
            is_srgb_surface: u32::from(self.is_srgb_surface),
            is_pinned: u32::from(self.is_pinned),
            chrome_anim: self.chrome_anim,
            is_audio_on: u32::from(audio_on),
            _pad: [0; 2],
        };
        self.queue
            .write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) => f,
            wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                drop(f);
                self.surface.configure(&self.device, &self.surface_config);
                return;
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return;
            }
            _ => return,
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mirror_render_encoder"),
            });

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mirror_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(&self.pipeline);
            rpass.set_bind_group(0, &self.bind_group, &[]);
            rpass.draw(0..3, 0..1);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(frame);
    }
}

// ============================================================================
// 3. Shared Reverse Touch / Navigation Bar Interaction State
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChromeAction {
    None,
    Redraw,
    StartWindowDrag,
    CloseWindow,
    MinimizeWindow,
    ToggleZoom,
    TogglePin,
}

struct MirrorInputHandler {
    source_ip: String,
    left_down_in_video: bool,
    pressed_id: i32,
    hover_id: i32,
    hovering_chrome: bool,
    chrome_visible_until: Instant,
    chrome_anim: f32,
    chrome_vel: f32,
    last_anim_tick: Instant,
    last_motion_sent: Instant,
}

impl MirrorInputHandler {
    fn new(source_ip: impl Into<String>) -> Self {
        let now = Instant::now();
        Self {
            source_ip: source_ip.into(),
            left_down_in_video: false,
            pressed_id: -1,
            hover_id: -1,
            hovering_chrome: false,
            // 启动后前 2.2s 展示顶部与底部控制栏，随后自动平滑收起
            chrome_visible_until: now + Duration::from_millis(2200),
            chrome_anim: 1.0,
            chrome_vel: 0.0,
            last_anim_tick: now,
            last_motion_sent: now,
        }
    }

    fn phone_screen_geometry(&self, video_rect: [f32; 4]) -> (u32, u32, u32) {
        let (mut w, mut h, screen_id) = crate::runtime::plugins::plugin_host()
            .and_then(|host| host.mirror_cast.screen_config_for_target(&self.source_ip))
            .map(|cfg| {
                let (ew, eh) = cfg.effective_dimensions();
                (ew.max(1), eh.max(1), cfg.screen_id)
            })
            .unwrap_or((1080, 2400, 0));
        let vw = video_rect[2];
        let vh = video_rect[3];
        if (vw > vh && w < h) || (vw < vh && w > h) {
            std::mem::swap(&mut w, &mut h);
        }
        (w, h, screen_id)
    }

    fn send_android_command(&self, cmd_type: i32) {
        let (_, _, screen_id) = self.phone_screen_geometry([0.0, 0.0, 720.0, 1600.0]);
        if let Some(host) = crate::runtime::plugins::plugin_host() {
            host.mirror_cast.queue_message_for(
                &self.source_ip,
                &MirrorCastMessage::Command(ProtoCommand {
                    screen_id,
                    down: true,
                    command_type: cmd_type,
                }),
            );
            host.mirror_cast.queue_message_for(
                &self.source_ip,
                &MirrorCastMessage::Command(ProtoCommand {
                    screen_id,
                    down: false,
                    command_type: cmd_type,
                }),
            );
            let _ = host.flush_outbound();
        }
    }

    fn request_idr_keyframe_for(source_ip: &str) {
        if let Some(host) = crate::runtime::plugins::plugin_host() {
            if let Some(sink) = host.cast.miplay_sink() {
                sink.request_idr_for(source_ip);
            }
        }
    }

    fn request_idr_keyframe(&self) {
        Self::request_idr_keyframe_for(&self.source_ip);
    }

    fn toggle_audio_routing(&self) {
        if let Some(host) = crate::runtime::plugins::plugin_host() {
            let current = query_mirror_audio_enabled(&self.source_ip);
            let next = !current;
            host.mirror_cast.set_audio_to_sink_for(&self.source_ip, next);
            if let Some(sink) = host.cast.miplay_sink() {
                sink.set_audio_enabled_for(&self.source_ip, next);
            }
            let _ = host.flush_outbound();
        }
    }

    fn map_to_phone_coords(&self, x: f32, y: f32, video_rect: [f32; 4]) -> (i32, i32, u32) {
        let (phone_w, phone_h, screen_id) = self.phone_screen_geometry(video_rect);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);

        let px = (((x - vx0) / vw) * (phone_w as f32))
            .round()
            .clamp(0.0, (phone_w - 1) as f32) as i32;
        let py = (((y - vy0) / vh) * (phone_h as f32))
            .round()
            .clamp(0.0, (phone_h - 1) as f32) as i32;
        (px, py, screen_id)
    }

    fn send_finger_event(&self, action: i32, x: f32, y: f32, video_rect: [f32; 4]) {
        let (px, py, screen_id) = self.map_to_phone_coords(x, y, video_rect);

        if let Some(host) = crate::runtime::plugins::plugin_host() {
            if action == 2 {
                host.mirror_cast.queue_coalesced_finger_move_for(
                    &self.source_ip,
                    screen_id,
                    px,
                    py,
                    0,
                );
            } else {
                host.mirror_cast.queue_message_for(
                    &self.source_ip,
                    &MirrorCastMessage::Finger(ProtoFinger {
                        session_id: 0,
                        screen_id,
                        action,
                        coords: vec![FingerCoord {
                            x: px,
                            y: py,
                            pointer_id: 0,
                        }],
                        x_precision: 1.0,
                        y_precision: 1.0,
                        pointer_count: 1,
                    }),
                );
            }
            let _ = host.flush_outbound();
        }
    }

    fn send_scroll_swipe(&self, x: f32, y: f32, scroll_up: bool, video_rect: [f32; 4]) {
        let (phone_w, phone_h, screen_id) = self.phone_screen_geometry(video_rect);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let px = (((x - vx0) / vw) * (phone_w as f32))
            .round()
            .clamp(0.0, (phone_w - 1) as f32) as i32;
        let py = (((y - vy0) / vh) * (phone_h as f32))
            .round()
            .clamp(0.0, (phone_h - 1) as f32) as i32;
        let dy: i32 = if scroll_up { 280 } else { -280 };

        if let Some(host) = crate::runtime::plugins::plugin_host() {
            for (step, act) in [(0, 0), (1, 2), (2, 2), (3, 1)] {
                let sy = (py + (dy * step) / 3).clamp(0, (phone_h as i32) - 1);
                host.mirror_cast.queue_message_for(
                    &self.source_ip,
                    &MirrorCastMessage::Finger(ProtoFinger {
                        session_id: 0,
                        screen_id,
                        action: act,
                        coords: vec![FingerCoord {
                            x: px,
                            y: sy,
                            pointer_id: 0,
                        }],
                        x_precision: 1.0,
                        y_precision: 1.0,
                        pointer_count: 1,
                    }),
                );
            }
            let _ = host.flush_outbound();
        }
    }
    /// Hit-test interactive chrome regions anchored around `video_rect`:
    /// - `10`: Top-right Red close dot
    /// - `11`: Top-right Minimize dot
    /// - `12`: Top-right Zoom dot
    /// - `20`: Top-left Refresh IDR / Multi-window button
    /// - `21`: Top-left Pin (Always-on-top) button
    /// - `30`: Top bar draggable background
    /// - `0..=2`: Bottom Android navigation bar (`0` = Menu `≡`, `1` = Home `▢`, `2` = Back `<`)
    /// - `-1`: Video display area
    fn hit_test_chrome_with_rect(
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> i32 {
        let bar_h = chrome_bar_height_for_window(win_h);
        let s = (bar_h / 42.0).clamp(1.0, 2.2);
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let sx0 = (vx0 - 2.0).max(0.0);
        let sx1 = (vx0 + vw + 2.0).min(win_w);
        let sw = (sx1 - sx0).max(1.0);
        let sy0 = (vy0 - bar_h).max(0.0);
        let sy1 = (vy0 + vh + bar_h).min(win_h);

        if y >= sy0 && y < vy0 && x >= sx0 && x <= sx1 {
            let local_y = y - sy0;
            let cy = (vy0 - sy0) * 0.52;
            let hit_r = 12.5 * s;
            // 左侧工具按钮：置顶（21）位于 sx0 + 24*s，刷新（20）位于 sx0 + 58*s，声音（22）位于 sx0 + 92*s
            if (x - (sx0 + 24.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 21;
            }
            if (x - (sx0 + 58.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 20;
            }
            if (x - (sx0 + 92.0 * s)).abs() <= 15.0 * s && (local_y - cy).abs() <= 13.0 * s {
                return 22;
            }
            // Right standard Linux window controls: Minimize (11), Maximize/Zoom (12), Close (10)
            if ((x - (sx1 - 92.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 11;
            }
            if ((x - (sx1 - 58.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 12;
            }
            if ((x - (sx1 - 24.0 * s)).hypot(local_y - cy)) <= hit_r {
                return 10;
            }
            return 30;
        }
        let bottom_y0 = vy0 + vh;
        if y >= bottom_y0 && y <= sy1 && x >= sx0 && x <= sx1 {
            let third = (sw / 3.0).max(1.0);
            return (((x - sx0) / third).floor() as i32).clamp(0, 2);
        }
        -1
    }

    fn hit_test_chrome(x: f32, y: f32, win_w: f32, win_h: f32) -> i32 {
        let bar_h = chrome_bar_height_for_window(win_h);
        let rect = [
            2.0,
            bar_h,
            (win_w - 4.0).max(1.0),
            (win_h - bar_h * 2.0).max(1.0),
        ];
        Self::hit_test_chrome_with_rect(x, y, win_w, win_h, rect)
    }

    fn hit_test_nav_bar(x: f32, y: f32, win_w: f32, win_h: f32) -> i32 {
        let id = Self::hit_test_chrome(x, y, win_w, win_h);
        if (0..=2).contains(&id) {
            id
        } else {
            -1
        }
    }

    fn on_pointer_move(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> bool {
        let bar_h = chrome_bar_height_for_window(win_h);
        let prev_hover = self.hover_id;
        let vx0 = video_rect[0];
        let vy0 = video_rect[1];
        let vw = video_rect[2].max(1.0);
        let vh = video_rect[3].max(1.0);
        let sx0 = (vx0 - 2.0).max(0.0);
        let sx1 = (vx0 + vw + 2.0).min(win_w);
        let sy0 = (vy0 - bar_h).max(0.0);
        let sy1 = (vy0 + vh + bar_h).min(win_h);

        let in_x = x >= sx0 && x <= sx1;
        let in_top = in_x && y >= sy0 && y <= vy0 + 18.0;
        let in_bottom = in_x && y >= (vy0 + vh - 18.0).max(vy0) && y <= sy1;
        let was_hovering = self.hovering_chrome;
        self.hovering_chrome = in_top || in_bottom;
        if self.hovering_chrome || was_hovering {
            // Keep an 850ms grace buffer after leaving the top/bottom bar zone
            self.chrome_visible_until = Instant::now() + Duration::from_millis(850);
        }

        let raw_hit = if self.chrome_anim > 0.25 {
            Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect)
        } else {
            -1
        };
        self.hover_id = if raw_hit == 30 { -1 } else { raw_hit };
        if self.left_down_in_video && self.last_motion_sent.elapsed() >= Duration::from_millis(4) {
            self.last_motion_sent = Instant::now();
            self.send_finger_event(2, x, y, video_rect);
        }
        prev_hover != self.hover_id || was_hovering != self.hovering_chrome
    }
    fn on_pointer_leave(&mut self) -> bool {
        let prev_hover = self.hover_id;
        self.hover_id = -1;
        if self.hovering_chrome {
            self.hovering_chrome = false;
            // Leave a 650ms grace buffer when cursor slips outside the window
            self.chrome_visible_until = Instant::now() + Duration::from_millis(650);
        }
        prev_hover != -1
    }

    fn tick_animation(&mut self) -> bool {
        let now = Instant::now();
        let should_show =
            self.hovering_chrome || self.pressed_id >= 0 || now < self.chrome_visible_until;
        let target = if should_show { 1.0f32 } else { 0.0f32 };
        if (self.chrome_anim - target).abs() < 0.0015 && self.chrome_vel.abs() < 0.015 {
            self.chrome_vel = 0.0;
            self.last_anim_tick = now;
            if self.chrome_anim != target {
                self.chrome_anim = target;
                return true;
            }
            return false;
        }
        let raw_dt = now.duration_since(self.last_anim_tick);
        if raw_dt < Duration::from_millis(8) {
            return false;
        }
        let dt = raw_dt.as_secs_f32().clamp(0.0, 0.033);
        self.last_anim_tick = now;

        // 临界阻尼弹簧：F = omega^2 * (target - x) - 2 * omega * v
        let omega = if should_show { 20.0f32 } else { 15.0f32 };
        let accel =
            omega * omega * (target - self.chrome_anim) - 2.0 * omega * self.chrome_vel;
        self.chrome_vel += accel * dt;
        self.chrome_anim = (self.chrome_anim + self.chrome_vel * dt).clamp(0.0, 1.0);
        if (self.chrome_anim <= 0.0 && !should_show) || (self.chrome_anim >= 1.0 && should_show) {
            self.chrome_vel = 0.0;
        }
        true
    }
    fn on_left_down(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
        let hit = Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect);
        if hit == 30 {
            return ChromeAction::StartWindowDrag;
        }
        if hit >= 0 {
            self.pressed_id = hit;
            return ChromeAction::Redraw;
        }
        self.left_down_in_video = true;
        self.last_motion_sent = Instant::now();
        self.send_finger_event(0, x, y, video_rect);
        ChromeAction::None
    }

    fn on_left_up(
        &mut self,
        x: f32,
        y: f32,
        win_w: f32,
        win_h: f32,
        video_rect: [f32; 4],
    ) -> ChromeAction {
        if self.pressed_id >= 0 {
            let released = Self::hit_test_chrome_with_rect(x, y, win_w, win_h, video_rect);
            let clicked = self.pressed_id;
            self.pressed_id = -1;
            if released == clicked {
                match clicked {
                    // Bottom bar matches [Image #1]: Left = Menu (≡), Center = Home (▢), Right = Back (<)
                    0 => self.send_android_command(command_type::MENU),
                    1 => self.send_android_command(command_type::HOME),
                    2 => self.send_android_command(command_type::BACK),
                    10 => return ChromeAction::CloseWindow,
                    11 => return ChromeAction::MinimizeWindow,
                    12 => return ChromeAction::ToggleZoom,
                    20 => self.request_idr_keyframe(),
                    21 => return ChromeAction::TogglePin,
                    22 => self.toggle_audio_routing(),
                    _ => {}
                }
            }
            return ChromeAction::Redraw;
        }
        if self.left_down_in_video {
            self.left_down_in_video = false;
            self.send_finger_event(1, x, y, video_rect);
        }
        ChromeAction::None
    }
}

// ============================================================================
// 4. Platform Window Loops (Linux X11 + Windows Win32) & Handle
// ============================================================================

/// 解析可读的投屏设备名称（如 `"Xiaomi 15"`），不在窗口标题栏暴露原始 IP 地址。
pub fn resolve_mirror_device_title(source_ip: &str) -> String {
    if let Some(host) = crate::runtime::plugins::plugin_host() {
        let cast_sessions = host.mirror_cast.sessions_snapshot();
        let matched_cast = cast_sessions
            .iter()
            .find(|s| {
                s.peer_ip.as_deref() == Some(source_ip)
                    || s.peer_id.eq_ignore_ascii_case(source_ip)
            })
            .or_else(|| {
                if cast_sessions.len() == 1 {
                    cast_sessions.first()
                } else {
                    None
                }
            });
        if let Some(sess) = matched_cast {
            for candidate in [&sess.device_name, &sess.market_name, &sess.product_name] {
                let trimmed = candidate.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        let sig_sessions = host.miplay_signaling.sessions_snapshot();
        let matched_sig = sig_sessions
            .iter()
            .find(|sig| {
                sig.peer_id.eq_ignore_ascii_case(source_ip)
                    || sig
                        .display_ready
                        .as_ref()
                        .is_some_and(|d| d.ip_address.trim() == source_ip)
            })
            .or_else(|| {
                if sig_sessions.len() == 1 {
                    sig_sessions.first()
                } else {
                    None
                }
            });
        if let Some(sig) = matched_sig {
            if let Some(info) = &sig.client_info {
                let trimmed = info.device_name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    let endpoints_path = crate::paths::default_data_directory()
        .join("xiaomi")
        .join("ble-wlan-endpoints.json");
    if let Ok(raw) = std::fs::read_to_string(endpoints_path) {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            let mut matched_name: Option<(u64, String)> = None;
            let mut fallback_name: Option<(u64, String)> = None;
            for val in map.values() {
                let name = val
                    .get("device_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        val.get("market_name")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                let Some(name) = name else {
                    continue;
                };
                let ts = val
                    .get("updated_at_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let ip = val.get("ip").and_then(|v| v.as_str()).unwrap_or("");
                if ip == source_ip && matched_name.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts)
                {
                    matched_name = Some((ts, name.to_string()));
                }
                if fallback_name.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts) {
                    fallback_name = Some((ts, name.to_string()));
                }
            }
            if let Some((_, name)) = matched_name.or(fallback_name) {
                return name;
            }
        }
    }

    "镜像投屏".to_string()
}

pub struct MirrorWgpuWindowHandle {
    source_ip: String,
    codec: VideoCodec,
    first_frame_sent: bool,
    awaiting_keyframe: bool,
    au_queue: Arc<(Mutex<(VecDeque<(Vec<u8>, bool)>, bool)>, Condvar)>,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    win_thread: Option<std::thread::JoinHandle<()>>,
    dec_thread: Option<std::thread::JoinHandle<()>>,
}

impl MirrorWgpuWindowHandle {
    pub fn spawn(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
    ) -> Option<Self> {
        let decoder = MirrorVideoDecoder::new(codec)?;
        let au_queue = Arc::new((
            Mutex::new((VecDeque::<(Vec<u8>, bool)>::with_capacity(8), false)),
            Condvar::new(),
        ));
        let mailbox = Arc::new(LatestFrameMailbox::default());
        let alive = Arc::new(AtomicBool::new(true));

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let title = resolve_mirror_device_title(source_ip);
        let source_ip_owned = source_ip.to_string();
        let source_ip_win = source_ip_owned.clone();

        let alive_win = alive.clone();
        let stop_win = stop_flag.clone();
        let mailbox_win = mailbox.clone();

        let win_thread = std::thread::Builder::new()
            .name(format!("mirror-wgpu-{}", source_ip))
            .spawn(move || {
                run_platform_wgpu_window(
                    source_ip_win,
                    title,
                    mailbox_win,
                    alive_win,
                    stop_win,
                    ready_tx,
                );
            })
            .ok()?;

        // 等待原生窗口与 wgpu surface 初始化完成（最长 3 秒）
        if !ready_rx.recv_timeout(Duration::from_secs(3)).unwrap_or(false) {
            alive.store(false, Ordering::Release);
            mailbox.notify_waiters();
            let _ = win_thread.join();
            return None;
        }

        // 启动后台视频解码线程，将解码后的最新 YUV420P 帧推入 `LatestFrameMailbox` 并立即唤醒渲染线程
        let au_queue_dec = au_queue.clone();
        let alive_dec = alive.clone();
        let mailbox_dec = mailbox.clone();
        let source_ip_dec = source_ip_owned.clone();
        let dec_thread = std::thread::Builder::new()
            .name(format!("mirror-dec-{}", source_ip))
            .spawn(move || {
                let mut decoder = decoder;
                let mut decoded_frames = Vec::with_capacity(4);
                let mut need_keyframe = true;
                let (lock, cvar) = &*au_queue_dec;
                loop {
                    let aus = {
                        let mut guard = lock.lock().unwrap();
                        while guard.0.is_empty() && !guard.1 {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if guard.1 || !alive_dec.load(Ordering::Acquire) {
                            break;
                        }
                        guard.0.drain(..).collect::<Vec<_>>()
                    };

                    let batch_len = aus.len();
                    let mut latest_batch_frame: Option<DecodedYuvFrame> = None;
                    for (idx, (au, is_keyframe)) in aus.into_iter().enumerate() {
                        if is_keyframe {
                            need_keyframe = false;
                        } else if need_keyframe {
                            continue;
                        }
                        // 同一批次若积压多帧，中间非关键帧仅更新解码器 DPB 参考帧而不拷出 YUV 平面，消除冗余内存拷贝。
                        let emit_yuv = is_keyframe || idx + 1 == batch_len;
                        decoded_frames.clear();
                        if !decoder.decode_annex_b_opts(&au, emit_yuv, &mut decoded_frames) {
                            need_keyframe = true;
                            MirrorInputHandler::request_idr_keyframe_for(&source_ip_dec);
                            continue;
                        }
                        if let Some(latest) = decoded_frames.pop() {
                            latest_batch_frame = Some(latest);
                        }
                    }
                    if let Some(latest) = latest_batch_frame {
                        mailbox_dec.publish(latest);
                    }
                }
            })
            .ok()?;

        Some(Self {
            source_ip: source_ip_owned,
            codec,
            first_frame_sent: false,
            awaiting_keyframe: true,
            au_queue,
            mailbox,
            alive,
            win_thread: Some(win_thread),
            dec_thread: Some(dec_thread),
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if is_keyframe {
            self.first_frame_sent = true;
            self.awaiting_keyframe = false;
        } else if !self.first_frame_sent || self.awaiting_keyframe {
            MirrorInputHandler::request_idr_keyframe_for(&self.source_ip);
            return true;
        }

        let (lock, cvar) = &*self.au_queue;
        let mut guard = lock.lock().unwrap();
        if is_keyframe && !guard.0.is_empty() {
            // 新关键帧到达时立即丢弃尚未解码的旧帧，避免积压帧抬高玻璃到玻璃延迟。
            guard.0.clear();
        } else if !is_keyframe && guard.0.len() >= 6 {
            // 超过约 100ms（6 帧）未解码 P 帧积压时立即削峰并请求新 IDR，防止网络抖动演化为持续高延迟。
            guard.0.clear();
            self.awaiting_keyframe = true;
            MirrorInputHandler::request_idr_keyframe_for(&self.source_ip);
            return true;
        }
        guard.0.push_back((annex_b.to_vec(), is_keyframe));
        cvar.notify_one();
        true
    }
    pub fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.mailbox.notify_waiters();
        let (lock, cvar) = &*self.au_queue;
        if let Ok(mut guard) = lock.lock() {
            guard.0.clear();
            guard.1 = true;
            cvar.notify_all();
        }
        if let Some(dec) = self.dec_thread.take() {
            let _ = dec.join();
        }
        if let Some(win) = self.win_thread.take() {
            let _ = win.join();
        }
    }
}

impl Drop for MirrorWgpuWindowHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

// ----------------------------------------------------------------------------
// 4A. Linux Native X11 Window + `wgpu` Event Loop
// ----------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
) {
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, XlibDisplayHandle, XlibWindowHandle,
    };
    use std::ffi::CString;
    use std::ptr::NonNull;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XConfigureEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        event: libc::c_ulong,
        window: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
        width: libc::c_int,
        height: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XButtonEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        root: libc::c_ulong,
        subwindow: libc::c_ulong,
        time: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
        x_root: libc::c_int,
        y_root: libc::c_int,
        state: libc::c_uint,
        button: libc::c_uint,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XMotionEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        root: libc::c_ulong,
        subwindow: libc::c_ulong,
        time: libc::c_ulong,
        x: libc::c_int,
        y: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageEvent {
        type_: libc::c_int,
        serial: libc::c_ulong,
        send_event: libc::c_int,
        display: *mut libc::c_void,
        window: libc::c_ulong,
        message_type: libc::c_ulong,
        format: libc::c_int,
        data_l: [libc::c_long; 5],
    }

    #[repr(C)]
    union XEvent {
        type_: libc::c_int,
        configure: XConfigureEvent,
        button: XButtonEvent,
        motion: XMotionEvent,
        client: XClientMessageEvent,
        pad: [libc::c_long; 24],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XVisualInfo {
        visual: *mut libc::c_void,
        visualid: libc::c_ulong,
        screen: libc::c_int,
        depth: libc::c_int,
        class: libc::c_int,
        red_mask: libc::c_ulong,
        green_mask: libc::c_ulong,
        blue_mask: libc::c_ulong,
        colormap_size: libc::c_int,
        bits_per_rgb: libc::c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XSetWindowAttributes {
        background_pixmap: libc::c_ulong,
        background_pixel: libc::c_ulong,
        border_pixmap: libc::c_ulong,
        border_pixel: libc::c_ulong,
        bit_gravity: libc::c_int,
        win_gravity: libc::c_int,
        backing_store: libc::c_int,
        backing_planes: libc::c_ulong,
        backing_pixel: libc::c_ulong,
        save_under: libc::c_int,
        event_mask: libc::c_long,
        do_not_propagate_mask: libc::c_long,
        override_redirect: libc::c_int,
        colormap: libc::c_ulong,
        cursor: libc::c_ulong,
    }

    unsafe {
        let x11 = libc::dlopen(b"libX11.so.6\0".as_ptr() as _, libc::RTLD_LAZY | libc::RTLD_GLOBAL);
        if x11.is_null() {
            let _ = ready_tx.send(false);
            return;
        }

        type XInitThreadsFn = unsafe extern "C" fn() -> libc::c_int;
        type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XDefaultScreenFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XDisplayWidthFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int;
        type XDisplayHeightFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int;
        type XRootWindowFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_ulong;
        type XBlackPixelFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_ulong;
        type XMatchVisualInfoFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_int,
            libc::c_int,
            libc::c_int,
            *mut XVisualInfo,
        ) -> libc::c_int;
        type XCreateColormapFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *mut libc::c_void,
            libc::c_int,
        ) -> libc::c_ulong;
        type XCreateWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            libc::c_uint,
            libc::c_uint,
            libc::c_uint,
            libc::c_int,
            libc::c_uint,
            *mut libc::c_void,
            libc::c_ulong,
            *mut XSetWindowAttributes,
        ) -> libc::c_ulong;
        type XCreateSimpleWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            libc::c_uint,
            libc::c_uint,
            libc::c_uint,
            libc::c_ulong,
            libc::c_ulong,
        ) -> libc::c_ulong;
        type XSelectInputFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, libc::c_long) -> libc::c_int;
        type XStoreNameFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *const libc::c_char) -> libc::c_int;
        type XInternAtomFn = unsafe extern "C" fn(
            *mut libc::c_void,
            *const libc::c_char,
            libc::c_int,
        ) -> libc::c_ulong;
        type XChangePropertyFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_ulong,
            libc::c_ulong,
            libc::c_int,
            libc::c_int,
            *const libc::c_uchar,
            libc::c_int,
        ) -> libc::c_int;
        type XSetWMProtocolsFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *mut libc::c_ulong,
            libc::c_int,
        ) -> libc::c_int;
        type XMapWindowFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XIconifyWindowFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, libc::c_int) -> libc::c_int;
        type XResizeWindowFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_uint,
            libc::c_uint,
        ) -> libc::c_int;
        type XUngrabPointerFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XSendEventFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            libc::c_int,
            libc::c_long,
            *mut XEvent,
        ) -> libc::c_int;
        type XDestroyWindowFn =
            unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
        type XFlushFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XPendingFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type XNextEventFn = unsafe extern "C" fn(*mut libc::c_void, *mut XEvent) -> libc::c_int;
        type XConnectionNumberFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        let x_match_visual_info: XMatchVisualInfoFn =
            std::mem::transmute(libc::dlsym(x11, b"XMatchVisualInfo\0".as_ptr() as _));
        let x_create_colormap: XCreateColormapFn =
            std::mem::transmute(libc::dlsym(x11, b"XCreateColormap\0".as_ptr() as _));
        let x_create_window: XCreateWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XCreateWindow\0".as_ptr() as _));

        let x_init_threads: XInitThreadsFn =
            std::mem::transmute(libc::dlsym(x11, b"XInitThreads\0".as_ptr() as _));
        let x_open_display: XOpenDisplayFn =
            std::mem::transmute(libc::dlsym(x11, b"XOpenDisplay\0".as_ptr() as _));
        let x_close_display: XCloseDisplayFn =
            std::mem::transmute(libc::dlsym(x11, b"XCloseDisplay\0".as_ptr() as _));
        let x_default_screen: XDefaultScreenFn =
            std::mem::transmute(libc::dlsym(x11, b"XDefaultScreen\0".as_ptr() as _));
        let x_display_width: XDisplayWidthFn =
            std::mem::transmute(libc::dlsym(x11, b"XDisplayWidth\0".as_ptr() as _));
        let x_display_height: XDisplayHeightFn =
            std::mem::transmute(libc::dlsym(x11, b"XDisplayHeight\0".as_ptr() as _));
        let x_root_window: XRootWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XRootWindow\0".as_ptr() as _));
        let x_black_pixel: XBlackPixelFn =
            std::mem::transmute(libc::dlsym(x11, b"XBlackPixel\0".as_ptr() as _));
        let x_create_simple_window: XCreateSimpleWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XCreateSimpleWindow\0".as_ptr() as _));
        let x_select_input: XSelectInputFn =
            std::mem::transmute(libc::dlsym(x11, b"XSelectInput\0".as_ptr() as _));
        let x_store_name: XStoreNameFn =
            std::mem::transmute(libc::dlsym(x11, b"XStoreName\0".as_ptr() as _));
        let x_intern_atom: XInternAtomFn =
            std::mem::transmute(libc::dlsym(x11, b"XInternAtom\0".as_ptr() as _));
        let x_change_property: XChangePropertyFn =
            std::mem::transmute(libc::dlsym(x11, b"XChangeProperty\0".as_ptr() as _));
        let x_set_wm_protocols: XSetWMProtocolsFn =
            std::mem::transmute(libc::dlsym(x11, b"XSetWMProtocols\0".as_ptr() as _));
        let x_map_window: XMapWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XMapWindow\0".as_ptr() as _));
        let x_iconify_window: XIconifyWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XIconifyWindow\0".as_ptr() as _));
        let x_resize_window: XResizeWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XResizeWindow\0".as_ptr() as _));
        let x_ungrab_pointer: XUngrabPointerFn =
            std::mem::transmute(libc::dlsym(x11, b"XUngrabPointer\0".as_ptr() as _));
        let x_send_event: XSendEventFn =
            std::mem::transmute(libc::dlsym(x11, b"XSendEvent\0".as_ptr() as _));
        let x_destroy_window: XDestroyWindowFn =
            std::mem::transmute(libc::dlsym(x11, b"XDestroyWindow\0".as_ptr() as _));
        let x_flush: XFlushFn =
            std::mem::transmute(libc::dlsym(x11, b"XFlush\0".as_ptr() as _));
        let x_pending: XPendingFn =
            std::mem::transmute(libc::dlsym(x11, b"XPending\0".as_ptr() as _));
        let x_next_event: XNextEventFn =
            std::mem::transmute(libc::dlsym(x11, b"XNextEvent\0".as_ptr() as _));
        let x_connection_number_sym = libc::dlsym(x11, b"XConnectionNumber\0".as_ptr() as _);
        let x_connection_number: Option<XConnectionNumberFn> = if x_connection_number_sym.is_null() {
            None
        } else {
            Some(std::mem::transmute(x_connection_number_sym))
        };
        if !(x_init_threads as *const ()).is_null() {
            x_init_threads();
        }
        let dpy = x_open_display(std::ptr::null());
        if dpy.is_null() {
            let _ = ready_tx.send(false);
            return;
        }
        let x11_fd = x_connection_number.map_or(-1, |f| f(dpy));

        let screen = x_default_screen(dpy);
        let screen_w = x_display_width(dpy, screen).max(0) as u32;
        let screen_h = x_display_height(dpy, screen).max(0) as u32;
        let initial_aspect = query_protocol_video_aspect(&source_ip).unwrap_or(9.0 / 20.0);
        let (init_w, init_h, init_x, init_y) =
            compute_initial_window_geometry(screen_w, screen_h, initial_aspect);
        let root = x_root_window(dpy, screen);
        let black = x_black_pixel(dpy, screen);

        // ExposureMask | ButtonPressMask | ButtonReleaseMask | PointerMotionMask | StructureNotifyMask
        // ExposureMask | ButtonPressMask | ButtonReleaseMask | LeaveWindowMask | PointerMotionMask | StructureNotifyMask
        const EVENT_MASK: libc::c_long =
            (1 << 15) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 17);
        // Create a 32-bit ARGB TrueColor window so the compositor blends our GPU-antialiased rounded corners
        let mut vinfo: XVisualInfo = std::mem::zeroed();
        let win = if x_match_visual_info(dpy, screen, 32, 4, &mut vinfo) != 0
            && !vinfo.visual.is_null()
        {
            let cmap = x_create_colormap(dpy, root, vinfo.visual, 0);
            let mut swa: XSetWindowAttributes = std::mem::zeroed();
            swa.colormap = cmap;
            swa.background_pixel = 0;
            swa.border_pixel = 0;
            swa.event_mask = EVENT_MASK;
            // CWBackPixel (1<<1) | CWBorderPixel (1<<3) | CWEventMask (1<<11) | CWColormap (1<<13)
            let mask: libc::c_ulong = (1 << 1) | (1 << 3) | (1 << 11) | (1 << 13);
            x_create_window(
                dpy,
                root,
                init_x,
                init_y,
                init_w,
                init_h,
                0,
                32,
                1, // InputOutput
                vinfo.visual,
                mask,
                &mut swa,
            )
        } else {
            let w = x_create_simple_window(
                dpy,
                root,
                init_x,
                init_y,
                init_w,
                init_h,
                0,
                black,
                black,
            );
            if w != 0 {
                x_select_input(dpy, w, EVENT_MASK);
            }
            w
        };
        if win == 0 {
            x_close_display(dpy);
            let _ = ready_tx.send(false);
            return;
        }

        // Remove system window decorations (_MOTIF_WM_HINTS: flags = 2, decorations = 0)
        let motif_hints_atom = x_intern_atom(dpy, b"_MOTIF_WM_HINTS\0".as_ptr() as _, 0);
        if motif_hints_atom != 0 {
            let motif_hints: [libc::c_ulong; 5] = [2, 0, 0, 0, 0];
            x_change_property(
                dpy,
                win,
                motif_hints_atom,
                motif_hints_atom,
                32,
                0,
                motif_hints.as_ptr() as *const libc::c_uchar,
                5,
            );
        }
        let _ = x_select_input;
        if let Ok(c_title) = CString::new(title.as_str()) {
            x_store_name(dpy, win, c_title.as_ptr());
        }
        // Set EWMH UTF-8 window title (_NET_WM_NAME, _NET_WM_ICON_NAME, WM_NAME=39, WM_ICON_NAME=37)
        let utf8_string = x_intern_atom(dpy, b"UTF8_STRING\0".as_ptr() as _, 0);
        let net_wm_name = x_intern_atom(dpy, b"_NET_WM_NAME\0".as_ptr() as _, 0);
        let net_wm_icon_name = x_intern_atom(dpy, b"_NET_WM_ICON_NAME\0".as_ptr() as _, 0);
        let title_bytes = title.as_bytes();
        for prop in [net_wm_name, net_wm_icon_name, 39, 37] {
            if prop != 0 {
                x_change_property(
                    dpy,
                    win,
                    prop,
                    utf8_string,
                    8,
                    0,
                    title_bytes.as_ptr(),
                    title_bytes.len() as libc::c_int,
                );
            }
        }
        let wm_class_bytes = b"xiaomi_interconnect\0Com.xiaomi.interconnect\0";
        x_change_property(
            dpy,
            win,
            67,
            31,
            8,
            0,
            wm_class_bytes.as_ptr(),
            wm_class_bytes.len() as libc::c_int,
        );

        let mut wm_delete = x_intern_atom(dpy, b"WM_DELETE_WINDOW\0".as_ptr() as _, 0);
        let net_wm_moveresize = x_intern_atom(dpy, b"_NET_WM_MOVERESIZE\0".as_ptr() as _, 0);
        let net_wm_state = x_intern_atom(dpy, b"_NET_WM_STATE\0".as_ptr() as _, 0);
        let net_wm_state_above = x_intern_atom(dpy, b"_NET_WM_STATE_ABOVE\0".as_ptr() as _, 0);

        x_set_wm_protocols(dpy, win, &mut wm_delete, 1);
        x_map_window(dpy, win);
        x_flush(dpy);

        let raw_display = RawDisplayHandle::Xlib(XlibDisplayHandle::new(
            NonNull::new(dpy),
            screen,
        ));
        let raw_window = RawWindowHandle::Xlib(XlibWindowHandle::new(win));

        let mut renderer = match WgpuMirrorRenderer::new(
            raw_display,
            raw_window,
            init_w,
            init_h,
        ) {
            Ok(r) => r,
            Err(err) => {
                warn!("Failed to initialize wgpu renderer for mirror window: {err}");
                x_destroy_window(dpy, win);
                x_close_display(dpy);
                let _ = ready_tx.send(false);
                return;
            }
        };
        renderer.source_ip = source_ip.clone();
        renderer.video_aspect = initial_aspect;
        register_mirror_window_open(&source_ip);
        let _ = ready_tx.send(true);
        renderer.render_frame();

        let mut input = MirrorInputHandler::new(source_ip.clone());
        let mut last_seq = 0u64;
        let mut win_w = init_w as f32;
        let mut win_h = init_h as f32;
        let mut is_zoomed = false;
        let mut last_window_aspect = initial_aspect;
        while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
            let mut needs_redraw = false;

            while x_pending(dpy) > 0 {
                let mut ev: XEvent = std::mem::zeroed();
                x_next_event(dpy, &mut ev);
                match ev.type_ {
                    12 => {
                        needs_redraw = true;
                    }
                    22 => {
                        let nw = ev.configure.width.max(1) as u32;
                        let nh = ev.configure.height.max(1) as u32;
                        if (nw as f32 - win_w).abs() > 0.5 || (nh as f32 - win_h).abs() > 0.5 {
                            win_w = nw as f32;
                            win_h = nh as f32;
                            // Outer rounded corners are rendered via 32-bit ARGB shader alpha
                            renderer.resize(nw, nh);
                            needs_redraw = true;
                        }
                    }
                    4 => {
                        let x = ev.button.x as f32;
                        let y = ev.button.y as f32;
                        let rect = renderer.compute_video_rect();
                        match ev.button.button {
                            1 => match input.on_left_down(x, y, win_w, win_h, rect) {
                                ChromeAction::StartWindowDrag => {
                                    x_ungrab_pointer(dpy, 0);
                                    if net_wm_moveresize != 0 {
                                        let mut move_ev: XEvent = std::mem::zeroed();
                                        move_ev.client.type_ = 33; // ClientMessage
                                        move_ev.client.window = win;
                                        move_ev.client.message_type = net_wm_moveresize;
                                        move_ev.client.format = 32;
                                        move_ev.client.data_l[0] = ev.button.x_root as libc::c_long;
                                        move_ev.client.data_l[1] = ev.button.y_root as libc::c_long;
                                        move_ev.client.data_l[2] = 8; // _NET_WM_MOVERESIZE_MOVE
                                        move_ev.client.data_l[3] = 1; // Button1
                                        move_ev.client.data_l[4] = 1;
                                        // SubstructureRedirectMask | SubstructureNotifyMask
                                        x_send_event(
                                            dpy,
                                            root,
                                            0,
                                            (1 << 20) | (1 << 19),
                                            &mut move_ev,
                                        );
                                        x_flush(dpy);
                                    }
                                }
                                ChromeAction::Redraw => {
                                    renderer.pressed_id = input.pressed_id;
                                    needs_redraw = true;
                                }
                                _ => {}
                            },
                            2 => input.send_android_command(command_type::HOME),
                            3 => input.send_android_command(command_type::BACK),
                            4 => input.send_scroll_swipe(x, y, true, rect),
                            5 => input.send_scroll_swipe(x, y, false, rect),
                            _ => {}
                        }
                    }
                    5 => {
                        let x = ev.button.x as f32;
                        let y = ev.button.y as f32;
                        let rect = renderer.compute_video_rect();
                        if ev.button.button == 1 {
                            let act = input.on_left_up(x, y, win_w, win_h, rect);
                            renderer.pressed_id = input.pressed_id;
                            match act {
                                ChromeAction::CloseWindow => {
                                    alive.store(false, Ordering::Release);
                                    stop_flag.store(true, Ordering::Release);
                                    break;
                                }
                                ChromeAction::MinimizeWindow => {
                                    x_iconify_window(dpy, win, screen);
                                    x_flush(dpy);
                                    needs_redraw = true;
                                }
                                ChromeAction::ToggleZoom => {
                                    is_zoomed = !is_zoomed;
                                    let scale = if is_zoomed { 1.15f32 } else { 1.0f32 };
                                    let (nw, nh) = compute_window_size_for_aspect(
                                        screen_w,
                                        screen_h,
                                        renderer.video_aspect,
                                        scale,
                                    );
                                    x_resize_window(dpy, win, nw, nh);
                                    x_flush(dpy);
                                    win_w = nw as f32;
                                    win_h = nh as f32;
                                    renderer.resize(nw, nh);
                                    needs_redraw = true;
                                }
                                ChromeAction::TogglePin => {
                                    renderer.is_pinned = !renderer.is_pinned;
                                    if net_wm_state != 0 && net_wm_state_above != 0 {
                                        let mut state_ev: XEvent = std::mem::zeroed();
                                        state_ev.client.type_ = 33;
                                        state_ev.client.window = win;
                                        state_ev.client.message_type = net_wm_state;
                                        state_ev.client.format = 32;
                                        state_ev.client.data_l[0] =
                                            if renderer.is_pinned { 1 } else { 0 };
                                        state_ev.client.data_l[1] =
                                            net_wm_state_above as libc::c_long;
                                        state_ev.client.data_l[2] = 0;
                                        state_ev.client.data_l[3] = 1;
                                        x_send_event(
                                            dpy,
                                            root,
                                            0,
                                            (1 << 20) | (1 << 19),
                                            &mut state_ev,
                                        );
                                        x_flush(dpy);
                                    }
                                    needs_redraw = true;
                                }
                                ChromeAction::Redraw => {
                                    needs_redraw = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    6 => {
                        let x = ev.motion.x as f32;
                        let y = ev.motion.y as f32;
                        let rect = renderer.compute_video_rect();
                        if input.on_pointer_move(x, y, win_w, win_h, rect) {
                            renderer.hover_id = input.hover_id;
                            needs_redraw = true;
                        }
                    }
                    8 => {
                        if input.on_pointer_leave() {
                            renderer.hover_id = input.hover_id;
                            needs_redraw = true;
                        }
                    }
                    33 => {
                        if (ev.client.data_l[0] as libc::c_ulong) == wm_delete {
                            alive.store(false, Ordering::Release);
                            stop_flag.store(true, Ordering::Release);
                            break;
                        }
                    }
                    _ => {}
                }
            }

            let anim_active = input.tick_animation();
            if anim_active {
                renderer.chrome_anim = input.chrome_anim;
                needs_redraw = true;
            }

            let _got_video_frame = if let Some(frame) = mailbox.take_if_newer(&mut last_seq) {
                renderer.upload_frame(&frame);
                needs_redraw = true;
                true
            } else {
                if let Some(proto_aspect) = query_protocol_video_aspect(&source_ip) {
                    if !renderer.has_video
                        || (proto_aspect > 1.0) != (renderer.video_aspect > 1.0)
                    {
                        renderer.video_aspect = proto_aspect;
                    }
                }
                if renderer.poll_corner_radii_changed() {
                    needs_redraw = true;
                }
                false
            };

            if (renderer.video_aspect - last_window_aspect).abs() > 0.06 {
                last_window_aspect = renderer.video_aspect;
                let scale = if is_zoomed { 1.15f32 } else { 1.0f32 };
                let (nw, nh) = compute_window_size_for_aspect(
                    screen_w,
                    screen_h,
                    renderer.video_aspect,
                    scale,
                );
                x_resize_window(dpy, win, nw, nh);
                x_flush(dpy);
                win_w = nw as f32;
                win_h = nh as f32;
                renderer.resize(nw, nh);
                needs_redraw = true;
            }
            if needs_redraw {
                renderer.render_frame();
            } else if x_pending(dpy) == 0 && !mailbox.has_newer(last_seq) {
                // 使用 `poll(2)` 同时监听 X11 套接字与 `LatestFrameMailbox` 的 `eventfd`，
                // 使新视频帧或指针点击/移动可在微秒级唤醒渲染循环，消除固定 sleep 轮询延迟。
                let timeout_ms: libc::c_int = if anim_active { 4 } else { 8 };
                let wake_fd = mailbox.wake_fd();
                let mut pfds = [
                    libc::pollfd {
                        fd: x11_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                if x11_fd >= 0 && wake_fd >= 0 {
                    let _ = libc::poll(pfds.as_mut_ptr(), 2, timeout_ms);
                    if (pfds[1].revents & libc::POLLIN) != 0 {
                        mailbox.drain_wake_fd();
                    }
                } else if wake_fd >= 0 {
                    let _ = libc::poll(&mut pfds[1], 1, timeout_ms.min(2));
                    if (pfds[1].revents & libc::POLLIN) != 0 {
                        mailbox.drain_wake_fd();
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        alive.store(false, Ordering::Release);
        stop_flag.store(true, Ordering::Release);
        notify_mirror_window_closed(&source_ip);
        drop(renderer);
        x_destroy_window(dpy, win);
        x_close_display(dpy);
    }
}

// ----------------------------------------------------------------------------
// 4B. Windows Native Win32 Window + `wgpu` Event Loop
// ----------------------------------------------------------------------------

#[cfg(target_os = "windows")]
struct Win32WindowState {
    renderer: WgpuMirrorRenderer,
    input: MirrorInputHandler,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn mirror_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetWindowLongPtrW, PostMessageW, SetWindowPos, ShowWindow, GWLP_USERDATA,
        HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SW_MINIMIZE, WM_CLOSE,
        WM_DESTROY, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
        WM_NCLBUTTONDOWN, WM_RBUTTONDOWN, WM_SIZE,
    };

    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32WindowState };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *state_ptr };

    let x = ((lparam.0 & 0xFFFF) as i16) as f32;
    let y = (((lparam.0 >> 16) & 0xFFFF) as i16) as f32;
    let win_w = state.renderer.surface_config.width as f32;
    let win_h = state.renderer.surface_config.height as f32;

    match msg {
        WM_SIZE => {
            let nw = (lparam.0 & 0xFFFF) as u32;
            let nh = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if nw > 0 && nh > 0 {
                state.renderer.resize(nw, nh);
                state.renderer.render_frame();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let rect = state.renderer.compute_video_rect();
            if state.input.on_pointer_move(x, y, win_w, win_h, rect) {
                state.renderer.hover_id = state.input.hover_id;
                state.renderer.render_frame();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let rect = state.renderer.compute_video_rect();
            match state.input.on_left_down(x, y, win_w, win_h, rect) {
                ChromeAction::StartWindowDrag => unsafe {
                    let _ = ReleaseCapture();
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_NCLBUTTONDOWN,
                        WPARAM(HTCAPTION as usize),
                        LPARAM(0),
                    );
                },
                ChromeAction::Redraw => {
                    state.renderer.pressed_id = state.input.pressed_id;
                    state.renderer.render_frame();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let rect = state.renderer.compute_video_rect();
            let act = state.input.on_left_up(x, y, win_w, win_h, rect);
            state.renderer.pressed_id = state.input.pressed_id;
            match act {
                ChromeAction::CloseWindow => {
                    state.alive.store(false, Ordering::Release);
                    state.stop_flag.store(true, Ordering::Release);
                }
                ChromeAction::MinimizeWindow => unsafe {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                },
                ChromeAction::TogglePin => unsafe {
                    state.renderer.is_pinned = !state.renderer.is_pinned;
                    let z_order = if state.renderer.is_pinned {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    };
                    let _ = SetWindowPos(hwnd, Some(z_order), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                    state.renderer.render_frame();
                },
                ChromeAction::Redraw => {
                    state.renderer.render_frame();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            state.input.send_android_command(command_type::BACK);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            state.input.send_android_command(command_type::HOME);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let rect = state.renderer.compute_video_rect();
            state.input.send_scroll_swipe(x, y, delta > 0, rect);
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            state.alive.store(false, Ordering::Release);
            state.stop_flag.store(true, Ordering::Release);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(target_os = "windows")]
fn run_platform_wgpu_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
) {
    use raw_window_handle::{
        RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle,
    };
    use std::num::NonZeroIsize;
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, RegisterClassW,
        SetWindowLongPtrW, ShowWindow, TranslateMessage, CW_USEDEFAULT, GWLP_USERDATA, MSG,
        PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    unsafe {
        let hinstance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(_) => {
                let _ = ready_tx.send(false);
                return;
            }
        };

        let class_name: Vec<u16> = "XiaomiMirrorWgpuWindow\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mirror_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let initial_aspect = query_protocol_video_aspect(&source_ip).unwrap_or(9.0 / 20.0);
        let (init_w, init_h) = compute_window_size_for_aspect(1920, 1080, initial_aspect, 1.0);
        let title_wide: Vec<u16> = format!("{title}\0").encode_utf16().collect();
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            (init_w + 16) as i32,
            (init_h + 39) as i32,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                let _ = ready_tx.send(false);
                return;
            }
        };

        let _ = ShowWindow(hwnd, SW_SHOW);

        let Some(hwnd_nz) = NonZeroIsize::new(hwnd.0 as isize) else {
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(false);
            return;
        };
        let mut win_handle = Win32WindowHandle::new(hwnd_nz);
        win_handle.hinstance = NonZeroIsize::new(hinstance.0 as isize);

        let raw_display = RawDisplayHandle::Windows(WindowsDisplayHandle::new());
        let raw_window = RawWindowHandle::Win32(win_handle);

        let mut renderer = match WgpuMirrorRenderer::new(
            raw_display,
            raw_window,
            init_w,
            init_h,
        ) {
            Ok(r) => r,
            Err(err) => {
                warn!("Failed to initialize Windows wgpu mirror renderer: {err}");
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(false);
                return;
            }
        };

        renderer.source_ip = source_ip.clone();
        renderer.video_aspect = initial_aspect;
        register_mirror_window_open(&source_ip);
        let mut state = Box::new(Win32WindowState {
            renderer,
            input: MirrorInputHandler::new(source_ip.clone()),
            alive: alive.clone(),
            stop_flag: stop_flag.clone(),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&mut *state as *mut Win32WindowState) as isize);

        let _ = ready_tx.send(true);
        state.renderer.render_frame();

        let mut last_seq = 0u64;
        let mut last_window_aspect = initial_aspect;
        let mut msg = MSG::default();
        while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let mut needs_redraw = false;
            if state.input.tick_animation() {
                state.renderer.chrome_anim = state.input.chrome_anim;
                needs_redraw = true;
            }
            if let Some(frame) = mailbox.take_if_newer(&mut last_seq) {
                state.renderer.upload_frame(&frame);
                needs_redraw = true;
            } else {
                if let Some(proto_aspect) = query_protocol_video_aspect(&source_ip) {
                    if !state.renderer.has_video
                        || (proto_aspect > 1.0) != (state.renderer.video_aspect > 1.0)
                    {
                        state.renderer.video_aspect = proto_aspect;
                    }
                }
                if state.renderer.poll_corner_radii_changed() {
                    needs_redraw = true;
                }
            }
            if (state.renderer.video_aspect - last_window_aspect).abs() > 0.06 {
                last_window_aspect = state.renderer.video_aspect;
                let (nw, nh) =
                    compute_window_size_for_aspect(1920, 1080, state.renderer.video_aspect, 1.0);
                state.renderer.resize(nw, nh);
                needs_redraw = true;
            }
            if needs_redraw {
                state.renderer.render_frame();
            } else {
                mailbox.wait_for_newer(last_seq, Duration::from_millis(1));
            }
        }

        alive.store(false, Ordering::Release);
        stop_flag.store(true, Ordering::Release);
        notify_mirror_window_closed(&source_ip);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(state);
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run_platform_wgpu_window(
    _source_ip: String,
    _title: String,
    _mailbox: Arc<LatestFrameMailbox>,
    _alive: Arc<AtomicBool>,
    _stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
) {
    let _ = ready_tx.send(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_bar_hit_test_and_video_aspect_rect() {
        // Bottom 48px is divided into 3 equal buttons (0 = Back, 1 = Home, 2 = Recents)
        assert_eq!(MirrorInputHandler::hit_test_nav_bar(50.0, 1140.0, 504.0, 1168.0), 0);
        assert_eq!(MirrorInputHandler::hit_test_nav_bar(252.0, 1140.0, 504.0, 1168.0), 1);
        assert_eq!(MirrorInputHandler::hit_test_nav_bar(450.0, 1140.0, 504.0, 1168.0), 2);
        // Above nav bar (y < 1120) returns -1 (video canvas)
        assert_eq!(MirrorInputHandler::hit_test_nav_bar(252.0, 500.0, 504.0, 1168.0), -1);
    }

    #[test]
    fn landscape_window_geometry_matches_aspect_without_dead_space() {
        let (pw, ph) = compute_window_size_for_aspect(2560, 1600, 1220.0 / 2656.0, 1.0);
        assert!(pw < ph, "portrait aspect must yield portrait window ({pw}x{ph})");

        let land_aspect = 2656.0 / 1220.0;
        let (lw, lh) = compute_window_size_for_aspect(2560, 1600, land_aspect, 1.0);
        assert!(lw > lh, "landscape aspect must yield landscape window ({lw}x{lh})");

        let bar_h = chrome_bar_height_for_window(lh as f32);
        let avail_w = (lw as f32) - 4.0;
        let avail_h = (lh as f32) - bar_h * 2.0;
        let canvas_aspect = avail_w / avail_h;
        assert!(
            (canvas_aspect - land_aspect).abs() < 0.02,
            "landscape window canvas aspect {canvas_aspect} must tightly fit video aspect {land_aspect}"
        );
    }

    #[test]
    fn in_memory_video_decoder_decodes_h264_idr_frame_to_yuv420p() {
        let Some(mut dec) = MirrorVideoDecoder::new(VideoCodec::H264) else {
            return;
        };
        // Generate a tiny 64x64 H.264 Annex-B IDR frame via ffmpeg if available
        let Ok(output) = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
        else {
            return;
        };
        if !output.status.success() || output.stdout.is_empty() {
            return;
        }
        let mut frames = Vec::new();
        dec.decode_annex_b(&output.stdout, &mut frames);
        assert!(!frames.is_empty(), "expected immediate decoded YUV420P frame");
        let f = &frames[0];
        assert_eq!(f.width, 64);
        assert_eq!(f.height, 64);
        assert_eq!(f.y_plane.len(), 64 * 64);
        assert_eq!(f.u_plane.len(), 32 * 32);
        assert_eq!(f.v_plane.len(), 32 * 32);
    }

    #[test]
    fn wgpu_mirror_window_renders_decoded_h264_frame() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let Some(mut handle) = MirrorWgpuWindowHandle::spawn(
            "127.0.0.1",
            VideoCodec::H264,
            Arc::clone(&stop_flag),
        ) else {
            return;
        };
        if let Ok(output) = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=128x256:rate=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
        {
            if output.status.success() && !output.stdout.is_empty() {
                assert!(handle.write_video_frame(&output.stdout, true));
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        handle.stop();
    }
}
