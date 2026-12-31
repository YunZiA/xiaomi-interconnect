//! 媒体输出窗口及独立 WGPU 渲染进程。

use super::*;
use std::sync::Mutex;
use crate::services::mirror::wgpu_window::{
    init_telemetry::{self, HostHandshakePhase},
    MIRROR_HOST_READY_WAIT_TIMEOUT, MIRROR_IPC_ACCEPT_TIMEOUT, MirrorSessionContext,
    MirrorWindowBackend, MirrorWindowControl, dispatch_remote_window_event,
    notify_mirror_window_closed_backend, request_idr_keyframe_for, resolve_mirror_device_title,
    snapshot_display_state,
};
use crate::services::mirror::window_ipc::{
    HostControl, MIRROR_TOKEN_ENV, MirrorIpcInterrupt, MirrorIpcServer, WindowEvent,
};

pub(super) enum VideoWindowProcess {
    Subprocess(SubprocessMirrorWindowHandle),
    Wgpu(crate::services::mirror::wgpu_window::MirrorWgpuWindowHandle),
}

impl VideoWindowProcess {
    pub(super) fn codec(&self) -> VideoCodec {
        match self {
            Self::Subprocess(s) => s.codec(),
            Self::Wgpu(w) => w.codec(),
        }
    }

    pub(super) fn spawn_annex_b(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
        context: Arc<MirrorSessionContext>,
    ) -> Option<Self> {
        let t_total = std::time::Instant::now();
        let spawned = if context.prefer_subprocess {
            // 生产后台始终使用独立 WGPU 窗口。初始化失败时结束当前媒体会话，不能暴露外部播放器窗口。
            if let Some(subproc) = SubprocessMirrorWindowHandle::spawn(
                source_ip,
                codec,
                Arc::clone(&stop_flag),
                context.clone(),
            ) {
                init_telemetry::log_window_ready(t_total.elapsed());
                info!(
                    elapsed_ms = init_telemetry::duration_ms(t_total.elapsed()),
                    source_ip,
                    ?codec,
                    "Opened isolated --mirror-window wgpu subprocess"
                );
                Some(Self::Subprocess(subproc))
            } else {
                warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_total.elapsed()),
                    %source_ip,
                    ?codec,
                    "独立 WGPU 投屏窗口初始化失败，不回退到外部播放器"
                );
                None
            }
        } else if let Some(wgpu_win) =
            crate::services::mirror::wgpu_window::MirrorWgpuWindowHandle::spawn(
                source_ip,
                codec,
                Arc::clone(&stop_flag),
                context.clone(),
            )
        {
            init_telemetry::log_window_ready(t_total.elapsed());
            info!(
                elapsed_ms = init_telemetry::duration_ms(t_total.elapsed()),
                source_ip,
                ?codec,
                "Opened native wgpu YUV420P mirror window"
            );
            Some(Self::Wgpu(wgpu_win))
        } else {
            warn!(
                elapsed_ms = init_telemetry::duration_ms(t_total.elapsed()),
                %source_ip,
                ?codec,
                "进程内 WGPU 投屏窗口初始化失败，不回退到外部播放器"
            );
            None
        };
        if spawned.is_none() {
            // WGPU 窗口失败时立即置停机信号，防止投屏流在无窗口状态下继续消耗资源。
            stop_flag.store(true, Ordering::Release);
        }
        spawned
    }

    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Subprocess(s) => s.is_alive(),
            Self::Wgpu(w) => w.is_alive(),
        }
    }

    pub(super) fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        match self {
            Self::Subprocess(s) => s.write_video_frame(annex_b, is_keyframe),
            Self::Wgpu(w) => w.write_video_frame(annex_b, is_keyframe),
        }
    }
}

/// 独立 `--mirror-window` 投屏渲染子进程句柄（宿主侧）。
pub(super) struct SubprocessMirrorWindowHandle {
    context: Arc<MirrorSessionContext>,
    source_ip: String,
    codec: VideoCodec,
    ready_at: std::time::Instant,
    first_frame_sent: bool,
    awaiting_keyframe: bool,
    au_queue: Arc<(
        Mutex<(std::collections::VecDeque<(Vec<u8>, bool)>, bool)>,
        std::sync::Condvar,
    )>,
    alive: Arc<AtomicBool>,
    ipc_interrupt: MirrorIpcInterrupt,
    child: std::process::Child,
    writer_thread: Option<std::thread::JoinHandle<()>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

impl SubprocessMirrorWindowHandle {
    fn spawn(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
        context: Arc<MirrorSessionContext>,
    ) -> Option<Self> {
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let t_bind = Instant::now();
        let server = match MirrorIpcServer::bind(context.data_dir.as_deref()) {
            Ok(server) => server,
            Err(err) => {
                warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_bind.elapsed()),
                    code = init_telemetry::io_error_reason_code(&err),
                    %err,
                    source_ip,
                    "绑定投屏窗口 IPC 通道失败"
                );
                return None;
            }
        };
        let exe = std::env::current_exe().ok()?;
        let mut cmd = Command::new(exe);
        let trace = crate::host::logging::Trace::background(crate::host::logging::Operation::Mirror);
        trace.pass_to(&mut cmd);
        trace.run(|| tracing::info!("准备投屏渲染窗口"));
        cmd.arg("--mirror-window")
            .arg("--endpoint")
            .arg(server.endpoint());
        if let Some(dir) = context.data_dir.as_deref() {
            cmd.arg("--data-dir").arg(dir);
        }
        cmd.env(MIRROR_TOKEN_ENV, server.token())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let t_spawn = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => {
                info!(
                    elapsed_ms = init_telemetry::duration_ms(t_spawn.elapsed()),
                    "已拉起 --mirror-window 子进程"
                );
                child
            }
            Err(err) => {
                warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_spawn.elapsed()),
                    code = init_telemetry::io_error_reason_code(&err),
                    %err,
                    source_ip,
                    "拉起 --mirror-window 子进程失败"
                );
                return None;
            }
        };

        let t_accept = Instant::now();
        let (mut ipc_reader, mut ipc_writer) =
            match server.accept_with_timeout(MIRROR_IPC_ACCEPT_TIMEOUT) {
                Ok(pair) => {
                    info!(
                        elapsed_ms = init_telemetry::duration_ms(t_accept.elapsed()),
                        "--mirror-window IPC 握手完成"
                    );
                    pair
                }
                Err(err) => {
                    let wait_briefly = err.kind() != std::io::ErrorKind::TimedOut;
                    let exit =
                        init_telemetry::inspect_child_exit_before_kill(&mut child, wait_briefly);
                    init_telemetry::log_host_wait_error(
                        HostHandshakePhase::Accept,
                        t_accept.elapsed(),
                        init_telemetry::io_error_reason_code(&err),
                        exit,
                        &err,
                        source_ip,
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            };

        let title = resolve_mirror_device_title(&context, source_ip);
        let initial_state = snapshot_display_state(&context, source_ip);
        let t_init = Instant::now();
        if let Err(err) = ipc_writer.write_host_control(&HostControl::Init {
            title,
            source_ip: source_ip.to_string(),
            codec: codec.into(),
            initial_aspect: initial_state.aspect,
            audio_enabled: initial_state.audio_enabled,
            corner_radii_cfg: initial_state.corner_radii_cfg,
            phone_locked: initial_state.phone_locked,
            unlock_in_progress: initial_state.unlock_in_progress,
            focus_generation: initial_state.focus_generation,
        }) {
            let exit = init_telemetry::inspect_child_exit_before_kill(&mut child, true);
            init_telemetry::log_host_wait_error(
                HostHandshakePhase::SendInit,
                t_init.elapsed(),
                init_telemetry::io_error_reason_code(&err),
                exit,
                &err,
                source_ip,
            );
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        let _ = ipc_reader.set_read_timeout(Some(MIRROR_HOST_READY_WAIT_TIMEOUT));
        let t_ready = Instant::now();
        let ready = match ipc_reader.read_window_event() {
            Ok(Some(WindowEvent::Ready)) => {
                info!(
                    elapsed_ms = init_telemetry::duration_ms(t_ready.elapsed()),
                    "--mirror-window 已返回 Ready"
                );
                true
            }
            Ok(Some(WindowEvent::Failed { stage, reason })) => {
                init_telemetry::log_host_subprocess_failed(
                    stage,
                    t_ready.elapsed(),
                    &reason,
                    source_ip,
                );
                false
            }
            Ok(None) => {
                let exit = init_telemetry::inspect_child_exit_before_kill(&mut child, true);
                init_telemetry::log_host_wait_error(
                    HostHandshakePhase::WaitReadyEof,
                    t_ready.elapsed(),
                    "disconnected",
                    exit,
                    &"eof",
                    source_ip,
                );
                false
            }
            Ok(Some(other)) => {
                warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_ready.elapsed()),
                    code = "invalid_state",
                    ?other,
                    source_ip,
                    "--mirror-window 握手阶段收到非 Ready 事件"
                );
                false
            }
            Err(err) => {
                let wait_briefly = err.kind() != std::io::ErrorKind::TimedOut;
                let exit =
                    init_telemetry::inspect_child_exit_before_kill(&mut child, wait_briefly);
                init_telemetry::log_host_wait_error(
                    HostHandshakePhase::WaitReady,
                    t_ready.elapsed(),
                    init_telemetry::io_error_reason_code(&err),
                    exit,
                    &err,
                    source_ip,
                );
                false
            }
        };
        let _ = ipc_reader.set_read_timeout(None);
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        context.register_window_open(source_ip, Arc::clone(&stop_flag));

        let au_queue = Arc::new((
            Mutex::new((
                std::collections::VecDeque::<(Vec<u8>, bool)>::with_capacity(8),
                false,
            )),
            std::sync::Condvar::new(),
        ));
        let alive = Arc::new(AtomicBool::new(true));
        let ipc_interrupt = ipc_writer.interrupt_handle();
        let source_ip_owned = source_ip.to_string();

        // 写线程：顺序发出二进制视频帧，并低频推送变更后的显示状态（宽高比/音频/圆角）。
        let q_writer = Arc::clone(&au_queue);
        let alive_writer = Arc::clone(&alive);
        let ctx_writer = Arc::clone(&context);
        let ip_writer = source_ip_owned.clone();
        let writer_thread = std::thread::Builder::new()
            .name(format!("mirror-subproc-tx-{source_ip}"))
            .spawn(move || {
                let mut last_state = initial_state;
                let mut last_state_check = std::time::Instant::now();
                let (lock, cvar) = &*q_writer;
                loop {
                    // 锁屏或跨端解锁进行期间将状态同步周期收窄至 16ms，确保焦点恢复与锁屏状态变化低延迟送达子进程。
                    let state_poll_interval =
                        if last_state.phone_locked || last_state.unlock_in_progress {
                            Duration::from_millis(16)
                        } else {
                            Duration::from_millis(80)
                        };
                    let (aus, stopped) = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        if guard.0.is_empty() && !guard.1 {
                            let Ok((next_guard, _)) =
                                cvar.wait_timeout(guard, state_poll_interval)
                            else {
                                break;
                            };
                            guard = next_guard;
                        }
                        let stopped = guard.1;
                        let aus = guard.0.drain(..).collect::<Vec<_>>();
                        (aus, stopped)
                    };

                    if stopped || !alive_writer.load(Ordering::Acquire) {
                        let _ = ipc_writer.write_host_control(&HostControl::Stop);
                        break;
                    }

                    if last_state_check.elapsed() >= state_poll_interval {
                        last_state_check = std::time::Instant::now();
                        let current = snapshot_display_state(&ctx_writer, &ip_writer);
                        if current != last_state {
                            last_state = current;
                            if ipc_writer
                                .write_host_control(&HostControl::DisplayState {
                                    aspect: current.aspect,
                                    audio_enabled: current.audio_enabled,
                                    corner_radii_cfg: current.corner_radii_cfg,
                                    phone_locked: current.phone_locked,
                                    unlock_in_progress: current.unlock_in_progress,
                                    focus_generation: current.focus_generation,
                                })
                                .is_err()
                            {
                                alive_writer.store(false, Ordering::Release);
                                break;
                            }
                        }
                    }

                    for (au, is_keyframe) in aus {
                        if ipc_writer.write_video_frame(is_keyframe, &au).is_err() {
                            alive_writer.store(false, Ordering::Release);
                            return;
                        }
                    }
                }
            })
            .ok()?;

        // 读线程：接收子进程反控事件并委托给既有 MirrorWindowControl；关闭或断连时立即收敛会话。
        let alive_reader = Arc::clone(&alive);
        let stop_reader = Arc::clone(&stop_flag);
        let ctx_reader = Arc::clone(&context);
        let ip_reader = source_ip_owned.clone();
        let reader_thread = std::thread::Builder::new()
            .name(format!("mirror-subproc-rx-{source_ip}"))
            .spawn(move || {
                let backend = MirrorWindowBackend::from(Arc::clone(&ctx_reader));
                let control = MirrorWindowControl::new(ip_reader.clone(), backend.clone());
                loop {
                    match ipc_reader.read_window_event() {
                        Ok(Some(WindowEvent::Closed)) | Ok(None) | Err(_) => {
                            alive_reader.store(false, Ordering::Release);
                            stop_reader.store(true, Ordering::Release);
                            notify_mirror_window_closed_backend(&backend, &ip_reader, &stop_reader);
                            break;
                        }
                        Ok(Some(event)) => {
                            dispatch_remote_window_event(&control, event);
                        }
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
            alive,
            ipc_interrupt,
            child,
            writer_thread: Some(writer_thread),
            reader_thread: Some(reader_thread),
        })
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(Some(_)) = self.child.try_wait() {
            self.alive.store(false, Ordering::Release);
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
            request_idr_keyframe_for(&backend, &self.source_ip);
            return true;
        }

        let (lock, cvar) = &*self.au_queue;
        let Ok(mut guard) = lock.lock() else {
            return false;
        };
        if guard.1 {
            return false;
        }
        if is_keyframe && !guard.0.is_empty() {
            guard.0.clear();
        } else if !is_keyframe && guard.0.len() >= 6 {
            guard.0.clear();
            self.awaiting_keyframe = true;
            let backend = MirrorWindowBackend::from(self.context.clone());
            request_idr_keyframe_for(&backend, &self.source_ip);
            return true;
        }
        guard.0.push_back((annex_b.to_vec(), is_keyframe));
        cvar.notify_one();
        true
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let (lock, cvar) = &*self.au_queue;
        if let Ok(mut guard) = lock.lock() {
            guard.0.clear();
            guard.1 = true;
            cvar.notify_all();
        }
        // 先在 1 秒截止时间内等待子进程响应 HostControl::Stop 自行退出，避免在子进程卡死时先 join 写线程导致阻塞。
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // 主动中断双工 IPC 通道，立即打断可能阻塞在读写系统调用中的宿主线程。
        self.ipc_interrupt.interrupt();
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(writer) = self.writer_thread.take() {
            let _ = writer.join();
        }
        if let Some(reader) = self.reader_thread.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for SubprocessMirrorWindowHandle {
    fn drop(&mut self) {
        self.stop();
    }
}
