//! 投屏窗口生命周期及解码线程调度；系统事件、渲染与输入由独立子模块负责。

use super::media::{DecodedYuvFrame, MirrorVideoDecoder};
use super::rtp_receiver::VideoCodec;
use super::window_ipc::{
    HostControl, HostMessage, MIRROR_TOKEN_ENV, MirrorInitStage, WindowEvent, connect_mirror_window,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 宿主等待投屏子进程 IPC 建连握手与子进程读取 `HostControl::Init` 的统一预算。
pub(crate) const MIRROR_IPC_ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);
/// 子进程及进程内 `wgpu` Adapter/Surface/Pipeline 冷启动初始化预算。
pub(crate) const MIRROR_WGPU_READY_TIMEOUT: Duration = Duration::from_secs(9);
/// 宿主等待子进程 `WindowEvent::Ready` 的预算（略长于子进程 1 秒，确保先收到明确 `Failed`）。
pub(crate) const MIRROR_HOST_READY_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// 原生窗口线程返回的初始化结果；失败阶段与说明会沿 IPC 传回宿主，便于定位窗口或适配器问题。
pub(crate) type WgpuReadyResult = Result<(), init_telemetry::MirrorInitFailure>;

const _: () = {
    assert!(MIRROR_IPC_ACCEPT_TIMEOUT.as_secs() >= 5);
    assert!(MIRROR_WGPU_READY_TIMEOUT.as_secs() >= 9);
    assert!(MIRROR_HOST_READY_WAIT_TIMEOUT.as_nanos() > MIRROR_WGPU_READY_TIMEOUT.as_nanos());
};

mod geometry;
pub(crate) mod init_telemetry;
mod input;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod mailbox;
mod renderer;
mod session_control;
pub(crate) use session_control::{
    MirrorSessionContext, MirrorWindowBackend, MirrorWindowControl, RemoteDisplayState,
    RemoteMirrorBridge, dispatch_remote_window_event, request_idr_keyframe_for,
    resolve_mirror_device_title, snapshot_display_state,
};
#[cfg(target_os = "windows")]
mod windows;
#[cfg(any(target_os = "windows", test))]
mod windows_redraw;
#[cfg(any(target_os = "windows", test))]
mod windows_scroll;
#[cfg(target_os = "windows")]
use self::windows::run_platform_wgpu_window;
#[cfg(target_os = "linux")]
use linux::run_platform_wgpu_window;
#[cfg(target_os = "macos")]
use macos::run_platform_wgpu_window;
use mailbox::LatestFrameMailbox;

/// 当投屏子窗口关闭时立即终止对应设备的 RTSP 接收线程、下发 `DESTROY_SCREEN` 并清理会话状态。
pub(crate) fn notify_mirror_window_closed(
    context: &MirrorSessionContext,
    source_ip: &str,
    stop: &Arc<AtomicBool>,
) {
    let backend = MirrorWindowBackend::InProcess(Arc::new(context.clone()));
    notify_mirror_window_closed_backend(&backend, source_ip, stop);
}

/// 窗口后端统一关闭通知：进程内模式回收宿主登记与会话，子进程模式回传 `WindowEvent::Closed`。
pub(crate) fn notify_mirror_window_closed_backend(
    backend: &MirrorWindowBackend,
    source_ip: &str,
    stop: &Arc<AtomicBool>,
) {
    let trimmed = source_ip.trim();
    backend.unregister_window(trimmed, stop);
    session_control::close_session(backend, trimmed, stop);
}

pub struct MirrorWgpuWindowHandle {
    context: Arc<MirrorSessionContext>,
    source_ip: String,
    codec: VideoCodec,
    ready_at: Instant,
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
        let au_queue = Arc::new((
            Mutex::new((VecDeque::<(Vec<u8>, bool)>::with_capacity(8), false)),
            Condvar::new(),
        ));
        let mailbox = Arc::new(LatestFrameMailbox::default());
        let alive = Arc::new(AtomicBool::new(true));

        // 解码器初始化与原生窗口/WGPU 初始化并行执行，缩短冷启动关键路径。
        let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<Option<MirrorVideoDecoder>>(1);
        let dec_init_thread = std::thread::Builder::new()
            .name(format!("mirror-dec-init-{}", source_ip))
            .spawn(move || {
                let t_dec = Instant::now();
                let decoder = MirrorVideoDecoder::new(codec);
                if decoder.is_some() {
                    init_telemetry::log_stage_ok(MirrorInitStage::Decoder, t_dec.elapsed());
                } else {
                    init_telemetry::log_stage_failed(
                        MirrorInitStage::Decoder,
                        t_dec.elapsed(),
                        "service_unavailable",
                        &format!("{codec:?}"),
                    );
                }
                let _ = dec_tx.send(decoder);
            })
            .ok()?;

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
        let title = resolve_mirror_device_title(&context, source_ip);
        let source_ip_owned = source_ip.to_string();
        let source_ip_win = source_ip_owned.clone();

        let alive_win = alive.clone();
        let stop_win = stop_flag.clone();
        let mailbox_win = mailbox.clone();
        let backend_win = MirrorWindowBackend::from(context.clone());

        let win_thread = match std::thread::Builder::new()
            .name(format!("mirror-wgpu-{}", source_ip))
            .spawn(move || {
                run_platform_wgpu_window(
                    source_ip_win,
                    title,
                    mailbox_win,
                    alive_win,
                    stop_win,
                    ready_tx,
                    backend_win,
                );
            }) {
            Ok(handle) => handle,
            Err(_) => {
                let _ = dec_init_thread.join();
                return None;
            }
        };

        // 等待原生窗口与 wgpu surface 初始化完成
        let t_ready = Instant::now();
        let ready = match ready_rx.recv_timeout(MIRROR_WGPU_READY_TIMEOUT) {
            Ok(Ok(())) => {
                tracing::info!(
                    elapsed_ms = init_telemetry::duration_ms(t_ready.elapsed()),
                    "进程内 WGPU 投屏窗口初始化就绪"
                );
                true
            }
            Ok(Err(failure)) => {
                init_telemetry::log_host_subprocess_failed(
                    failure.stage,
                    t_ready.elapsed(),
                    &failure.reason,
                    source_ip,
                );
                false
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_ready.elapsed()),
                    code = "timeout",
                    source_ip,
                    ?codec,
                    "等待进程内 WGPU 投屏窗口初始化结果超时"
                );
                false
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                tracing::warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_ready.elapsed()),
                    code = "disconnected",
                    source_ip,
                    ?codec,
                    "进程内 WGPU 投屏窗口初始化线程提前退出"
                );
                false
            }
        };
        if !ready {
            alive.store(false, Ordering::Release);
            mailbox.notify_waiters();
            let _ = win_thread.join();
            let _ = dec_init_thread.join();
            return None;
        }

        let decoder = dec_rx.recv().ok().flatten();
        let _ = dec_init_thread.join();
        let Some(decoder) = decoder else {
            alive.store(false, Ordering::Release);
            mailbox.notify_waiters();
            let _ = win_thread.join();
            return None;
        };

        // 启动后台视频解码线程，将解码后的最新 YUV420P 帧推入 `LatestFrameMailbox` 并立即唤醒渲染线程
        let au_queue_dec = au_queue.clone();
        let alive_dec = alive.clone();
        let mailbox_dec = mailbox.clone();
        let source_ip_dec = source_ip_owned.clone();
        let backend_dec = MirrorWindowBackend::from(context.clone());
        let dec_thread = std::thread::Builder::new()
            .name(format!("mirror-dec-{}", source_ip))
            .spawn(move || {
                let mut decoder = decoder;
                let mut decoded_frames = Vec::with_capacity(4);
                let mut need_keyframe = true;
                let (lock, cvar) = &*au_queue_dec;
                loop {
                    let aus = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.0.is_empty() && !guard.1 {
                            let Ok(next_guard) = cvar.wait(guard) else {
                                return;
                            };
                            guard = next_guard;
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
                            session_control::request_idr_keyframe_for(&backend_dec, &source_ip_dec);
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
            ready_at: Instant::now(),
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
            if !self.first_frame_sent {
                init_telemetry::log_first_keyframe_sent(self.ready_at.elapsed());
            }
            self.first_frame_sent = true;
            self.awaiting_keyframe = false;
        } else if !self.first_frame_sent || self.awaiting_keyframe {
            let backend = MirrorWindowBackend::from(self.context.clone());
            session_control::request_idr_keyframe_for(&backend, &self.source_ip);
            return true;
        }

        let (lock, cvar) = &*self.au_queue;
        let Ok(mut guard) = lock.lock() else {
            return false;
        };
        if is_keyframe && !guard.0.is_empty() {
            // 新关键帧到达时立即丢弃尚未解码的旧帧，避免积压帧抬高玻璃到玻璃延迟。
            guard.0.clear();
        } else if !is_keyframe && guard.0.len() >= 6 {
            // 超过约 100ms（6 帧）未解码 P 帧积压时立即削峰并请求新 IDR，防止网络抖动演化为持续高延迟。
            guard.0.clear();
            self.awaiting_keyframe = true;
            let backend = MirrorWindowBackend::from(self.context.clone());
            session_control::request_idr_keyframe_for(&backend, &self.source_ip);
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

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn run_platform_wgpu_window(
    _source_ip: String,
    _title: String,
    _mailbox: Arc<LatestFrameMailbox>,
    _alive: Arc<AtomicBool>,
    _stop_flag: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<WgpuReadyResult>,
    _context: MirrorWindowBackend,
) {
    let _ = ready_tx.send(Err(init_telemetry::MirrorInitFailure::new(
        MirrorInitStage::NativeWindow,
        "当前平台不支持 WGPU 投屏窗口",
    )));
}

/// 顺序向宿主回传窗口事件；写出终结事件（`Closed` / `Failed`）后立即退出并释放写端，
/// 防止 `bridge` 或读线程仍持有 `event_tx` 克隆导致 `writer_thread.join()` 阻塞。
fn run_window_event_writer_loop(
    event_rx: std::sync::mpsc::Receiver<WindowEvent>,
    mut ipc_writer: super::window_ipc::MirrorIpcWriter,
) {
    for event in event_rx {
        let is_terminal = matches!(event, WindowEvent::Closed | WindowEvent::Failed { .. });
        if ipc_writer.write_window_event(&event).is_err() || is_terminal {
            break;
        }
    }
    drop(ipc_writer);
}

/// 独立 `--mirror-window` 子进程入口：在独立进程中承载硬件解码与 wgpu 渲染，退出时彻底释放 GPU 驱动内存。
pub fn run_mirror_window_process(endpoint: &str, data_dir: &Path) {
    let _logging = crate::host::logging::init_logging(data_dir, crate::host::logging::Role::Mirror);
    let t_proc = Instant::now();

    let Ok(token) = std::env::var(MIRROR_TOKEN_ENV) else {
        tracing::error!(
            code = "invalid_argument",
            "--mirror-window 缺少环境变量 {MIRROR_TOKEN_ENV}"
        );
        return;
    };

    let t_conn = Instant::now();
    let (mut ipc_reader, ipc_writer) = match connect_mirror_window(endpoint, &token) {
        Ok(pair) => {
            init_telemetry::log_stage_ok(MirrorInitStage::IpcConnect, t_conn.elapsed());
            pair
        }
        Err(err) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::IpcConnect,
                t_conn.elapsed(),
                init_telemetry::io_error_reason_code(&err),
                &err,
            );
            return;
        }
    };

    let _ = ipc_reader.set_read_timeout(Some(MIRROR_IPC_ACCEPT_TIMEOUT));
    let t_init = Instant::now();
    let init = match ipc_reader.read_host_message() {
        Ok(Some(HostMessage::Control(HostControl::Init {
            title,
            source_ip,
            codec,
            initial_aspect,
            audio_enabled,
            corner_radii_cfg,
            phone_locked,
            unlock_in_progress,
            focus_generation,
        }))) => {
            init_telemetry::log_stage_ok(MirrorInitStage::InitRecv, t_init.elapsed());
            (
                title,
                source_ip,
                VideoCodec::from(codec),
                initial_aspect,
                audio_enabled,
                corner_radii_cfg,
                phone_locked,
                unlock_in_progress,
                focus_generation,
            )
        }
        Ok(other) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::InitRecv,
                t_init.elapsed(),
                "invalid_state",
                &format!("{other:?}"),
            );
            return;
        }
        Err(err) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::InitRecv,
                t_init.elapsed(),
                init_telemetry::io_error_reason_code(&err),
                &err,
            );
            return;
        }
    };
    let _ = ipc_reader.set_read_timeout(None);

    let (
        title,
        source_ip,
        codec,
        initial_aspect,
        audio_enabled,
        corner_radii_cfg,
        phone_locked,
        unlock_in_progress,
        focus_generation,
    ) = init;
    let (event_tx, event_rx) = std::sync::mpsc::channel::<WindowEvent>();
    let bridge = RemoteMirrorBridge::new(
        RemoteDisplayState {
            aspect: initial_aspect,
            audio_enabled,
            corner_radii_cfg,
            phone_locked,
            unlock_in_progress,
            focus_generation,
        },
        event_tx.clone(),
    );
    let backend = MirrorWindowBackend::Remote(Arc::clone(&bridge));
    let mailbox = Arc::new(LatestFrameMailbox::default());
    let alive = Arc::new(AtomicBool::new(true));
    let stop_flag = Arc::new(AtomicBool::new(false));

    // IPC 写线程：将反控与生命周期事件顺序回传宿主。
    let writer_thread = std::thread::Builder::new()
        .name("mirror-win-ipc-tx".into())
        .spawn(move || {
            run_window_event_writer_loop(event_rx, ipc_writer);
        })
        .ok();

    // 解码器初始化与窗口/WGPU 初始化并行执行；初始化结果经 `dec_ready_rx` 交由就绪转发线程统一收敛。
    let (dec_ready_tx, dec_ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);

    // IPC 读 + 视频解码线程：先并行初始化解码器，再接收二进制视频帧写入 LatestFrameMailbox，同时同步显示状态与停机信号。
    let reader_mailbox = Arc::clone(&mailbox);
    let reader_alive = Arc::clone(&alive);
    let reader_stop = Arc::clone(&stop_flag);
    let reader_bridge = Arc::clone(&bridge);
    let reader_event_tx = event_tx.clone();
    let _reader_thread = std::thread::Builder::new()
        .name("mirror-win-ipc-rx".into())
        .spawn(move || {
            let t_dec = Instant::now();
            let Some(mut decoder) = MirrorVideoDecoder::new(codec) else {
                let reason = format!("初始化视频解码器失败: {codec:?}");
                init_telemetry::log_stage_failed(
                    MirrorInitStage::Decoder,
                    t_dec.elapsed(),
                    "service_unavailable",
                    &reason,
                );
                let _ = dec_ready_tx.send(Err(init_telemetry::MirrorInitFailure::new(
                    MirrorInitStage::Decoder,
                    reason,
                )));
                return;
            };
            init_telemetry::log_stage_ok(MirrorInitStage::Decoder, t_dec.elapsed());
            let _ = dec_ready_tx.send(Ok(()));

            let mut decoded_frames = Vec::with_capacity(4);
            let mut need_keyframe = true;
            loop {
                match ipc_reader.read_host_message() {
                    Ok(Some(HostMessage::VideoFrame { is_keyframe, data })) => {
                        if is_keyframe {
                            need_keyframe = false;
                        } else if need_keyframe {
                            continue;
                        }
                        decoded_frames.clear();
                        if !decoder.decode_annex_b_opts(&data, true, &mut decoded_frames) {
                            need_keyframe = true;
                            let _ = reader_event_tx.send(WindowEvent::RequestIdr);
                            continue;
                        }
                        if let Some(latest) = decoded_frames.pop() {
                            reader_mailbox.publish(latest);
                        }
                    }
                    Ok(Some(HostMessage::Control(HostControl::DisplayState {
                        aspect,
                        audio_enabled,
                        corner_radii_cfg,
                        phone_locked,
                        unlock_in_progress,
                        focus_generation,
                    }))) => {
                        reader_bridge.update_display_state(
                            aspect,
                            audio_enabled,
                            corner_radii_cfg,
                            phone_locked,
                            unlock_in_progress,
                            focus_generation,
                        );
                        reader_mailbox.notify_waiters();
                    }
                    Ok(Some(HostMessage::Control(HostControl::Stop))) | Ok(None) | Err(_) => {
                        reader_stop.store(true, Ordering::Release);
                        reader_alive.store(false, Ordering::Release);
                        reader_mailbox.notify_waiters();
                        break;
                    }
                    Ok(Some(HostMessage::Control(HostControl::Init { .. }))) => {}
                }
            }
        });

    let window_ready = run_subprocess_platform_window(
        source_ip,
        title,
        mailbox,
        Arc::clone(&alive),
        Arc::clone(&stop_flag),
        backend,
        event_tx.clone(),
        dec_ready_rx,
        t_proc,
    );

    alive.store(false, Ordering::Release);
    stop_flag.store(true, Ordering::Release);
    if window_ready {
        let _ = event_tx.send(WindowEvent::Closed);
    }
    drop(event_tx);
    if let Some(handle) = writer_thread {
        let _ = handle.join();
    }
}

/// 启动窗口与解码器初始化结果转发线程，返回值表示是否已成功发出 `WindowEvent::Ready`。
/// 窗口主循环结束后必须 `join` 该线程，保证 `WindowEvent::Failed` 在进程收尾前已入队，
/// 避免被 `WindowEvent::Closed` 抢跑截断。
fn spawn_ready_forwarder(
    ready_rx: std::sync::mpsc::Receiver<WgpuReadyResult>,
    dec_ready_rx: Option<std::sync::mpsc::Receiver<WgpuReadyResult>>,
    event_tx: std::sync::mpsc::Sender<WindowEvent>,
    on_decoder_failed: Option<(Arc<AtomicBool>, Arc<AtomicBool>, Arc<LatestFrameMailbox>)>,
    timeout: Duration,
    timeout_label: &'static str,
    started_at: Instant,
) -> std::io::Result<std::thread::JoinHandle<bool>> {
    std::thread::Builder::new()
        .name("mirror-win-ready-fwd".into())
        .spawn(move || {
            let t_wait = Instant::now();
            match ready_rx.recv_timeout(timeout) {
                Ok(Ok(())) => {
                    if let Some(dec_rx) = dec_ready_rx {
                        let remaining = timeout
                            .saturating_sub(t_wait.elapsed())
                            .max(Duration::from_secs(2));
                        let dec_res = match dec_rx.recv_timeout(remaining) {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(failure)) => Err(failure),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                init_telemetry::log_stage_failed(
                                    MirrorInitStage::Decoder,
                                    t_wait.elapsed(),
                                    "timeout",
                                    &"decoder_init_timeout",
                                );
                                Err(init_telemetry::MirrorInitFailure::new(
                                    MirrorInitStage::Decoder,
                                    "初始化视频解码器超时",
                                ))
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                init_telemetry::log_stage_failed(
                                    MirrorInitStage::Decoder,
                                    t_wait.elapsed(),
                                    "disconnected",
                                    &"decoder_init_disconnected",
                                );
                                Err(init_telemetry::MirrorInitFailure::new(
                                    MirrorInitStage::Decoder,
                                    "视频解码器初始化线程提前退出",
                                ))
                            }
                        };
                        if let Err(failure) = dec_res {
                            let _ = event_tx.send(WindowEvent::Failed {
                                reason: failure.reason,
                                stage: failure.stage,
                            });
                            if let Some((alive, stop_flag, mailbox)) = on_decoder_failed {
                                alive.store(false, Ordering::Release);
                                stop_flag.store(true, Ordering::Release);
                                mailbox.notify_waiters();
                            }
                            return false;
                        }
                    }
                    tracing::info!(
                        elapsed_ms = init_telemetry::duration_ms(started_at.elapsed()),
                        "投屏子进程初始化就绪，发送 Ready"
                    );
                    let _ = event_tx.send(WindowEvent::Ready);
                    true
                }
                Ok(Err(failure)) => {
                    let _ = event_tx.send(WindowEvent::Failed {
                        reason: failure.reason,
                        stage: failure.stage,
                    });
                    false
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    init_telemetry::log_stage_failed(
                        MirrorInitStage::ReadyForward,
                        t_wait.elapsed(),
                        "timeout",
                        &timeout_label,
                    );
                    let _ = event_tx.send(WindowEvent::Failed {
                        reason: format!("{timeout_label}: timeout"),
                        stage: MirrorInitStage::ReadyForward,
                    });
                    false
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    init_telemetry::log_stage_failed(
                        MirrorInitStage::ReadyForward,
                        t_wait.elapsed(),
                        "disconnected",
                        &timeout_label,
                    );
                    let _ = event_tx.send(WindowEvent::Failed {
                        reason: format!("{timeout_label}: disconnected"),
                        stage: MirrorInitStage::ReadyForward,
                    });
                    false
                }
            }
        })
}

#[cfg(target_os = "macos")]
fn run_subprocess_platform_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    backend: MirrorWindowBackend,
    event_tx: std::sync::mpsc::Sender<WindowEvent>,
    dec_ready_rx: std::sync::mpsc::Receiver<WgpuReadyResult>,
    started_at: Instant,
) -> bool {
    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{ClassType, MainThreadMarker, msg_send};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
    };
    use objc2_foundation::NSPoint;

    let Some(mtm) = MainThreadMarker::new() else {
        let reason = "macOS 投屏窗口子进程必须在主线程启动";
        init_telemetry::log_stage_failed(
            MirrorInitStage::NativeWindow,
            started_at.elapsed(),
            "invalid_state",
            &reason,
        );
        let _ = event_tx.send(WindowEvent::Failed {
            reason: reason.into(),
            stage: MirrorInitStage::NativeWindow,
        });
        return false;
    };

    let app = NSApplication::sharedApplication(mtm);
    // 投屏子进程与 `--ui` 共享同一 `.app` Bundle，保持 `Accessory` 避免产生第二个重复 Dock 图标；
    // 窗口仍可通过 `activateIgnoringOtherApps` 与点击正常获焦。
    if !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory) {
        tracing::warn!("macOS 投屏窗口子进程切换 Accessory 激活策略未生效");
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
    let ready_fwd = match spawn_ready_forwarder(
        ready_rx,
        Some(dec_ready_rx),
        event_tx.clone(),
        Some((Arc::clone(&alive), Arc::clone(&stop_flag), Arc::clone(&mailbox))),
        MIRROR_WGPU_READY_TIMEOUT,
        "等待 macOS WGPU 投屏窗口初始化结果失败",
        started_at,
    ) {
        Ok(handle) => handle,
        Err(err) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::ReadyForward,
                started_at.elapsed(),
                init_telemetry::io_error_reason_code(&err),
                &err,
            );
            let _ = event_tx.send(WindowEvent::Failed {
                reason: format!("启动投屏窗口就绪转发线程失败: {err}"),
                stage: MirrorInitStage::ReadyForward,
            });
            return false;
        }
    };

    // 派发到主队列后在 `app.run()` 进入运行循环的第一时间启动工作线程，保证 `is_appkit_running()` 为真。
    DispatchQueue::main().exec_async(move || {
        let _ = std::thread::Builder::new()
            .name("mirror-wgpu-subproc".into())
            .spawn(move || {
                run_platform_wgpu_window(
                    source_ip,
                    title,
                    mailbox,
                    alive,
                    stop_flag,
                    ready_tx,
                    backend,
                );
                DispatchQueue::main().exec_async(|| {
                    if let Some(mtm) = MainThreadMarker::new() {
                        let app = NSApplication::sharedApplication(mtm);
                        app.stop(None);
                        // SAFETY: 已在主线程持有 `MainThreadMarker`，按 AppKit `NSEvent` 类方法签名构造合成事件以立即唤醒 `app.run()` 退出循环。
                        let event: Option<Retained<NSEvent>> = unsafe {
                            msg_send![
                                NSEvent::class(),
                                otherEventWithType: NSEventType::ApplicationDefined,
                                location: NSPoint::new(0.0, 0.0),
                                modifierFlags: NSEventModifierFlags::empty(),
                                timestamp: 0.0f64,
                                windowNumber: 0isize,
                                context: std::ptr::null::<AnyObject>(),
                                subtype: 0i16,
                                data1: 0isize,
                                data2: 0isize,
                            ]
                        };
                        if let Some(event) = event {
                            app.postEvent_atStart(&event, true);
                        }
                    }
                });
            });
    });

    app.run();
    ready_fwd.join().unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
fn run_subprocess_platform_window(
    source_ip: String,
    title: String,
    mailbox: Arc<LatestFrameMailbox>,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    backend: MirrorWindowBackend,
    event_tx: std::sync::mpsc::Sender<WindowEvent>,
    dec_ready_rx: std::sync::mpsc::Receiver<WgpuReadyResult>,
    started_at: Instant,
) -> bool {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
    let ready_fwd = match spawn_ready_forwarder(
        ready_rx,
        Some(dec_ready_rx),
        event_tx.clone(),
        Some((Arc::clone(&alive), Arc::clone(&stop_flag), Arc::clone(&mailbox))),
        MIRROR_WGPU_READY_TIMEOUT,
        "等待 WGPU 投屏窗口初始化结果失败",
        started_at,
    ) {
        Ok(handle) => handle,
        Err(err) => {
            init_telemetry::log_stage_failed(
                MirrorInitStage::ReadyForward,
                started_at.elapsed(),
                init_telemetry::io_error_reason_code(&err),
                &err,
            );
            let _ = event_tx.send(WindowEvent::Failed {
                reason: format!("启动投屏窗口就绪转发线程失败: {err}"),
                stage: MirrorInitStage::ReadyForward,
            });
            return false;
        }
    };

    run_platform_wgpu_window(
        source_ip, title, mailbox, alive, stop_flag, ready_tx, backend,
    );
    ready_fwd.join().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::geometry::{
        chrome_bar_height_for_window, compute_window_size_for_aspect,
        compute_window_size_for_display,
    };
    use super::*;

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
        let avail_w = (lw as f32) - 2.0 * super::geometry::video_side_inset();
        let avail_h = (lh as f32) - bar_h * 2.0;
        let canvas_aspect = avail_w / avail_h;
        assert!(
            (canvas_aspect - land_aspect).abs() < 0.02,
            "landscape window canvas aspect {canvas_aspect} must tightly fit video aspect {land_aspect}"
        );
    }

    #[test]
    fn retina_window_geometry_matches_renderer_physical_chrome_for_portrait_and_landscape() {
        let backing_scale = 2.0_f32;
        let titlebar_pt = 28.0_f32;

        for (screen_w, screen_h) in [(1512_u32, 920_u32), (1728_u32, 1051_u32)] {
            for aspect in [1220.0 / 2656.0, 3048.0 / 2032.0, 2656.0 / 1220.0] {
                let (win_w_pt, win_h_pt) = compute_window_size_for_display(
                    screen_w,
                    screen_h,
                    aspect,
                    1.0,
                    backing_scale,
                    titlebar_pt,
                );
                let phys_w = (win_w_pt as f32) * backing_scale;
                let phys_h = (win_h_pt as f32) * backing_scale;
                let top_h = titlebar_pt * backing_scale;
                let bar_h = chrome_bar_height_for_window(phys_h);
                let avail_w = phys_w - 2.0 * super::geometry::video_side_inset();
                let avail_h = phys_h - top_h - bar_h;
                let canvas_aspect = avail_w / avail_h;
                assert!(
                    (canvas_aspect - aspect).abs() < 0.015,
                    "screen {screen_w}x{screen_h} aspect {aspect:.4}: window {win_w_pt}x{win_h_pt}pt gives canvas {canvas_aspect:.4}"
                );
                if aspect > 1.0 {
                    assert!(
                        win_w_pt < 920,
                        "landscape window on {screen_w}x{screen_h} should stay compact (~51% width), got {win_w_pt}pt"
                    );
                }
            }
        }
    }

    #[test]
    fn window_event_writer_exits_on_terminal_events_despite_extra_sender_clones() {
        use super::super::window_ipc::{MirrorIpcServer, connect_mirror_window};

        for terminal_event in [
            WindowEvent::Closed,
            WindowEvent::Failed {
                reason: "mock-init-error".into(),
                stage: MirrorInitStage::Adapter,
            },
        ] {
            let base_dir = cfg!(unix).then(|| Path::new("/tmp"));
            let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
            let endpoint = server.endpoint().to_string();
            let token = server.token().to_string();

            let (event_tx, event_rx) = std::sync::mpsc::channel::<WindowEvent>();
            // 模拟 bridge 或 reader_thread 仍持有的额外发送端克隆。
            let _extra_clone = event_tx.clone();

            let client_thread = std::thread::spawn(move || {
                let (reader, writer) =
                    connect_mirror_window(&endpoint, &token).expect("客户端握手连接");
                drop(reader);
                run_window_event_writer_loop(event_rx, writer);
            });

            let (mut host_reader, _host_writer) = server
                .accept_with_timeout(Duration::from_secs(2))
                .expect("宿主接受连接");
            let _ = host_reader.set_read_timeout(Some(Duration::from_secs(2)));

            event_tx
                .send(terminal_event.clone())
                .expect("发送终结事件");
            assert_eq!(
                host_reader.read_window_event().expect("读取终结事件"),
                Some(terminal_event)
            );
            // 写线程退出并 drop ipc_writer 后，宿主读端应立即感知 EOF，即使 _extra_clone 仍存活。
            assert_eq!(
                host_reader.read_window_event().expect("读取写端释放后的 EOF"),
                None
            );
            client_thread.join().expect("写线程应在终结事件后立即退出");
            drop(_extra_clone);
        }
    }

    #[test]
    fn subprocess_init_failure_delivers_failed_reason_without_closed_race() {
        use super::super::window_ipc::{MirrorIpcServer, connect_mirror_window};

        for _ in 0..20 {
            let base_dir = cfg!(unix).then(|| Path::new("/tmp"));
            let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
            let endpoint = server.endpoint().to_string();
            let token = server.token().to_string();

            let (event_tx, event_rx) = std::sync::mpsc::channel::<WindowEvent>();
            let writer_thread = std::thread::spawn(move || {
                let (reader, writer) =
                    connect_mirror_window(&endpoint, &token).expect("客户端握手连接");
                drop(reader);
                run_window_event_writer_loop(event_rx, writer);
            });

            let (mut host_reader, _host_writer) = server
                .accept_with_timeout(Duration::from_secs(2))
                .expect("宿主接受连接");
            let _ = host_reader.set_read_timeout(Some(Duration::from_secs(2)));

            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
            let ready_fwd = spawn_ready_forwarder(
                ready_rx,
                None,
                event_tx.clone(),
                None,
                Duration::from_secs(2),
                "等待 WGPU 投屏窗口初始化结果失败",
                Instant::now(),
            )
            .expect("启动就绪转发线程");

            ready_tx
                .send(Err(init_telemetry::MirrorInitFailure::new(
                    MirrorInitStage::Adapter,
                    "mock-adapter-error",
                )))
                .expect("发送初始化失败原因");
            drop(ready_tx);

            let window_ready = ready_fwd.join().expect("等待就绪转发线程退出");
            assert!(!window_ready);
            if window_ready {
                let _ = event_tx.send(WindowEvent::Closed);
            }
            drop(event_tx);
            writer_thread.join().expect("等待事件写线程退出");

            assert_eq!(
                host_reader.read_window_event().expect("读取失败事件"),
                Some(WindowEvent::Failed {
                    reason: "mock-adapter-error".into(),
                    stage: MirrorInitStage::Adapter,
                })
            );
            assert_eq!(
                host_reader.read_window_event().expect("读取终结后的 EOF"),
                None
            );
        }
    }

    #[test]
    fn ready_forwarder_timeout_reports_ready_forward_stage() {
        let (_ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
        let (event_tx, event_rx) = std::sync::mpsc::channel::<WindowEvent>();
        let ready_fwd = spawn_ready_forwarder(
            ready_rx,
            None,
            event_tx,
            None,
            Duration::from_millis(20),
            "等待 WGPU 投屏窗口初始化结果失败",
            Instant::now(),
        )
        .expect("启动就绪转发线程");

        let window_ready = ready_fwd.join().expect("等待就绪转发线程退出");
        assert!(!window_ready);
        let event = event_rx.recv().expect("应收到超时失败事件");
        assert!(matches!(
            event,
            WindowEvent::Failed {
                stage: MirrorInitStage::ReadyForward,
                ..
            }
        ));
    }

    #[test]
    fn ready_forwarder_reports_decoder_stage_when_parallel_decoder_init_fails() {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
        let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<WgpuReadyResult>(1);
        let (event_tx, event_rx) = std::sync::mpsc::channel::<WindowEvent>();
        let alive = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mailbox = Arc::new(LatestFrameMailbox::default());

        let ready_fwd = spawn_ready_forwarder(
            ready_rx,
            Some(dec_rx),
            event_tx,
            Some((Arc::clone(&alive), Arc::clone(&stop_flag), Arc::clone(&mailbox))),
            Duration::from_secs(2),
            "等待 WGPU 投屏窗口初始化结果失败",
            Instant::now(),
        )
        .expect("启动就绪转发线程");

        ready_tx.send(Ok(())).expect("窗口就绪");
        dec_tx
            .send(Err(init_telemetry::MirrorInitFailure::new(
                MirrorInitStage::Decoder,
                "mock-decoder-error",
            )))
            .expect("解码器失败");

        let window_ready = ready_fwd.join().expect("等待就绪转发线程退出");
        assert!(!window_ready);
        assert!(!alive.load(Ordering::Acquire));
        assert!(stop_flag.load(Ordering::Acquire));
        assert_eq!(
            event_rx.recv().expect("应收到解码器失败事件"),
            WindowEvent::Failed {
                reason: "mock-decoder-error".into(),
                stage: MirrorInitStage::Decoder,
            }
        );
    }
}
