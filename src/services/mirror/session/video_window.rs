//! 媒体输出窗口及 FFmpeg/X11 回退。

use super::*;
use std::sync::Mutex;
use crate::services::mirror::wgpu_window::{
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
    Ffplay(FfplayWindowProcess),
}

impl VideoWindowProcess {
    pub(super) fn codec(&self) -> VideoCodec {
        match self {
            Self::Subprocess(s) => s.codec(),
            Self::Wgpu(w) => w.codec(),
            Self::Ffplay(f) => f.codec,
        }
    }

    pub(super) fn spawn_annex_b(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
        context: Arc<MirrorSessionContext>,
    ) -> Option<Self> {
        let spawned = if context.prefer_subprocess {
            // 生产后台严禁在进程内初始化 wgpu 或硬件解码器；子进程拉起失败时仅回退 ffplay。
            if let Some(subproc) = SubprocessMirrorWindowHandle::spawn(
                source_ip,
                codec,
                Arc::clone(&stop_flag),
                context.clone(),
            ) {
                info!(
                    source_ip,
                    ?codec,
                    "Opened isolated --mirror-window wgpu subprocess"
                );
                Some(Self::Subprocess(subproc))
            } else {
                FfplayWindowProcess::spawn_annex_b(
                    source_ip,
                    codec,
                    Arc::clone(&stop_flag),
                    context,
                )
                .map(Self::Ffplay)
            }
        } else if let Some(wgpu_win) =
            crate::services::mirror::wgpu_window::MirrorWgpuWindowHandle::spawn(
                source_ip,
                codec,
                Arc::clone(&stop_flag),
                context.clone(),
            )
        {
            info!(
                source_ip,
                ?codec,
                "Opened native wgpu YUV420P mirror window"
            );
            Some(Self::Wgpu(wgpu_win))
        } else {
            FfplayWindowProcess::spawn_annex_b(
                source_ip,
                codec,
                Arc::clone(&stop_flag),
                context,
            )
            .map(Self::Ffplay)
        };
        if spawned.is_none() {
            // 子进程与回退窗口均未能打开时立即置停机信号，防止投屏流在无窗口状态下空跑。
            stop_flag.store(true, Ordering::Release);
        }
        spawned
    }

    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Subprocess(s) => s.is_alive(),
            Self::Wgpu(w) => w.is_alive(),
            Self::Ffplay(f) => f.alive.load(Ordering::Acquire),
        }
    }

    pub(super) fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        match self {
            Self::Subprocess(s) => s.write_video_frame(annex_b, is_keyframe),
            Self::Wgpu(w) => w.write_video_frame(annex_b, is_keyframe),
            Self::Ffplay(f) => f.write_video_frame(annex_b, is_keyframe),
        }
    }
}

/// 独立 `--mirror-window` 投屏渲染子进程句柄（宿主侧）。
pub(super) struct SubprocessMirrorWindowHandle {
    context: Arc<MirrorSessionContext>,
    source_ip: String,
    codec: VideoCodec,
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

        let server = match MirrorIpcServer::bind(context.data_dir.as_deref()) {
            Ok(server) => server,
            Err(err) => {
                warn!(%err, source_ip, "绑定投屏窗口 IPC 通道失败");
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

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                warn!(%err, source_ip, "拉起 --mirror-window 子进程失败");
                return None;
            }
        };

        let (mut ipc_reader, mut ipc_writer) =
            match server.accept_with_timeout(MIRROR_IPC_ACCEPT_TIMEOUT) {
                Ok(pair) => pair,
                Err(err) => {
                    warn!(%err, source_ip, "等待 --mirror-window 子进程握手超时或失败");
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            };

        let title = resolve_mirror_device_title(&context, source_ip);
        let (initial_aspect, audio_enabled, corner_radii_cfg, is_subscreen) =
            snapshot_display_state(&context, source_ip);
        if let Err(err) = ipc_writer.write_host_control(&HostControl::Init {
            title,
            source_ip: source_ip.to_string(),
            codec: codec.into(),
            initial_aspect,
            audio_enabled,
            corner_radii_cfg,
            is_subscreen,
        }) {
            warn!(%err, source_ip, "向 --mirror-window 发送 HostControl::Init 失败");
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        let _ = ipc_reader.set_read_timeout(Some(MIRROR_HOST_READY_WAIT_TIMEOUT));
        let ready = match ipc_reader.read_window_event() {
            Ok(Some(WindowEvent::Ready)) => true,
            Ok(Some(WindowEvent::Failed { reason })) => {
                warn!(%reason, source_ip, "--mirror-window 子进程初始化失败");
                false
            }
            Ok(other) => {
                warn!(?other, source_ip, "--mirror-window 握手阶段收到非 Ready 事件");
                false
            }
            Err(err) => {
                warn!(%err, source_ip, "等待 --mirror-window Ready 应答失败");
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
                let mut last_state =
                    (initial_aspect, audio_enabled, corner_radii_cfg, is_subscreen);
                let mut last_state_check = std::time::Instant::now();
                let (lock, cvar) = &*q_writer;
                loop {
                    let (aus, stopped) = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        if guard.0.is_empty() && !guard.1 {
                            let Ok((next_guard, _)) =
                                cvar.wait_timeout(guard, Duration::from_millis(80))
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

                    if last_state_check.elapsed() >= Duration::from_millis(80) {
                        last_state_check = std::time::Instant::now();
                        let current = snapshot_display_state(&ctx_writer, &ip_writer);
                        if current != last_state {
                            last_state = current;
                            if ipc_writer
                                .write_host_control(&HostControl::DisplayState {
                                    aspect: current.0,
                                    audio_enabled: current.1,
                                    corner_radii_cfg: current.2,
                                    is_subscreen: current.3,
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

pub(super) struct FfplayWindowProcess {
    child: std::process::Child,
    codec: VideoCodec,
    first_frame_sent: bool,
    queue: Arc<(
        Mutex<(std::collections::VecDeque<(Vec<u8>, bool)>, bool)>,
        std::sync::Condvar,
    )>,
    alive: Arc<AtomicBool>,
}

impl FfplayWindowProcess {
    fn spawn_annex_b(
        source_ip: &str,
        codec: VideoCodec,
        stop_flag: Arc<AtomicBool>,
        context: Arc<MirrorSessionContext>,
    ) -> Option<Self> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let title =
            crate::services::mirror::wgpu_window::resolve_mirror_device_title(&context, source_ip);
        let codec_fmt = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
        };
        let mut child = Command::new("ffplay")
            .args([
                "-loglevel",
                "warning",
                "-window_title",
                &title,
                "-x",
                "540",
                "-y",
                "1200",
                "-an",
                "-probesize",
                "4096",
                "-analyzeduration",
                "0",
                "-fpsprobesize",
                "0",
                "-fflags",
                "fastseek+flush_packets+discardcorrupt",
                "-flags",
                "low_delay",
                "-err_recognition",
                "explode",
                "-threads",
                "1",
                "-framedrop",
                "-sync",
                "ext",
                "-framerate",
                "120",
                "-vf",
                "setpts=N/(120*TB)",
                "-f",
                codec_fmt,
                "-i",
                "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        if let Some(stderr) = child.stderr.take() {
            std::thread::Builder::new()
                .name("ffplay-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        if !line.trim().is_empty() {
                            info!(target: "ffplay", "{line}");
                        }
                    }
                })
                .ok();
        }
        let queue = Arc::new((
            Mutex::new((
                std::collections::VecDeque::<(Vec<u8>, bool)>::with_capacity(64),
                false,
            )),
            std::sync::Condvar::new(),
        ));
        let alive = Arc::new(AtomicBool::new(true));
        if let Some(mut stdin) = child.stdin.take() {
            let q_clone = Arc::clone(&queue);
            let alive_clone = Arc::clone(&alive);
            std::thread::Builder::new()
                .name("ffplay-stdin".into())
                .spawn(move || {
                    let (lock, cvar) = &*q_clone;
                    loop {
                        let chunk = {
                            let Ok(mut guard) = lock.lock() else {
                                break;
                            };
                            while guard.0.is_empty() && !guard.1 {
                                let Ok(next_guard) = cvar.wait(guard) else {
                                    return;
                                };
                                guard = next_guard;
                            }
                            if guard.1 && guard.0.is_empty() {
                                break;
                            }
                            guard.0.pop_front()
                        };
                        if let Some((bytes, _)) = chunk {
                            if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
                                alive_clone.store(false, Ordering::Release);
                                break;
                            }
                        }
                    }
                })
                .ok();
        }
        spawn_x11_touch_listener(
            source_ip.to_string(),
            Arc::clone(&alive),
            stop_flag,
            context,
        );
        info!(
            %source_ip,
            codec = codec_fmt,
            "Spawned low-latency ffplay Annex-B mirror window with XInput2 reverse touch"
        );
        Some(Self {
            child,
            codec,
            first_frame_sent: false,
            queue,
            alive,
        })
    }

    fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(Some(_)) = self.child.try_wait() {
            self.alive.store(false, Ordering::Release);
            return false;
        }
        let aud: &[u8] = match self.codec {
            VideoCodec::H264 => &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0],
            VideoCodec::Hevc => &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50],
        };
        // 追加 AUD 与 1024 字节零填充（RAW_PACKET_SIZE），使 FFmpeg 裸流解复用器
        // 立即将当前访问单元交给 h264_parser，不等待下一帧。
        let mut unit = Vec::with_capacity(annex_b.len() + aud.len());
        unit.extend_from_slice(annex_b);
        if !annex_b.ends_with(aud) {
            unit.extend_from_slice(aud);
        }
        let mut payload = if !self.first_frame_sent {
            self.first_frame_sent = true;
            let mut p = Vec::with_capacity(unit.len() * 2 + 1024);
            p.extend_from_slice(&unit);
            p.extend_from_slice(&unit);
            p
        } else {
            let mut p = Vec::with_capacity(unit.len() + 1024);
            p.extend_from_slice(&unit);
            p
        };
        payload.resize(payload.len() + 1024, 0u8);

        let (lock, cvar) = &*self.queue;
        let Ok(mut guard) = lock.lock() else {
            return false;
        };
        if guard.1 {
            return false;
        }
        if is_keyframe && guard.0.len() >= 2 {
            // 新关键帧到达后，旧队列帧已过期；清理以控制端到端延迟。

            guard.0.clear();
        } else if guard.0.len() >= 16 {
            // 仅裁剪到最近缓存的关键帧，保留后续 P 帧的参考关系。
            if let Some(kf_pos) = guard.0.iter().rposition(|(_, kf)| *kf) {
                if kf_pos > 0 {
                    guard.0.drain(..kf_pos);
                }
            }
        }
        guard.0.push_back((payload, is_keyframe));
        cvar.notify_one();
        true
    }

    fn stop(&mut self) {
        self.alive.store(false, Ordering::Release);
        {
            let (lock, cvar) = &*self.queue;
            if let Ok(mut guard) = lock.lock() {
                guard.0.clear();
                guard.1 = true;
                cvar.notify_all();
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for FfplayWindowProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
fn spawn_x11_touch_listener(
    source_ip: String,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    context: Arc<MirrorSessionContext>,
) {
    std::thread::Builder::new()
        .name("mirror-x11-touch".into())
        .spawn(move || {
            run_x11_touch_loop(source_ip, alive, stop_flag, context);
        })
        .ok();
}

#[cfg(not(target_os = "linux"))]
fn spawn_x11_touch_listener(
    _source_ip: String,
    _alive: Arc<AtomicBool>,
    _stop_flag: Arc<AtomicBool>,
    _context: Arc<MirrorSessionContext>,
) {
}
#[cfg(target_os = "linux")]
#[repr(C)]
struct XClassHint {
    res_name: *mut libc::c_char,
    res_class: *mut libc::c_char,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct XIEventMask {
    deviceid: libc::c_int,
    mask_len: libc::c_int,
    mask: *mut libc::c_uchar,
}

#[cfg(target_os = "linux")]
fn run_x11_touch_loop(
    source_ip: String,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    context: Arc<MirrorSessionContext>,
) {
    use crate::services::mirror::protocol::{
        command_type, FingerCoord, MirrorCastMessage, ProtoCommand, ProtoFinger,
    };
    use libloading::os::unix::{Library, RTLD_LAZY};

    type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong;
    type XQueryTreeFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *mut libc::c_ulong,
        *mut libc::c_ulong,
        *mut *mut libc::c_ulong,
        *mut libc::c_uint,
    ) -> libc::c_int;
    type XGetClassHintFn =
        unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *mut XClassHint) -> libc::c_int;
    type XFreeFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XGetGeometryFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *mut libc::c_ulong,
        *mut libc::c_int,
        *mut libc::c_int,
        *mut libc::c_uint,
        *mut libc::c_uint,
        *mut libc::c_uint,
        *mut libc::c_uint,
    ) -> libc::c_int;
    type XPendingFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XNextEventFn = unsafe extern "C" fn(*mut libc::c_void, *mut [u8; 192]) -> libc::c_int;
    type XGetEventDataFn = unsafe extern "C" fn(*mut libc::c_void, *mut u8) -> libc::c_int;
    type XFreeEventDataFn = unsafe extern "C" fn(*mut libc::c_void, *mut u8);
    type XFlushFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
    type XISelectEventsFn = unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        *const XIEventMask,
        libc::c_int,
    ) -> libc::c_int;

    struct X11TouchApi {
        _x11: Library,
        _xi: Library,
        dpy: *mut libc::c_void,
        x_close_display: XCloseDisplayFn,
        x_default_root: XDefaultRootWindowFn,
        x_query_tree: XQueryTreeFn,
        x_get_class_hint: XGetClassHintFn,
        x_free: XFreeFn,
        x_get_geometry: XGetGeometryFn,
        x_pending: XPendingFn,
        x_next_event: XNextEventFn,
        x_get_event_data: XGetEventDataFn,
        x_free_event_data: XFreeEventDataFn,
        x_flush: XFlushFn,
        xi_select_events: XISelectEventsFn,
    }

    impl X11TouchApi {
        fn open() -> Option<Self> {
            // SAFETY: 仅按已知系统库名加载 `libX11.so.6` 与 `libXi.so.6`，并使用 `Option<Fn>` 校验非空符号；
            // 库句柄随 `X11TouchApi` 持有，保证所有函数指针在 `Drop` 结束前有效。
            unsafe {
                let x11 = Library::open(Some("libX11.so.6"), RTLD_LAZY).ok()?;
                let xi = Library::open(Some("libXi.so.6"), RTLD_LAZY).ok()?;
                let x_open_display =
                    (*x11.get::<Option<XOpenDisplayFn>>(b"XOpenDisplay\0").ok()?)?;
                let x_close_display = (*x11
                    .get::<Option<XCloseDisplayFn>>(b"XCloseDisplay\0")
                    .ok()?)?;
                let x_default_root = (*x11
                    .get::<Option<XDefaultRootWindowFn>>(b"XDefaultRootWindow\0")
                    .ok()?)?;
                let x_query_tree = (*x11.get::<Option<XQueryTreeFn>>(b"XQueryTree\0").ok()?)?;
                let x_get_class_hint = (*x11
                    .get::<Option<XGetClassHintFn>>(b"XGetClassHint\0")
                    .ok()?)?;
                let x_free = (*x11.get::<Option<XFreeFn>>(b"XFree\0").ok()?)?;
                let x_get_geometry = (*x11
                    .get::<Option<XGetGeometryFn>>(b"XGetGeometry\0")
                    .ok()?)?;
                let x_pending = (*x11.get::<Option<XPendingFn>>(b"XPending\0").ok()?)?;
                let x_next_event = (*x11.get::<Option<XNextEventFn>>(b"XNextEvent\0").ok()?)?;
                let x_get_event_data = (*x11
                    .get::<Option<XGetEventDataFn>>(b"XGetEventData\0")
                    .ok()?)?;
                let x_free_event_data = (*x11
                    .get::<Option<XFreeEventDataFn>>(b"XFreeEventData\0")
                    .ok()?)?;
                let x_flush = (*x11.get::<Option<XFlushFn>>(b"XFlush\0").ok()?)?;
                let xi_select_events = (*xi
                    .get::<Option<XISelectEventsFn>>(b"XISelectEvents\0")
                    .ok()?)?;
                let dpy = x_open_display(std::ptr::null());
                if dpy.is_null() {
                    return None;
                }
                Some(Self {
                    _x11: x11,
                    _xi: xi,
                    dpy,
                    x_close_display,
                    x_default_root,
                    x_query_tree,
                    x_get_class_hint,
                    x_free,
                    x_get_geometry,
                    x_pending,
                    x_next_event,
                    x_get_event_data,
                    x_free_event_data,
                    x_flush,
                    xi_select_events,
                })
            }
        }

        fn default_root(&self) -> libc::c_ulong {
            // SAFETY: `self.dpy` 非空且由当前 X11 监听线程独占使用。
            unsafe { (self.x_default_root)(self.dpy) }
        }

        fn find_ffplay_window(&self, win: libc::c_ulong) -> Option<libc::c_ulong> {
            let mut hint = XClassHint {
                res_name: std::ptr::null_mut(),
                res_class: std::ptr::null_mut(),
            };
            // SAFETY: `self.dpy` 非空有效，`&mut hint` 为有效栈结构；返回的 `res_name`/`res_class` 非空时
            // 按 X11 契约通过 `XFree` 立即释放。
            let matched = unsafe {
                if (self.x_get_class_hint)(self.dpy, win, &mut hint) != 0 {
                    let mut is_ffplay = false;
                    if !hint.res_name.is_null() {
                        let s = std::ffi::CStr::from_ptr(hint.res_name).to_bytes();
                        if s == b"ffplay" {
                            is_ffplay = true;
                        }
                        (self.x_free)(hint.res_name as *mut _);
                    }
                    if !hint.res_class.is_null() {
                        (self.x_free)(hint.res_class as *mut _);
                    }
                    is_ffplay
                } else {
                    false
                }
            };
            if matched {
                return Some(win);
            }

            let mut root_ret = 0;
            let mut parent_ret = 0;
            let mut children: *mut libc::c_ulong = std::ptr::null_mut();
            let mut nchildren = 0;
            // SAFETY: `self.dpy` 非空有效，若 `XQueryTree` 成功且 `children` 非空，则其指向 `nchildren` 个窗口 ID，
            // 拷贝或遍历后通过 `XFree` 释放。
            let child_ids = unsafe {
                if (self.x_query_tree)(
                    self.dpy,
                    win,
                    &mut root_ret,
                    &mut parent_ret,
                    &mut children,
                    &mut nchildren,
                ) == 0
                {
                    return None;
                }
                if children.is_null() {
                    Vec::new()
                } else {
                    let slice = std::slice::from_raw_parts(children, nchildren as usize);
                    let ids = slice.to_vec();
                    (self.x_free)(children as *mut _);
                    ids
                }
            };

            for child in child_ids.into_iter().rev() {
                if let Some(w) = self.find_ffplay_window(child) {
                    return Some(w);
                }
            }
            None
        }

        fn select_xi_touch_events(&self, win: libc::c_ulong) {
            // XInput 事件号：XI_ButtonPress = 4，XI_ButtonRelease = 5，XI_Motion = 6。
            let mut mask_bytes = [0u8; 4];
            mask_bytes[0] = (1 << 4) | (1 << 5) | (1 << 6);
            let evmask = XIEventMask {
                deviceid: 1, // XIAllMasterDevices
                mask_len: 4,
                mask: mask_bytes.as_mut_ptr(),
            };
            // SAFETY: `self.dpy` 非空有效，`evmask.mask` 指向长度 4 的栈数组并同步消费。
            unsafe {
                (self.xi_select_events)(self.dpy, win, &evmask, 1);
                (self.x_flush)(self.dpy);
            }
        }

        fn pending(&self) -> libc::c_int {
            // SAFETY: `self.dpy` 非空且由当前线程独占。
            unsafe { (self.x_pending)(self.dpy) }
        }

        fn next_event(&self, xev: &mut [u8; 192]) {
            // SAFETY: `self.dpy` 非空有效，`xev` 为 192 字节对齐足够的 `XEvent` 缓冲区。
            unsafe {
                (self.x_next_event)(self.dpy, xev);
            }
        }

        fn get_event_data(&self, xev: &mut [u8; 192]) -> bool {
            // SAFETY: `self.dpy` 非空有效，`xev` 为刚由 `XNextEvent` 填充的 `GenericEvent`。
            unsafe { (self.x_get_event_data)(self.dpy, xev.as_mut_ptr()) != 0 }
        }

        fn free_event_data(&self, xev: &mut [u8; 192]) {
            // SAFETY: 与成功返回 `true` 的 `get_event_data` 配对调用，释放 XInput2 扩展事件载荷。
            unsafe {
                (self.x_free_event_data)(self.dpy, xev.as_mut_ptr());
            }
        }

        fn window_size(&self, win: libc::c_ulong) -> (f64, f64) {
            let mut root_r = 0;
            let mut x_r = 0;
            let mut y_r = 0;
            let mut win_w = 540u32;
            let mut win_h = 1200u32;
            let mut bw_r = 0;
            let mut depth_r = 0;
            // SAFETY: `self.dpy` 非空有效，所有出参均为栈上局部可变引用。
            unsafe {
                let _ = (self.x_get_geometry)(
                    self.dpy,
                    win,
                    &mut root_r,
                    &mut x_r,
                    &mut y_r,
                    &mut win_w,
                    &mut win_h,
                    &mut bw_r,
                    &mut depth_r,
                );
            }
            (win_w.max(1) as f64, win_h.max(1) as f64)
        }
    }

    impl Drop for X11TouchApi {
        fn drop(&mut self) {
            if !self.dpy.is_null() {
                // SAFETY: `self.dpy` 由 `XOpenDisplay` 创建且仅在 `Drop` 时关闭一次，此时 `_x11` 尚未卸载。
                unsafe {
                    (self.x_close_display)(self.dpy);
                }
                self.dpy = std::ptr::null_mut();
            }
        }
    }

    let Some(api) = X11TouchApi::open() else {
        return;
    };
    let root = api.default_root();

    let mut target_win = None;
    for _ in 0..80 {
        if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            return;
        }
        if let Some(w) = api.find_ffplay_window(root) {
            target_win = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let Some(ffplay_win) = target_win else {
        return;
    };

    api.select_xi_touch_events(ffplay_win);
    info!(
        window_id = format_args!("0x{ffplay_win:x}"),
        "Attached XInput2 reverse touch listener to mirror window"
    );

    let mut left_down = false;
    let mut last_move = std::time::Instant::now();
    let mut xev = [0u8; 192];

    while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
        if api.pending() <= 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        api.next_event(&mut xev);
        // SAFETY: `xev` 首部为 `XEvent.type`（`c_int`），长度 192 字节满足偏移 0 读取。
        let ev_type = unsafe { (xev.as_ptr() as *const libc::c_int).read_unaligned() };
        // GenericEvent 事件编号为 35。
        if ev_type != 35 {
            continue;
        }
        if !api.get_event_data(&mut xev) {
            continue;
        }
        // SAFETY: `XGetEventData` 成功填充 `XGenericEventCookie`（64 位 Linux ABI 下偏移 36 为 `evtype`，
        // 偏移 48 为 `data` 指针）；使用 `read_unaligned` 避免字节数组对齐假设。
        let (evtype, data_ptr) = unsafe {
            let evtype = (xev.as_ptr().add(36) as *const libc::c_int).read_unaligned();
            let data_ptr = (xev.as_ptr().add(48) as *const *const u8).read_unaligned();
            (evtype, data_ptr)
        };
        if !data_ptr.is_null() && (evtype == 4 || evtype == 5 || evtype == 6) {
            // SAFETY: `evtype` 为 `XI_ButtonPress/Release/Motion` 且 `data_ptr` 非空，指向 `XIDeviceEvent`
            // （64 位 Linux ABI 偏移 56 为 `detail`，104/112 为 `event_x/event_y`），在 `free_event_data` 前有效。
            let (detail, event_x, event_y) = unsafe {
                let detail = (data_ptr.add(56) as *const libc::c_int).read_unaligned();
                let event_x = (data_ptr.add(104) as *const f64).read_unaligned();
                let event_y = (data_ptr.add(112) as *const f64).read_unaligned();
                (detail, event_x, event_y)
            };

            let (win_w, win_h) = api.window_size(ffplay_win);

            let (phone_w, phone_h, screen_id) = context
                .handles()
                .and_then(|host| host.mirror_cast.screen_config_for_target(&source_ip))
                .map(|cfg| {
                    let (ew, eh) = cfg.effective_dimensions();
                    (ew.max(1), eh.max(1), cfg.screen_id)
                })
                .unwrap_or((1080, 2400, 0));

            let px = ((event_x / win_w) * (phone_w as f64))
                .round()
                .clamp(0.0, (phone_w - 1) as f64) as i32;
            let py = ((event_y / win_h) * (phone_h as f64))
                .round()
                .clamp(0.0, (phone_h - 1) as f64) as i32;

            if let Some(host) = context.handles() {
                match evtype {
                    4 => {
                        // XI_ButtonPress 按键事件。
                        match detail {
                            1 => {
                                // 左键对应 ACTION_DOWN（0）。
                                left_down = true;
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 0,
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
                            3 => {
                                // 右键对应 Android 返回操作。
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: true,
                                        command_type: command_type::BACK,
                                    }),
                                );
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: false,
                                        command_type: command_type::BACK,
                                    }),
                                );
                            }
                            2 => {
                                // 中键对应 Android 主页操作。
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: true,
                                        command_type: command_type::HOME,
                                    }),
                                );
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Command(ProtoCommand {
                                        screen_id,
                                        down: false,
                                        command_type: command_type::HOME,
                                    }),
                                );
                            }
                            4 | 5 if !left_down => {
                                // 滚轮向上（4）或向下（5）映射为垂直手势。
                                let step_y = if detail == 4 { 70 } else { -70 };
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 0,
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
                                for s in 1..=3 {
                                    let sy = (py + step_y * s).clamp(0, (phone_h - 1) as i32);
                                    host.mirror_cast.queue_message_for(
                                        &source_ip,
                                        &MirrorCastMessage::Finger(ProtoFinger {
                                            session_id: 0,
                                            screen_id,
                                            action: 2,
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
                                let end_y = (py + step_y * 3).clamp(0, (phone_h - 1) as i32);
                                host.mirror_cast.queue_message_for(
                                    &source_ip,
                                    &MirrorCastMessage::Finger(ProtoFinger {
                                        session_id: 0,
                                        screen_id,
                                        action: 1,
                                        coords: vec![FingerCoord {
                                            x: px,
                                            y: end_y,
                                            pointer_id: 0,
                                        }],
                                        x_precision: 1.0,
                                        y_precision: 1.0,
                                        pointer_count: 1,
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                    6 => {
                        // XI_Motion 指针移动。
                        if left_down && last_move.elapsed() >= Duration::from_millis(4) {
                            last_move = std::time::Instant::now();
                            host.mirror_cast
                                .queue_coalesced_finger_move_for(&source_ip, screen_id, px, py, 0);
                            let _ = host.flush_outbound();
                        }
                    }
                    5 => {
                        // XI_ButtonRelease 按键释放。
                        if detail == 1 && left_down {
                            left_down = false;
                            host.mirror_cast.queue_message_for(
                                &source_ip,
                                &MirrorCastMessage::Finger(ProtoFinger {
                                    session_id: 0,
                                    screen_id,
                                    action: 1,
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
                            let _ = host.flush_outbound();
                        }
                    }
                    _ => {}
                }
                if evtype == 4 {
                    let _ = host.flush_outbound();
                }
            }
        }
        api.free_event_data(&mut xev);
    }
}
