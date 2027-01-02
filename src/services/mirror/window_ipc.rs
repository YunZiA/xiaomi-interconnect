//! 独立投屏渲染子进程专用低延迟双工 IPC 通道。
//!
//! 线路帧格式：`[len: u32 大端][tag: u8][payload]`（`len = 1 + payload.len()`，单帧上限 16 MiB）：
//! - `tag = 1`（Host → Window）：`[is_keyframe: u8][原始 Annex-B H.264/HEVC 字节]`，零 JSON/Base64 拷贝；
//! - `tag = 2`（Host → Window）：强类型 JSON [`HostControl`]；
//! - `tag = 3`（Window → Host）：强类型 JSON [`WindowEvent`]。
//!
//! 传输端点严格限定本机同用户访问，并通过环境变量 `XIAOMI_MIRROR_TOKEN` 传递 128 位随机握手令牌，
//! 令牌不出现在命令行参数中。

use std::io;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::rtp_receiver::VideoCodec;

/// 传递 128 位会话握手令牌的环境变量名。
pub(crate) const MIRROR_TOKEN_ENV: &str = "XIAOMI_MIRROR_TOKEN";

/// 单条投屏通道帧允许的最大长度（16 MiB）。
pub(crate) const MAX_MIRROR_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Unix 域套接字单次写入超时，防止对端卡死时无限阻塞宿主或子进程写线程。
#[cfg(unix)]
const MIRROR_IPC_WRITE_TIMEOUT: Duration = Duration::from_millis(300);

/// Windows 命名管道桥接的双向有界缓冲深度。
#[cfg(windows)]
const WINDOWS_PIPE_BRIDGE_BOUND: usize = 8;

const TAG_VIDEO_FRAME: u8 = 1;
const TAG_HOST_CONTROL: u8 = 2;
const TAG_WINDOW_EVENT: u8 = 3;

/// 跨进程视频编码格式标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MirrorCodecWire {
    H264,
    Hevc,
}

impl From<VideoCodec> for MirrorCodecWire {
    fn from(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
        }
    }
}

impl From<MirrorCodecWire> for VideoCodec {
    fn from(codec: MirrorCodecWire) -> Self {
        match codec {
            MirrorCodecWire::H264 => Self::H264,
            MirrorCodecWire::Hevc => Self::Hevc,
        }
    }
}

/// 手机端屏幕尺寸与四角圆角像素参数，供投屏子进程在窗口缩放时本地零延迟计算圆角。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CornerRadiiSpec {
    pub effective_width: u32,
    pub effective_height: u32,
    pub top_left: u32,
    pub top_right: u32,
    pub bottom_left: u32,
    pub bottom_right: u32,
}

impl CornerRadiiSpec {
    /// 按当前视频区域物理像素尺寸等比缩放四角半径，并在横竖屏错位时同步旋转四角归属。
    pub(crate) fn scaled_corner_radii(&self, video_w: f32, video_h: f32) -> Option<[f32; 4]> {
        if self.top_left == 0
            && self.top_right == 0
            && self.bottom_left == 0
            && self.bottom_right == 0
        {
            return None;
        }
        let ew = self.effective_width.max(1);
        let eh = self.effective_height.max(1);
        let ref_short = ew.min(eh) as f32;
        let vw = video_w.max(1.0);
        let vh = video_h.max(1.0);
        let video_short = vw.min(vh);
        let scale = video_short / ref_short;
        let max_r = video_short * 0.5;

        let video_is_landscape = vw > vh;
        let cfg_is_landscape = ew > eh;
        let (tl, tr, bl, br) = if video_is_landscape != cfg_is_landscape {
            (
                self.top_right,
                self.bottom_right,
                self.top_left,
                self.bottom_left,
            )
        } else {
            (
                self.top_left,
                self.top_right,
                self.bottom_left,
                self.bottom_right,
            )
        };

        Some([
            (tl as f32 * scale).clamp(0.0, max_r),
            (tr as f32 * scale).clamp(0.0, max_r),
            (bl as f32 * scale).clamp(0.0, max_r),
            (br as f32 * scale).clamp(0.0, max_r),
        ])
    }
}

/// 宿主发送给投屏窗口子进程的控制消息（`tag = 2`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum HostControl {
    Init {
        title: String,
        source_ip: String,
        codec: MirrorCodecWire,
        initial_aspect: Option<f32>,
        audio_enabled: bool,
        corner_radii_cfg: Option<CornerRadiiSpec>,
        /// 手机当前是否处于锁屏态且本机身份允许快捷解锁。
        #[serde(default)]
        phone_locked: bool,
        /// 当前是否已有跨端解锁请求正在进行中。
        #[serde(default)]
        unlock_in_progress: bool,
        /// 宿主请求恢复投屏窗口前台焦点的单调代次（`0` 表示无请求）。
        #[serde(default)]
        focus_generation: u64,
    },
    DisplayState {
        aspect: Option<f32>,
        audio_enabled: bool,
        corner_radii_cfg: Option<CornerRadiiSpec>,
        /// 手机当前是否处于锁屏态且本机身份允许快捷解锁。
        #[serde(default)]
        phone_locked: bool,
        /// 当前是否已有跨端解锁请求正在进行中。
        #[serde(default)]
        unlock_in_progress: bool,
        /// 宿主请求恢复投屏窗口前台焦点的单调代次（`0` 表示无请求）。
        #[serde(default)]
        focus_generation: u64,
    },
    Stop,
}

/// 投屏渲染窗口初始化的脱敏阶段标识，用于跨进程 IPC 失败归因与结构化诊断日志。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MirrorInitStage {
    /// 旧版子进程未上报阶段或无法归因的阶段。
    #[default]
    Unknown,
    /// 子进程连接宿主 IPC 端点并完成 `Hello` 握手。
    IpcConnect,
    /// 子进程读取宿主下发的 `HostControl::Init`。
    InitRecv,
    /// 初始化视频解码器。
    Decoder,
    /// 创建原生平台窗口。
    NativeWindow,
    /// 创建 WGPU Instance 与 Surface。
    Surface,
    /// 请求 WGPU 适配器（硬件优先，失败后尝试软件回退）。
    Adapter,
    /// 请求 WGPU Device 与 Queue。
    Device,
    /// 查询表面能力并执行首次 `surface.configure`。
    SurfaceConfigure,
    /// 编译着色器并创建渲染管线与初始 YUV 纹理资源。
    Pipeline,
    /// 提交首帧渲染呈现。
    FirstFrame,
    /// 等待窗口初始化结果转发超时或通道断开。
    ReadyForward,
}

/// 投屏窗口子进程发送给宿主的生命周期与反控事件（`tag = 3`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum WindowEvent {
    Hello {
        token: String,
    },
    Ready,
    Failed {
        reason: String,
        #[serde(default)]
        stage: MirrorInitStage,
    },
    Finger {
        action: i32,
        x: f32,
        y: f32,
        video_rect: [f32; 4],
    },
    ScrollSwipe {
        x: f32,
        y: f32,
        scroll_up: bool,
        video_rect: [f32; 4],
    },
    AndroidCommand {
        cmd_type: i32,
    },
    TextInput {
        text: String,
    },
    AndroidKey {
        code: u32,
        meta_info: u32,
    },
    RequestIdr,
    ToggleAudio,
    UnlockPhone,
    Closed,
}

/// 投屏窗口子进程从宿主读取到的消息。
#[derive(Debug, PartialEq)]
pub(crate) enum HostMessage {
    VideoFrame { is_keyframe: bool, data: Vec<u8> },
    Control(HostControl),
}

/// 生成 128 位随机十六进制会话令牌。
pub(crate) fn generate_session_token() -> String {
    let mut bytes = [0u8; 16];
    rand::Rng::fill_bytes(&mut rand::rng(), &mut bytes);
    hex::encode(bytes)
}

fn write_tagged_frame<W: io::Write>(writer: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let total_len = 1usize.saturating_add(payload.len());
    if total_len > MAX_MIRROR_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("投屏通道帧超出上限: {total_len} > {MAX_MIRROR_FRAME_BYTES}"),
        ));
    }
    writer.write_all(&(total_len as u32).to_be_bytes())?;
    writer.write_all(&[tag])?;
    writer.write_all(payload)?;
    writer.flush()
}

fn write_video_frame_raw<W: io::Write>(
    writer: &mut W,
    is_keyframe: bool,
    annex_b: &[u8],
) -> io::Result<()> {
    let total_len = 2usize.saturating_add(annex_b.len());
    if total_len > MAX_MIRROR_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("投屏视频帧超出上限: {total_len} > {MAX_MIRROR_FRAME_BYTES}"),
        ));
    }
    writer.write_all(&(total_len as u32).to_be_bytes())?;
    writer.write_all(&[TAG_VIDEO_FRAME, u8::from(is_keyframe)])?;
    writer.write_all(annex_b)?;
    writer.flush()
}

fn read_tagged_frame<R: io::Read>(reader: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < len_buf.len() {
        match reader.read(&mut len_buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "投屏通道帧长度头未读完即遇到 EOF",
                ));
            }
            Ok(n) => read += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    let total_len = u32::from_be_bytes(len_buf) as usize;
    if total_len == 0 || total_len > MAX_MIRROR_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("投屏通道帧长度非法: {total_len}"),
        ));
    }

    let mut tag_buf = [0u8; 1];
    reader.read_exact(&mut tag_buf)?;
    let mut payload = vec![0u8; total_len - 1];
    if !payload.is_empty() {
        reader.read_exact(&mut payload)?;
    }
    Ok(Some((tag_buf[0], payload)))
}

fn decode_host_message(tag: u8, payload: Vec<u8>) -> io::Result<HostMessage> {
    match tag {
        TAG_VIDEO_FRAME => {
            if payload.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "投屏视频帧缺少关键帧标志字节",
                ));
            }
            let is_keyframe = payload[0] != 0;
            let data = payload[1..].to_vec();
            Ok(HostMessage::VideoFrame { is_keyframe, data })
        }
        TAG_HOST_CONTROL => serde_json::from_slice(&payload)
            .map(HostMessage::Control)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("投屏窗口收到未知帧类型 tag={other}"),
        )),
    }
}

fn decode_window_event(tag: u8, payload: &[u8]) -> io::Result<WindowEvent> {
    if tag != TAG_WINDOW_EVENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("投屏宿主收到非法帧类型 tag={tag}"),
        ));
    }
    serde_json::from_slice(payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// 宿主侧监听端点，接受单个已认证的投屏窗口子进程连接。
pub(crate) struct MirrorIpcServer {
    endpoint: String,
    token: String,
    #[cfg(unix)]
    inner: unix::UnixMirrorServer,
    #[cfg(windows)]
    inner: windows_pipe::WindowsMirrorServer,
}

impl MirrorIpcServer {
    /// 绑定一条仅允许当前用户接入的一次性本地投屏通道。
    pub(crate) fn bind(base_dir: Option<&Path>) -> io::Result<Self> {
        let token = generate_session_token();
        #[cfg(unix)]
        {
            let inner = unix::UnixMirrorServer::bind(base_dir)?;
            let endpoint = inner.endpoint();
            Ok(Self {
                endpoint,
                token,
                inner,
            })
        }
        #[cfg(windows)]
        {
            let _ = base_dir;
            let inner = windows_pipe::WindowsMirrorServer::bind()?;
            let endpoint = inner.endpoint();
            Ok(Self {
                endpoint,
                token,
                inner,
            })
        }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// 在超时时间内接受一条子进程连接，强制校验同用户身份与 `Hello { token }` 令牌。
    pub(crate) fn accept_with_timeout(
        self,
        timeout: Duration,
    ) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
        let token = self.token;
        let (mut reader, writer) = self.inner.accept_with_timeout(timeout)?;
        // macOS 上若对端写入 Hello 后立即关闭套接字，`setsockopt(SO_RCVTIMEO)` 可能返回 EINVAL；
        // 此时对端已关闭，后续 `read_window_event()` 不会阻塞，可安全继续读取缓冲中的握手帧。
        if let Err(err) = reader.set_read_timeout(Some(timeout)) {
            if err.kind() != io::ErrorKind::InvalidInput {
                return Err(err);
            }
        }
        let hello = reader.read_window_event()?;
        match hello {
            Some(WindowEvent::Hello { token: peer_token }) if peer_token == token => {
                if let Err(err) = reader.set_read_timeout(None) {
                    if err.kind() != io::ErrorKind::InvalidInput {
                        return Err(err);
                    }
                }
                Ok((reader, writer))
            }
            Some(_) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "投屏子进程握手令牌校验失败",
            )),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "投屏子进程在完成握手前断开",
            )),
        }
    }
}

/// 子进程侧连接到宿主并完成 `Hello { token }` 握手。
pub(crate) fn connect_mirror_window(
    endpoint: &str,
    token: &str,
) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
    #[cfg(unix)]
    let (reader, mut writer) = unix::connect(endpoint)?;
    #[cfg(windows)]
    let (reader, mut writer) = windows_pipe::connect(endpoint)?;

    writer.write_window_event(&WindowEvent::Hello {
        token: token.to_string(),
    })?;
    Ok((reader, writer))
}

/// 投屏通道同步读端。
pub(crate) struct MirrorIpcReader {
    #[cfg(unix)]
    stream: std::os::unix::net::UnixStream,
    #[cfg(windows)]
    rx: std::sync::mpsc::Receiver<(io::Result<(u8, Vec<u8>)>, tokio::sync::OwnedSemaphorePermit)>,
    #[cfg(windows)]
    read_timeout: Option<Duration>,
}

impl MirrorIpcReader {
    pub(crate) fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.stream.set_read_timeout(timeout)
        }
        #[cfg(windows)]
        {
            self.read_timeout = timeout;
            Ok(())
        }
    }

    /// 窗口子进程侧读取宿主发来的视频帧或控制消息；EOF 返回 `Ok(None)`。
    pub(crate) fn read_host_message(&mut self) -> io::Result<Option<HostMessage>> {
        match self.read_raw()? {
            Some((tag, payload)) => decode_host_message(tag, payload).map(Some),
            None => Ok(None),
        }
    }

    /// 宿主侧读取窗口子进程发来的反控或生命周期事件；EOF 返回 `Ok(None)`。
    pub(crate) fn read_window_event(&mut self) -> io::Result<Option<WindowEvent>> {
        match self.read_raw()? {
            Some((tag, payload)) => decode_window_event(tag, &payload).map(Some),
            None => Ok(None),
        }
    }

    fn read_raw(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        #[cfg(unix)]
        {
            read_tagged_frame(&mut self.stream)
        }
        #[cfg(windows)]
        {
            let received = match self.read_timeout {
                Some(timeout) => match self.rx.recv_timeout(timeout) {
                    Ok(item) => Some(item),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "读取 Windows 投屏通道超时",
                        ));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                },
                None => self.rx.recv().ok(),
            };
            match received {
                Some((Ok(frame), _permit)) => Ok(Some(frame)),
                Some((Err(err), _permit)) => Err(err),
                None => Ok(None),
            }
        }
    }
}

/// 投屏通道外部中断句柄：用于在停机时立即打断阻塞中的读写调用。
pub(crate) struct MirrorIpcInterrupt {
    #[cfg(unix)]
    stream: Option<std::os::unix::net::UnixStream>,
    #[cfg(windows)]
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

impl MirrorIpcInterrupt {
    /// 立即中断底层双工传输通道，唤醒所有阻塞在读写上的线程。
    pub(crate) fn interrupt(&self) {
        #[cfg(unix)]
        {
            if let Some(stream) = &self.stream {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        #[cfg(windows)]
        {
            let _ = self.cancel_tx.send_replace(true);
        }
    }
}

/// 投屏通道同步写端。
pub(crate) struct MirrorIpcWriter {
    #[cfg(unix)]
    stream: std::os::unix::net::UnixStream,
    #[cfg(windows)]
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    #[cfg(windows)]
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

impl MirrorIpcWriter {
    /// 获取可跨线程调用的通道中断句柄，供停机路径在有界时间内解除读写阻塞。
    pub(crate) fn interrupt_handle(&self) -> MirrorIpcInterrupt {
        #[cfg(unix)]
        {
            MirrorIpcInterrupt {
                stream: self.stream.try_clone().ok(),
            }
        }
        #[cfg(windows)]
        {
            MirrorIpcInterrupt {
                cancel_tx: self.cancel_tx.clone(),
            }
        }
    }

    /// 宿主侧发送零拷贝二进制视频帧（`tag = 1`）。
    pub(crate) fn write_video_frame(
        &mut self,
        is_keyframe: bool,
        annex_b: &[u8],
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            write_video_frame_raw(&mut self.stream, is_keyframe, annex_b)
        }
        #[cfg(windows)]
        {
            let mut buf = Vec::with_capacity(6 + annex_b.len());
            write_video_frame_raw(&mut buf, is_keyframe, annex_b)?;
            self.tx
                .blocking_send(buf)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Windows 投屏通道已关闭"))
        }
    }

    /// 宿主侧发送强类型控制消息（`tag = 2`）。
    pub(crate) fn write_host_control(&mut self, control: &HostControl) -> io::Result<()> {
        let payload = serde_json::to_vec(control)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        self.write_raw(TAG_HOST_CONTROL, &payload)
    }

    /// 窗口子进程侧发送强类型反控/生命周期事件（`tag = 3`）。
    pub(crate) fn write_window_event(&mut self, event: &WindowEvent) -> io::Result<()> {
        let payload = serde_json::to_vec(event)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        self.write_raw(TAG_WINDOW_EVENT, &payload)
    }

    fn write_raw(&mut self, tag: u8, payload: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            write_tagged_frame(&mut self.stream, tag, payload)
        }
        #[cfg(windows)]
        {
            let mut buf = Vec::with_capacity(5 + payload.len());
            write_tagged_frame(&mut buf, tag, payload)?;
            self.tx
                .blocking_send(buf)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "Windows 投屏通道已关闭"))
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{MirrorIpcReader, MirrorIpcWriter, MIRROR_IPC_WRITE_TIMEOUT};

    /// 为 Unix 写端设置 300ms 写超时；macOS 上若对端已关闭导致 `EINVAL` 则安全忽略。
    fn configure_write_timeout(stream: &UnixStream) -> io::Result<()> {
        match stream.set_write_timeout(Some(MIRROR_IPC_WRITE_TIMEOUT)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// 选择不超过 `sun_path` 安全上限（96 字节）的短套接字路径。
    fn choose_socket_path(base_dir: Option<&Path>) -> PathBuf {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let file_name = format!("m-{}.sock", &id[..8]);
        if let Some(dir) = base_dir {
            let candidate = dir.join(&file_name);
            if candidate.as_os_str().len() < 96 {
                return candidate;
            }
        }
        let temp_candidate = std::env::temp_dir().join(&file_name);
        if temp_candidate.as_os_str().len() < 96 {
            return temp_candidate;
        }
        PathBuf::from("/tmp").join(file_name)
    }

    fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
        #[cfg(target_os = "macos")]
        {
            let mut euid: libc::uid_t = 0;
            let mut egid: libc::gid_t = 0;
            // SAFETY: `stream.as_raw_fd()` 为已连接的 Unix 域套接字，`&mut euid` 与 `&mut egid` 为有效栈指针。
            let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(euid)
        }
        #[cfg(target_os = "linux")]
        {
            let mut cred = libc::ucred {
                pid: 0,
                uid: 0,
                gid: 0,
            };
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            // SAFETY: `stream.as_raw_fd()` 为已连接 Unix 域套接字，`&mut cred` 长度与 `SO_PEERCRED` 期望的 `libc::ucred` 匹配。
            let rc = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut len,
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(cred.uid)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = stream;
            // SAFETY: `libc::geteuid` 为无前提条件的 POSIX 只读系统调用。
            Ok(unsafe { libc::geteuid() })
        }
    }

    pub(super) struct UnixMirrorServer {
        listener: UnixListener,
        socket_path: PathBuf,
        unlinked: bool,
    }

    impl UnixMirrorServer {
        pub(super) fn bind(base_dir: Option<&Path>) -> io::Result<Self> {
            let socket_path = choose_socket_path(base_dir);
            if let Some(parent) = socket_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path)?;
            if let Err(err) =
                std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&socket_path);
                return Err(err);
            }
            listener.set_nonblocking(true)?;
            Ok(Self {
                listener,
                socket_path,
                unlinked: false,
            })
        }

        pub(super) fn endpoint(&self) -> String {
            self.socket_path.to_string_lossy().into_owned()
        }

        pub(super) fn accept_with_timeout(
            mut self,
            timeout: Duration,
        ) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
            let deadline = Instant::now() + timeout;
            // SAFETY: `libc::geteuid` 为无前提条件的 POSIX 只读系统调用，获取当前进程有效用户 ID。
            let expected_uid = unsafe { libc::geteuid() };

            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let uid = match peer_uid(&stream) {
                            Ok(uid) => uid,
                            Err(err) => {
                                tracing::warn!(%err, "投屏通道拒绝连接：读取对端 UID 失败");
                                continue;
                            }
                        };
                        if uid != expected_uid {
                            tracing::warn!(peer_uid = uid, expected_uid, "投屏通道拒绝跨用户连接");
                            continue;
                        }
                        // 接受目标子进程连接后立即 unlink，防止第三方再次接入。
                        let _ = std::fs::remove_file(&self.socket_path);
                        self.unlinked = true;
                        let write_stream = stream.try_clone()?;
                        configure_write_timeout(&write_stream)?;
                        return Ok((
                            MirrorIpcReader { stream },
                            MirrorIpcWriter {
                                stream: write_stream,
                            },
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "等待投屏窗口子进程连接超时",
                            ));
                        };
                        let wait_ms = remain.as_millis().min(20).max(1) as libc::c_int;
                        let mut pfd = libc::pollfd {
                            fd: self.listener.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        // SAFETY: `&mut pfd` 指向单个有效 `pollfd`，监听未关闭的 `self.listener` 描述符。
                        unsafe {
                            let _ = libc::poll(&mut pfd, 1, wait_ms);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
        }
    }

    impl Drop for UnixMirrorServer {
        fn drop(&mut self) {
            if !self.unlinked {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
    }

    pub(super) fn connect(endpoint: &str) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
        let stream = UnixStream::connect(endpoint)?;
        let write_stream = stream.try_clone()?;
        configure_write_timeout(&write_stream)?;
        Ok((
            MirrorIpcReader { stream },
            MirrorIpcWriter {
                stream: write_stream,
            },
        ))
    }
}

#[cfg(windows)]
mod windows_pipe {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, HANDLE, HLOCAL,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{
        MirrorIpcReader, MirrorIpcWriter, MAX_MIRROR_FRAME_BYTES, WINDOWS_PIPE_BRIDGE_BOUND,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 为本守卫独占的有效 Win32 内核句柄，在 `Drop` 时仅关闭一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct LocalAllocGuard(*mut c_void);
    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 `LocalAlloc` 系列 Win32 API（如 `ConvertSidToStringSidW` / `ConvertStringSecurityDescriptorToSecurityDescriptorW`）分配，仅在此处释放一次。
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0)));
                }
            }
        }
    }

    fn query_current_user_sid() -> io::Result<String> {
        let mut token_handle = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` 返回伪句柄，按 `TOKEN_QUERY` 权限打开当前进程令牌；
        // 成功后立即交由 `HandleGuard` 管理释放。
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_handle)
                .map_err(|err| io::Error::other(format!("OpenProcessToken 失败: {err}")))?;
        }
        let _token_guard = HandleGuard(token_handle);

        let mut required_len = 0u32;
        // SAFETY: `token_handle` 有效，首轮传入 `None` 与 0 长度以查询所需缓冲区字节数。
        let first =
            unsafe { GetTokenInformation(token_handle, TokenUser, None, 0, &mut required_len) };
        if let Err(err) = first {
            if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Err(io::Error::other(format!("GetTokenInformation 失败: {err}")));
            }
        }
        let mut buffer = vec![0u8; required_len as usize];
        // SAFETY: `buffer` 容量精确等于系统返回的 `required_len`，接收 `TOKEN_USER` 结构体及尾随 SID。
        unsafe {
            GetTokenInformation(
                token_handle,
                TokenUser,
                Some(buffer.as_mut_ptr() as *mut c_void),
                required_len,
                &mut required_len,
            )
            .map_err(|err| io::Error::other(format!("读取 TokenUser 失败: {err}")))?;
        }
        // SAFETY: `GetTokenInformation(TokenUser)` 成功写入有效 `TOKEN_USER` 头且 `buffer` 保持存活；
        // `ConvertSidToStringSidW` 分配的宽字符串立即由 `LocalAllocGuard` 托管，并在释放前转为 Rust `String`。
        let token_user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut sid_pwstr = PWSTR::null();
        // SAFETY: `token_user.User.Sid` 由系统填充有效，`&mut sid_pwstr` 接收输出指针。
        unsafe {
            ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr)
                .map_err(|err| io::Error::other(format!("ConvertSidToStringSidW 失败: {err}")))?;
        }
        let _sid_guard = LocalAllocGuard(sid_pwstr.0 as *mut c_void);
        // SAFETY: `sid_pwstr` 由 `ConvertSidToStringSidW` 成功写入以 NUL 结尾的 UTF-16 字符串，且 `_sid_guard` 尚未释放。
        unsafe {
            sid_pwstr
                .to_string()
                .map_err(|err| io::Error::other(format!("解析用户 SID 失败: {err}")))
        }
    }

    async fn read_tagged_frame_async<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> io::Result<Option<(u8, Vec<u8>)>> {
        let mut len_buf = [0u8; 4];
        let mut read = 0usize;
        while read < 4 {
            let n = reader.read(&mut len_buf[read..]).await?;
            if n == 0 {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "投屏通道帧长度头未读完即遇到 EOF",
                ));
            }
            read += n;
        }
        let total_len = u32::from_be_bytes(len_buf) as usize;
        if total_len == 0 || total_len > MAX_MIRROR_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("投屏通道帧长度非法: {total_len}"),
            ));
        }
        let mut tag_buf = [0u8; 1];
        reader.read_exact(&mut tag_buf).await?;
        let mut payload = vec![0u8; total_len - 1];
        if !payload.is_empty() {
            reader.read_exact(&mut payload).await?;
        }
        Ok(Some((tag_buf[0], payload)))
    }

    fn spawn_pipe_bridge<S>(stream: S) -> (MirrorIpcReader, MirrorIpcWriter)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut read_half, mut write_half) = tokio::io::split(stream);
        let read_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(WINDOWS_PIPE_BRIDGE_BOUND));
        let (in_tx, in_rx) = std::sync::mpsc::channel::<(
            io::Result<(u8, Vec<u8>)>,
            tokio::sync::OwnedSemaphorePermit,
        )>();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(WINDOWS_PIPE_BRIDGE_BOUND);
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);

        crate::host::async_rt::shared_runtime().spawn(async move {
            let mut read_fut = Box::pin(async move {
                loop {
                    let Ok(permit) = read_sem.clone().acquire_owned().await else {
                        break;
                    };
                    match read_tagged_frame_async(&mut read_half).await {
                        Ok(Some(frame)) => {
                            if in_tx.send((Ok(frame), permit)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = in_tx.send((Err(err), permit));
                            break;
                        }
                    }
                }
            });
            let mut write_fut = Box::pin(async move {
                while let Some(buf) = out_rx.recv().await {
                    if write_half.write_all(&buf).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        break;
                    }
                }
            });
            let mut cancel_fut = Box::pin(async move {
                let _ = cancel_rx.wait_for(|&cancelled| cancelled).await;
            });
            tokio::select! {
                _ = &mut read_fut => {}
                _ = &mut write_fut => {}
                _ = &mut cancel_fut => {}
            }
        });

        (
            MirrorIpcReader {
                rx: in_rx,
                read_timeout: None,
            },
            MirrorIpcWriter {
                tx: out_tx,
                cancel_tx,
            },
        )
    }

    pub(super) struct WindowsMirrorServer {
        pipe_name: String,
        server: NamedPipeServer,
    }

    impl WindowsMirrorServer {
        pub(super) fn bind() -> io::Result<Self> {
            let pipe_name = format!(
                r"\\.\pipe\xiaomi-interconnect-m-{}",
                uuid::Uuid::new_v4().simple()
            );
            let user_sid = query_current_user_sid()?;
            let sddl = format!("D:(A;;GA;;;{user_sid})\0");
            let sddl_wide: Vec<u16> = sddl.encode_utf16().collect();

            let mut sec_desc = PSECURITY_DESCRIPTOR::default();
            // SAFETY: `sddl_wide` 为以 NUL 结尾的有效 UTF-16 SDDL 字符串，分配的 `sec_desc` 立即交由 `LocalAllocGuard` 托管。
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR::from_raw(sddl_wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sec_desc,
                    None,
                )
                .map_err(|err| io::Error::other(format!("构造投屏管道 SDDL 失败: {err}")))?;
            }
            let _sd_guard = LocalAllocGuard(sec_desc.0);

            let mut sec_attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sec_desc.0,
                bInheritHandle: false.into(),
            };

            let rt = crate::host::async_rt::shared_runtime();
            let _enter = rt.enter();
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(true).reject_remote_clients(true);
            // SAFETY: `sec_attrs` 及其指向的 `sec_desc` 在 `create_with_security_attributes_raw` 同步调用期间有效，
            // 且 `nLength` 等于 `size_of::<SECURITY_ATTRIBUTES>()`。
            let server = unsafe {
                opts.create_with_security_attributes_raw(
                    &pipe_name,
                    (&mut sec_attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
                )?
            };
            Ok(Self { pipe_name, server })
        }

        pub(super) fn endpoint(&self) -> String {
            self.pipe_name.clone()
        }

        pub(super) fn accept_with_timeout(
            self,
            timeout: Duration,
        ) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            crate::host::async_rt::shared_runtime().spawn(async move {
                let res = tokio::time::timeout(timeout, self.server.connect()).await;
                let outcome = match res {
                    Ok(Ok(())) => Ok(spawn_pipe_bridge(self.server)),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "等待 Windows 投屏窗口子进程连接超时",
                    )),
                };
                let _ = tx.send(outcome);
            });
            rx.recv_timeout(timeout + Duration::from_secs(1))
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "等待投屏子进程连接超时"))?
        }
    }

    pub(super) fn connect(endpoint: &str) -> io::Result<(MirrorIpcReader, MirrorIpcWriter)> {
        let rt = crate::host::async_rt::shared_runtime();
        let _enter = rt.enter();
        for attempt in 0..=20 {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(spawn_pipe_bridge(client)),
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && attempt < 20 =>
                {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "连接 Windows 投屏命名管道持续繁忙",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_video_frame_display_state_and_window_event_roundtrip() {
        let base_dir = cfg!(unix).then(|| Path::new("/tmp"));
        let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let token = server.token().to_string();

        let client_thread = std::thread::spawn(move || {
            let (mut reader, mut writer) =
                connect_mirror_window(&endpoint, &token).expect("客户端握手连接");

            let init = reader
                .read_host_message()
                .expect("读取 Init")
                .expect("应有 Init");
            assert!(matches!(
                init,
                HostMessage::Control(HostControl::Init {
                    codec: MirrorCodecWire::H264,
                    audio_enabled: true,
                    phone_locked: true,
                    unlock_in_progress: false,
                    focus_generation: 0,
                    ..
                })
            ));

            writer
                .write_window_event(&WindowEvent::Ready)
                .expect("发送 Ready");

            let frame = reader
                .read_host_message()
                .expect("读取视频帧")
                .expect("应有视频帧");
            assert_eq!(
                frame,
                HostMessage::VideoFrame {
                    is_keyframe: true,
                    data: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E],
                }
            );

            let state = reader
                .read_host_message()
                .expect("读取显示状态")
                .expect("应有显示状态");
            assert_eq!(
                state,
                HostMessage::Control(HostControl::DisplayState {
                    aspect: Some(0.5),
                    audio_enabled: false,
                    corner_radii_cfg: Some(CornerRadiiSpec {
                        effective_width: 1200,
                        effective_height: 2400,
                        top_left: 60,
                        top_right: 60,
                        bottom_left: 60,
                        bottom_right: 60,
                    }),
                    phone_locked: true,
                    unlock_in_progress: true,
                    focus_generation: 2,
                })
            );

            writer
                .write_window_event(&WindowEvent::UnlockPhone)
                .expect("发送快捷解锁事件");

            writer
                .write_window_event(&WindowEvent::TextInput {
                    text: "中文🙂".into(),
                })
                .expect("发送输入法确认文本");
            writer
                .write_window_event(&WindowEvent::AndroidKey {
                    code: 67,
                    meta_info: 0,
                })
                .expect("发送 Android 按键");

            writer
                .write_window_event(&WindowEvent::Finger {
                    action: 0,
                    x: 120.0,
                    y: 240.0,
                    video_rect: [0.0, 40.0, 500.0, 1000.0],
                })
                .expect("发送触控事件");

            // 宿主断开后应立即收到 EOF。
            let eof = reader.read_host_message().expect("读取断开 EOF");
            assert_eq!(eof, None);
        });

        let (mut host_reader, mut host_writer) = server
            .accept_with_timeout(Duration::from_secs(2))
            .expect("服务端接受认证连接");
        host_writer
            .write_host_control(&HostControl::Init {
                title: "测试设备".into(),
                source_ip: "192.0.2.10".into(),
                codec: MirrorCodecWire::H264,
                initial_aspect: Some(9.0 / 20.0),
                audio_enabled: true,
                corner_radii_cfg: None,
                phone_locked: true,
                unlock_in_progress: false,
                focus_generation: 0,
            })
            .expect("写入 Init");

        assert_eq!(
            host_reader.read_window_event().expect("读取 Ready"),
            Some(WindowEvent::Ready)
        );

        host_writer
            .write_video_frame(true, &[0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E])
            .expect("写入二进制视频帧");
        host_writer
            .write_host_control(&HostControl::DisplayState {
                aspect: Some(0.5),
                audio_enabled: false,
                corner_radii_cfg: Some(CornerRadiiSpec {
                    effective_width: 1200,
                    effective_height: 2400,
                    top_left: 60,
                    top_right: 60,
                    bottom_left: 60,
                    bottom_right: 60,
                }),
                phone_locked: true,
                unlock_in_progress: true,
                focus_generation: 2,
            })
            .expect("写入显示状态");

        assert_eq!(
            host_reader.read_window_event().expect("读取快捷解锁事件"),
            Some(WindowEvent::UnlockPhone)
        );
        assert_eq!(
            host_reader.read_window_event().expect("读取输入法确认文本"),
            Some(WindowEvent::TextInput {
                text: "中文🙂".into(),
            })
        );
        assert_eq!(
            host_reader.read_window_event().expect("读取 Android 按键"),
            Some(WindowEvent::AndroidKey {
                code: 67,
                meta_info: 0,
            })
        );
        assert_eq!(
            host_reader.read_window_event().expect("读取触控事件"),
            Some(WindowEvent::Finger {
                action: 0,
                x: 120.0,
                y: 240.0,
                video_rect: [0.0, 40.0, 500.0, 1000.0],
            })
        );

        drop(host_writer);
        drop(host_reader);
        client_thread.join().expect("客户端线程正常结束");

        // 兼容旧版宿主携带的 `is_subscreen` 字段，反序列化时应静默忽略，新增锁屏字段默认 false。
        let legacy_init: HostControl = serde_json::from_str(
            r#"{"Init":{"title":"测试设备","source_ip":"192.0.2.10","codec":"H264","initial_aspect":0.5,"audio_enabled":true,"corner_radii_cfg":null,"is_subscreen":true}}"#,
        )
        .expect("旧版含 is_subscreen 字段的 Init JSON 应兼容反序列化");
        assert!(matches!(
            legacy_init,
            HostControl::Init {
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
                ..
            }
        ));
        let legacy_state: HostControl = serde_json::from_str(
            r#"{"DisplayState":{"aspect":0.5,"audio_enabled":false,"corner_radii_cfg":null,"is_subscreen":true}}"#,
        )
        .expect("旧版含 is_subscreen 字段的 DisplayState JSON 应兼容反序列化");
        assert!(matches!(
            legacy_state,
            HostControl::DisplayState {
                phone_locked: false,
                unlock_in_progress: false,
                focus_generation: 0,
                ..
            }
        ));
    }

    #[test]
    fn wrong_token_is_rejected_by_server() {
        let base_dir = cfg!(unix).then(|| Path::new("/tmp"));

        // 场景 1：客户端保持连接等待服务端校验并拒绝。
        let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let client_thread = std::thread::spawn(move || {
            if let Ok((mut reader, _writer)) = connect_mirror_window(&endpoint, "wrong-token-value")
            {
                let _ = reader.read_host_message();
            }
        });
        let err = server
            .accept_with_timeout(Duration::from_secs(2))
            .err()
            .expect("错误令牌应被拒绝");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        client_thread.join().expect("客户端线程结束");

        // 场景 2：客户端发送错误令牌后立即关闭连接（覆盖 macOS 对已关闭套接字 setsockopt 返回 EINVAL 的时序）。
        let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let client_thread = std::thread::spawn(move || {
            let _ = connect_mirror_window(&endpoint, "wrong-token-immediate-close");
        });
        client_thread.join().expect("客户端线程提前关闭");
        let err = server
            .accept_with_timeout(Duration::from_secs(2))
            .err()
            .expect("提前断开的错误令牌连接也应返回 PermissionDenied");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn unix_writer_sets_write_timeout_and_interrupt_unblocks_reader() {
        let server = MirrorIpcServer::bind(Some(Path::new("/tmp"))).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let token = server.token().to_string();

        let (client_hold_tx, client_hold_rx) = std::sync::mpsc::channel::<()>();
        let client_thread = std::thread::spawn(move || {
            let (_reader, _writer) =
                connect_mirror_window(&endpoint, &token).expect("客户端握手连接");
            // 保持对端打开但不发送后续消息，用于验证 interrupt() 能主动打断宿主读阻塞。
            let _ = client_hold_rx.recv_timeout(Duration::from_secs(3));
        });

        let (mut host_reader, host_writer) = server
            .accept_with_timeout(Duration::from_secs(2))
            .expect("服务端接受连接");
        assert_eq!(
            host_writer.stream.write_timeout().expect("读取写超时"),
            Some(MIRROR_IPC_WRITE_TIMEOUT)
        );

        let interrupt = host_writer.interrupt_handle();
        let reader_thread = std::thread::spawn(move || host_reader.read_window_event());

        std::thread::sleep(Duration::from_millis(30));
        let start = std::time::Instant::now();
        interrupt.interrupt();

        let read_res = reader_thread.join().expect("读线程应被 interrupt 唤醒");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "interrupt() 应在有界时间内打断读阻塞"
        );
        assert!(
            matches!(read_res, Ok(None) | Err(_)),
            "中断后读端应立即返回 EOF 或 I/O 错误，实际: {read_res:?}"
        );

        let _ = client_hold_tx.send(());
        client_thread.join().expect("客户端线程结束");
    }

    #[cfg(unix)]
    #[test]
    fn unix_writer_write_timeout_bounds_stalled_peer() {
        let server = MirrorIpcServer::bind(Some(Path::new("/tmp"))).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let token = server.token().to_string();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let client_thread = std::thread::spawn(move || {
            let (_reader, _writer) =
                connect_mirror_window(&endpoint, &token).expect("客户端握手连接");
            // 故意不消费接收缓冲，直至写端触发超时。
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let (_host_reader, mut host_writer) = server
            .accept_with_timeout(Duration::from_secs(2))
            .expect("服务端接受连接");
        let chunk = vec![0xABu8; 64 * 1024];
        let start = std::time::Instant::now();
        let mut hit_timeout = false;
        for _ in 0..256 {
            match host_writer.write_video_frame(false, &chunk) {
                Ok(()) => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    hit_timeout = true;
                    break;
                }
                Err(err) => panic!("写满缓冲时应返回超时/阻塞错误，实际: {err:?}"),
            }
        }
        assert!(hit_timeout, "对端停滞时写端应在 300ms 写超时内返回错误");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "写超时耗时应有界，实际 {:?}",
            start.elapsed()
        );

        let _ = done_tx.send(());
        client_thread.join().expect("客户端线程结束");
    }

    #[test]
    fn window_event_failed_stage_roundtrip_and_legacy_default() {
        let base_dir = cfg!(unix).then(|| Path::new("/tmp"));
        let server = MirrorIpcServer::bind(base_dir).expect("绑定投屏通道");
        let endpoint = server.endpoint().to_string();
        let token = server.token().to_string();

        let expected = WindowEvent::Failed {
            reason: "mock-adapter-failed".into(),
            stage: MirrorInitStage::Adapter,
        };
        let to_send = expected.clone();
        let client_thread = std::thread::spawn(move || {
            let (_reader, mut writer) =
                connect_mirror_window(&endpoint, &token).expect("客户端握手连接");
            writer
                .write_window_event(&to_send)
                .expect("发送带阶段的 Failed 事件");
        });

        let (mut host_reader, _host_writer) = server
            .accept_with_timeout(Duration::from_secs(2))
            .expect("服务端接受连接");
        let received = host_reader
            .read_window_event()
            .expect("读取 Failed 事件")
            .expect("应收到 Failed 事件");
        assert_eq!(received, expected);
        client_thread.join().expect("客户端线程结束");

        let legacy: WindowEvent =
            serde_json::from_str(r#"{"Failed":{"reason":"legacy-without-stage"}}"#)
                .expect("旧版不含 stage 字段的 Failed JSON 应兼容反序列化");
        assert_eq!(
            legacy,
            WindowEvent::Failed {
                reason: "legacy-without-stage".into(),
                stage: MirrorInitStage::Unknown,
            }
        );
    }
}
