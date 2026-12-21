//! 投屏窗口生命周期及解码线程调度；系统事件、渲染与输入由独立子模块负责。

use super::media::{DecodedYuvFrame, MirrorVideoDecoder};
use super::rtp_receiver::VideoCodec;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod geometry;
mod input;
#[cfg(target_os = "linux")]
mod linux;
mod mailbox;
mod renderer;
mod session_control;
pub(crate) use session_control::{resolve_mirror_device_title, MirrorSessionContext};
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use self::windows::run_platform_wgpu_window;
#[cfg(test)]
use input::MirrorInputHandler;
#[cfg(target_os = "linux")]
use linux::run_platform_wgpu_window;
use mailbox::LatestFrameMailbox;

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
pub(crate) fn notify_mirror_window_closed(context: &MirrorSessionContext, source_ip: &str) {
    let trimmed = source_ip.trim();
    if !trimmed.is_empty() {
        ACTIVE_MIRROR_WINDOW_IPS.write().unwrap().remove(trimmed);
    }
    session_control::close_session(context, trimmed);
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

pub struct MirrorWgpuWindowHandle {
    context: Arc<MirrorSessionContext>,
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
    pub fn spawn(source_ip: &str, codec: VideoCodec, stop_flag: Arc<AtomicBool>, context: Arc<MirrorSessionContext>) -> Option<Self> {
        let decoder = MirrorVideoDecoder::new(codec)?;
        let au_queue = Arc::new((
            Mutex::new((VecDeque::<(Vec<u8>, bool)>::with_capacity(8), false)),
            Condvar::new(),
        ));
        let mailbox = Arc::new(LatestFrameMailbox::default());
        let alive = Arc::new(AtomicBool::new(true));

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let title = resolve_mirror_device_title(&context, source_ip);
        let source_ip_owned = source_ip.to_string();
        let source_ip_win = source_ip_owned.clone();

        let alive_win = alive.clone();
        let stop_win = stop_flag.clone();
        let mailbox_win = mailbox.clone();
        let context_win = context.clone();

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
                    context_win,
                );
            })
            .ok()?;

        // 等待原生窗口与 wgpu surface 初始化完成（最长 3 秒）
        if !ready_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or(false)
        {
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
        let context_dec = context.clone();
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
                            session_control::request_idr_keyframe_for(&context_dec, &source_ip_dec);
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
            context,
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
            session_control::request_idr_keyframe_for(&self.context, &self.source_ip);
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
            session_control::request_idr_keyframe_for(&self.context, &self.source_ip);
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

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run_platform_wgpu_window(
    _source_ip: String,
    _title: String,
    _mailbox: Arc<LatestFrameMailbox>,
    _alive: Arc<AtomicBool>,
    _stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<bool>,
    _context: Arc<MirrorSessionContext>,
) {
    let _ = ready_tx.send(false);
}

#[cfg(test)]
mod tests {
    use super::geometry::{chrome_bar_height_for_window, compute_window_size_for_aspect};
    use super::*;

    #[test]
    fn nav_bar_hit_test_and_video_aspect_rect() {
        // 底部导航栏均分为三个按钮，按索引命中。
        assert_eq!(
            MirrorInputHandler::hit_test_nav_bar(50.0, 1140.0, 504.0, 1168.0),
            0
        );
        assert_eq!(
            MirrorInputHandler::hit_test_nav_bar(252.0, 1140.0, 504.0, 1168.0),
            1
        );
        assert_eq!(
            MirrorInputHandler::hit_test_nav_bar(450.0, 1140.0, 504.0, 1168.0),
            2
        );
        // 视频区不命中导航按钮。
        assert_eq!(
            MirrorInputHandler::hit_test_nav_bar(252.0, 500.0, 504.0, 1168.0),
            -1
        );
    }

    #[test]
    fn landscape_window_geometry_matches_aspect_without_dead_space() {
        let (pw, ph) = compute_window_size_for_aspect(2560, 1600, 1220.0 / 2656.0, 1.0);
        assert!(
            pw < ph,
            "portrait aspect must yield portrait window ({pw}x{ph})"
        );

        let land_aspect = 2656.0 / 1220.0;
        let (lw, lh) = compute_window_size_for_aspect(2560, 1600, land_aspect, 1.0);
        assert!(
            lw > lh,
            "landscape aspect must yield landscape window ({lw}x{lh})"
        );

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
        // ffmpeg 可用时生成 64×64 H.264 Annex-B IDR 测试帧。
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
        assert!(
            !frames.is_empty(),
            "expected immediate decoded YUV420P frame"
        );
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
        let Some(mut handle) =
            MirrorWgpuWindowHandle::spawn("127.0.0.1", VideoCodec::H264, Arc::clone(&stop_flag), Arc::new(MirrorSessionContext::default()))
        else {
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
