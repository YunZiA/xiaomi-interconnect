//! 媒体输出窗口及 FFmpeg/X11 回退。

use super::*;
use crate::services::mirror::wgpu_window::MirrorSessionContext;

pub(super) enum VideoWindowProcess {
    Wgpu(crate::services::mirror::wgpu_window::MirrorWgpuWindowHandle),
    Ffplay(FfplayWindowProcess),
}

impl VideoWindowProcess {
    pub(super) fn codec(&self) -> VideoCodec {
        match self {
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
        if let Some(wgpu_win) = crate::services::mirror::wgpu_window::MirrorWgpuWindowHandle::spawn(
            source_ip,
            codec,
            Arc::clone(&stop_flag),
            context.clone(),
        ) {
            info!(
                source_ip,
                ?codec,
                "Opened native wgpu YUV420P mirror window"
            );
            return Some(Self::Wgpu(wgpu_win));
        }
        FfplayWindowProcess::spawn_annex_b(source_ip, codec, stop_flag, context).map(Self::Ffplay)
    }

    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Wgpu(w) => w.is_alive(),
            Self::Ffplay(f) => f.alive.load(Ordering::Acquire),
        }
    }

    pub(super) fn write_video_frame(&mut self, annex_b: &[u8], is_keyframe: bool) -> bool {
        match self {
            Self::Wgpu(w) => w.write_video_frame(annex_b, is_keyframe),
            Self::Ffplay(f) => f.write_video_frame(annex_b, is_keyframe),
        }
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
                            let mut guard = lock.lock().unwrap();
                            while guard.0.is_empty() && !guard.1 {
                                guard = cvar.wait(guard).unwrap();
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
        let mut guard = lock.lock().unwrap();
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
            let mut guard = lock.lock().unwrap();
            guard.0.clear();
            guard.1 = true;
            cvar.notify_all();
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
        .spawn(move || unsafe {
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
unsafe fn run_x11_touch_loop(
    source_ip: String,
    alive: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    context: Arc<MirrorSessionContext>,
) {
    use crate::services::mirror::protocol::{
        command_type, FingerCoord, MirrorCastMessage, ProtoCommand, ProtoFinger,
    };

    let x11 = libc::dlopen(b"libX11.so.6\0".as_ptr() as *const _, libc::RTLD_LAZY);
    let xi = libc::dlopen(b"libXi.so.6\0".as_ptr() as *const _, libc::RTLD_LAZY);
    if x11.is_null() || xi.is_null() {
        return;
    }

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

    macro_rules! sym {
        ($lib:expr, $name:literal, $ty:ty) => {{
            let p = libc::dlsym($lib, concat!($name, "\0").as_ptr() as *const _);
            if p.is_null() {
                return;
            }
            std::mem::transmute::<*mut libc::c_void, $ty>(p)
        }};
    }

    let x_open_display = sym!(x11, "XOpenDisplay", XOpenDisplayFn);
    let x_close_display = sym!(x11, "XCloseDisplay", XCloseDisplayFn);
    let x_default_root = sym!(x11, "XDefaultRootWindow", XDefaultRootWindowFn);
    let x_query_tree = sym!(x11, "XQueryTree", XQueryTreeFn);
    let x_get_class_hint = sym!(x11, "XGetClassHint", XGetClassHintFn);
    let x_free = sym!(x11, "XFree", XFreeFn);
    let x_get_geometry = sym!(x11, "XGetGeometry", XGetGeometryFn);
    let x_pending = sym!(x11, "XPending", XPendingFn);
    let x_next_event = sym!(x11, "XNextEvent", XNextEventFn);
    let x_get_event_data = sym!(x11, "XGetEventData", XGetEventDataFn);
    let x_free_event_data = sym!(x11, "XFreeEventData", XFreeEventDataFn);
    let x_flush = sym!(x11, "XFlush", XFlushFn);
    let xi_select_events = sym!(xi, "XISelectEvents", XISelectEventsFn);

    let dpy = x_open_display(std::ptr::null());
    if dpy.is_null() {
        return;
    }
    let root = x_default_root(dpy);

    unsafe fn find_ffplay_window(
        dpy: *mut libc::c_void,
        win: libc::c_ulong,
        x_query_tree: XQueryTreeFn,
        x_get_class_hint: XGetClassHintFn,
        x_free: XFreeFn,
    ) -> Option<libc::c_ulong> {
        let mut hint = XClassHint {
            res_name: std::ptr::null_mut(),
            res_class: std::ptr::null_mut(),
        };
        if x_get_class_hint(dpy, win, &mut hint) != 0 {
            let mut matched = false;
            if !hint.res_name.is_null() {
                let s = std::ffi::CStr::from_ptr(hint.res_name).to_bytes();
                if s == b"ffplay" {
                    matched = true;
                }
                x_free(hint.res_name as *mut _);
            }
            if !hint.res_class.is_null() {
                x_free(hint.res_class as *mut _);
            }
            if matched {
                return Some(win);
            }
        }
        let mut root_ret = 0;
        let mut parent_ret = 0;
        let mut children: *mut libc::c_ulong = std::ptr::null_mut();
        let mut nchildren = 0;
        if x_query_tree(
            dpy,
            win,
            &mut root_ret,
            &mut parent_ret,
            &mut children,
            &mut nchildren,
        ) == 0
        {
            return None;
        }
        let mut found = None;
        if !children.is_null() {
            for i in (0..nchildren as usize).rev() {
                let child = *children.add(i);
                if let Some(w) =
                    find_ffplay_window(dpy, child, x_query_tree, x_get_class_hint, x_free)
                {
                    found = Some(w);
                    break;
                }
            }
            x_free(children as *mut _);
        }
        found
    }

    let mut target_win = None;
    for _ in 0..80 {
        if !alive.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            x_close_display(dpy);
            return;
        }
        if let Some(w) = find_ffplay_window(dpy, root, x_query_tree, x_get_class_hint, x_free) {
            target_win = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let Some(ffplay_win) = target_win else {
        x_close_display(dpy);
        return;
    };

    // XInput 事件号：XI_ButtonPress = 4，XI_ButtonRelease = 5，XI_Motion = 6。
    let mut mask_bytes = [0u8; 4];
    mask_bytes[0] = (1 << 4) | (1 << 5) | (1 << 6);
    let evmask = XIEventMask {
        deviceid: 1, // XIAllMasterDevices
        mask_len: 4,
        mask: mask_bytes.as_mut_ptr(),
    };
    xi_select_events(dpy, ffplay_win, &evmask, 1);
    x_flush(dpy);
    info!(
        window_id = format_args!("0x{ffplay_win:x}"),
        "Attached XInput2 reverse touch listener to mirror window"
    );

    let mut left_down = false;
    let mut last_move = std::time::Instant::now();
    let mut xev = [0u8; 192];

    while alive.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
        if x_pending(dpy) <= 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        x_next_event(dpy, &mut xev);
        let ev_type = *(xev.as_ptr() as *const libc::c_int);
        // GenericEvent 事件编号为 35。
        if ev_type != 35 {
            continue;
        }
        if x_get_event_data(dpy, xev.as_mut_ptr()) == 0 {
            continue;
        }
        let evtype = *(xev.as_ptr().add(36) as *const libc::c_int);
        let data_ptr = *(xev.as_ptr().add(48) as *const *const u8);
        if !data_ptr.is_null() && (evtype == 4 || evtype == 5 || evtype == 6) {
            let detail = *(data_ptr.add(56) as *const libc::c_int);
            let event_x = *(data_ptr.add(104) as *const f64);
            let event_y = *(data_ptr.add(112) as *const f64);

            let mut root_r = 0;
            let mut x_r = 0;
            let mut y_r = 0;
            let mut win_w = 540u32;
            let mut win_h = 1200u32;
            let mut bw_r = 0;
            let mut depth_r = 0;
            let _ = x_get_geometry(
                dpy,
                ffplay_win,
                &mut root_r,
                &mut x_r,
                &mut y_r,
                &mut win_w,
                &mut win_h,
                &mut bw_r,
                &mut depth_r,
            );
            let win_w = win_w.max(1) as f64;
            let win_h = win_h.max(1) as f64;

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
        x_free_event_data(dpy, xev.as_mut_ptr());
    }

    x_close_display(dpy);
}
