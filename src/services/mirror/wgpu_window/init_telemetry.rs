//! 投屏渲染窗口与 `--mirror-window` 握手的脱敏分阶段诊断打点。
//!
//! 本模块遵循 `src/host/logging/record.rs` 的脱敏边界：
//! - 每条静态中文日志文案独占独立调用行，确保 `build/log_catalog.rs` 按 `(file, line)` 精确收录；
//! - 动态错误正文与设备地址不会落盘到脱敏诊断包，仅通过独立静态文案、`elapsed_ms`、`code` 与整数 `status` 传递诊断信息。

use super::super::window_ipc::MirrorInitStage;
use super::renderer::RenderOutcome;
use std::fmt;
use std::io;
use std::process::{Child, ExitStatus};
use std::time::Duration;

/// 原生投屏窗口初始化失败载荷：同时保留脱敏阶段枚举与本地排查可读说明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MirrorInitFailure {
    pub(crate) stage: MirrorInitStage,
    pub(crate) reason: String,
}

impl MirrorInitFailure {
    pub(crate) fn new(stage: MirrorInitStage, reason: impl Into<String>) -> Self {
        Self {
            stage,
            reason: reason.into(),
        }
    }
}

/// `WgpuMirrorRenderer::new` 返回的分阶段初始化错误。
#[derive(Debug)]
pub(crate) struct WgpuInitError {
    pub(crate) stage: MirrorInitStage,
    pub(crate) error: anyhow::Error,
}

impl WgpuInitError {
    pub(crate) fn new(stage: MirrorInitStage, error: impl Into<anyhow::Error>) -> Self {
        Self {
            stage,
            error: error.into(),
        }
    }

    pub(crate) fn into_failure(self, prefix: &str) -> MirrorInitFailure {
        MirrorInitFailure::new(self.stage, format!("{prefix}: {}", self.error))
    }
}

impl fmt::Display for WgpuInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)
    }
}

/// 宿主强杀 `--mirror-window` 前观测到的子进程退出状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildExitObservation {
    /// 宿主超时或报错时子进程仍在运行（常见于 GPU/驱动卡死或初始化过慢）。
    StillRunning,
    /// 子进程在宿主强杀前已自行退出；内部为编码后的退出码或负 Unix 信号值。
    Exited(Option<i64>),
    /// 查询 `try_wait` 本身失败，无法判定子进程退出状态。
    PollError,
}

/// 宿主侧 `--mirror-window` 握手失败阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostHandshakePhase {
    Accept,
    SendInit,
    WaitReady,
    WaitReadyEof,
}

/// 将单调耗时转为毫秒数（上限饱和为 `u64::MAX`）。
pub(crate) fn duration_ms(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// 将 `io::Error` 映射为 `Reason::from_code` 白名单内的稳定错误码。
pub(crate) fn io_error_reason_code(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected => "disconnected",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "invalid_argument",
        io::ErrorKind::WouldBlock
        | io::ErrorKind::Interrupted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::AddrInUse
        | io::ErrorKind::AddrNotAvailable => "transport",
        _ => "internal",
    }
}

/// 将 WGPU 后端枚举编码为纯整数状态码写入 `metrics.status`：
/// `1 = Vulkan`，`2 = Metal`，`3 = Dx12`，`4 = Gl`，`5 = BrowserWebGpu`，`0 = Other`。
pub(crate) fn wgpu_backend_code(backend: wgpu::Backend) -> i64 {
    match backend {
        wgpu::Backend::Vulkan => 1,
        wgpu::Backend::Metal => 2,
        wgpu::Backend::Dx12 => 3,
        wgpu::Backend::Gl => 4,
        wgpu::Backend::BrowserWebGpu => 5,
        _ => 0,
    }
}

/// 将首帧呈现结果编码为纯整数状态码写入 `metrics.status`：
/// `1 = Presented`，`2 = Reconfigured`，`3 = Skipped`，`0 = Deferred/未尝试`。
pub(super) fn first_frame_status(outcome: Option<RenderOutcome>) -> i64 {
    match outcome {
        Some(RenderOutcome::Presented) => 1,
        Some(RenderOutcome::Reconfigured) => 2,
        Some(RenderOutcome::Skipped) => 3,
        None => 0,
    }
}

/// 按失败阶段返回 `Reason::from_code` 白名单内的默认稳定错误码。
pub(crate) fn stage_failure_code(stage: MirrorInitStage) -> &'static str {
    match stage {
        MirrorInitStage::Decoder | MirrorInitStage::Adapter | MirrorInitStage::Device => {
            "service_unavailable"
        }
        MirrorInitStage::SurfaceConfigure => "not_supported",
        MirrorInitStage::IpcConnect | MirrorInitStage::InitRecv => "transport",
        MirrorInitStage::ReadyForward => "timeout",
        MirrorInitStage::Unknown
        | MirrorInitStage::NativeWindow
        | MirrorInitStage::Surface
        | MirrorInitStage::Pipeline
        | MirrorInitStage::FirstFrame => "internal",
    }
}

/// 将子进程退出状态编码为可脱敏落盘的整数状态码：
/// - 正常或 Windows 异常退出码（含 NTSTATUS，如 `0xC0000005`）：原样转为 `i64`；
/// - Unix 信号终止：编码为负信号值（如 `SIGSEGV = -11`）。
pub(crate) fn encode_exit_status(status: ExitStatus) -> Option<i64> {
    if let Some(code) = status.code() {
        return Some(i64::from(code));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Some(-i64::from(sig));
        }
    }
    None
}

/// 在调用 `child.kill()` 之前观测子进程是否已经自行退出，避免强杀覆盖真实的崩溃退出码或信号。
///
/// 当管道已返回 EOF/BrokenPipe 时，`wait_briefly = true` 最多等待 50ms（5 × 10ms），
/// 消除内核回收进程退出状态与管道关闭之间的毫秒级竞态。
pub(crate) fn inspect_child_exit_before_kill(
    child: &mut Child,
    wait_briefly: bool,
) -> ChildExitObservation {
    let attempts = if wait_briefly { 6 } else { 1 };
    for idx in 0..attempts {
        match child.try_wait() {
            Ok(Some(status)) => return ChildExitObservation::Exited(encode_exit_status(status)),
            Ok(None) => {
                if idx + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(_) => return ChildExitObservation::PollError,
        }
    }
    ChildExitObservation::StillRunning
}

/// 记录投屏窗口初始化的单个已完成阶段及耗时。
pub(crate) fn log_stage_ok(stage: MirrorInitStage, elapsed: Duration) {
    let elapsed_ms = duration_ms(elapsed);
    match stage {
        MirrorInitStage::IpcConnect => {
            tracing::info!(elapsed_ms, "投屏子进程初始化阶段完成：IPC 连接握手");
        }
        MirrorInitStage::InitRecv => {
            tracing::info!(elapsed_ms, "投屏子进程初始化阶段完成：接收 Init");
        }
        MirrorInitStage::Decoder => {
            tracing::info!(elapsed_ms, "投屏窗口初始化阶段完成：Decoder");
        }
        MirrorInitStage::NativeWindow => {
            tracing::info!(elapsed_ms, "投屏窗口初始化阶段完成：NativeWindow");
        }
        MirrorInitStage::Surface => {
            tracing::info!(elapsed_ms, "WGPU 初始化阶段完成：Surface");
        }
        MirrorInitStage::Adapter => {
            tracing::info!(elapsed_ms, "WGPU 初始化阶段完成：Adapter");
        }
        MirrorInitStage::Device => {
            tracing::info!(elapsed_ms, "WGPU 初始化阶段完成：Device");
        }
        MirrorInitStage::SurfaceConfigure => {
            tracing::info!(elapsed_ms, "WGPU 初始化阶段完成：SurfaceConfigure");
        }
        MirrorInitStage::Pipeline => {
            tracing::info!(elapsed_ms, "WGPU 初始化阶段完成：Pipeline");
        }
        MirrorInitStage::FirstFrame => {
            tracing::info!(elapsed_ms, "投屏窗口初始化阶段完成：FirstFrame");
        }
        MirrorInitStage::ReadyForward => {
            tracing::info!(elapsed_ms, "投屏窗口初始化阶段完成：ReadyForward");
        }
        MirrorInitStage::Unknown => {
            tracing::info!(elapsed_ms, "投屏窗口初始化阶段完成：Unknown");
        }
    }
}

/// 记录选定的 WGPU 适配器类型（硬件/软件回退）、后端编码与耗时。
pub(crate) fn log_adapter_selected(
    software_fallback: bool,
    backend: wgpu::Backend,
    elapsed: Duration,
) {
    let elapsed_ms = duration_ms(elapsed);
    let status = wgpu_backend_code(backend);
    if software_fallback {
        tracing::info!(elapsed_ms, status, "WGPU 初始化阶段完成：软件回退适配器");
    } else {
        tracing::info!(elapsed_ms, status, "WGPU 初始化阶段完成：硬件适配器");
    }
}

/// 记录首帧呈现尝试的耗时与呈现结果状态码。
pub(super) fn log_first_frame(elapsed: Duration, outcome: Option<RenderOutcome>) {
    let elapsed_ms = duration_ms(elapsed);
    let status = first_frame_status(outcome);
    tracing::info!(elapsed_ms, status, "投屏窗口初始化阶段完成：FirstFrame");
}

/// 记录投屏窗口从发起拉起到就绪可接收视频帧的耗时。
pub(crate) fn log_window_ready(elapsed: Duration) {
    let elapsed_ms = duration_ms(elapsed);
    tracing::info!(elapsed_ms, "投屏窗口初始化完成：窗口已就绪");
}

/// 记录窗口就绪后首个视频关键帧发往渲染窗口的耗时。
pub(crate) fn log_first_keyframe_sent(elapsed: Duration) {
    let elapsed_ms = duration_ms(elapsed);
    tracing::info!(elapsed_ms, "投屏窗口已发出首个视频关键帧");
}

/// 记录首个有效解码视频帧呈现至交换链的分阶段耗时与像素布局状态码：
/// `status = 1` 表示 I420（YUV420P），`status = 2` 表示 NV12 双平面直接采样。
pub(crate) fn log_first_valid_video_frame(
    since_init: Duration,
    since_first_stage: Duration,
    is_nv12: bool,
) {
    let elapsed_ms = duration_ms(since_init);
    let stage_to_present_ms = duration_ms(since_first_stage);
    let status: i64 = if is_nv12 { 2 } else { 1 };
    tracing::info!(elapsed_ms, stage_to_present_ms, status, "投屏窗口首个有效视频帧已呈现");
}

/// 记录投屏窗口初始化失败的具体阶段、耗时与白名单错误码。
pub(crate) fn log_stage_failed(
    stage: MirrorInitStage,
    elapsed: Duration,
    code: &'static str,
    detail: &dyn fmt::Display,
) {
    let elapsed_ms = duration_ms(elapsed);
    match stage {
        MirrorInitStage::IpcConnect => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏子进程初始化阶段失败：IPC 连接握手");
        }
        MirrorInitStage::InitRecv => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏子进程初始化阶段失败：接收 Init");
        }
        MirrorInitStage::Decoder => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏窗口初始化阶段失败：Decoder");
        }
        MirrorInitStage::NativeWindow => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏窗口初始化阶段失败：NativeWindow");
        }
        MirrorInitStage::Surface => {
            tracing::warn!(elapsed_ms, code, %detail, "WGPU 初始化阶段失败：Surface");
        }
        MirrorInitStage::Adapter => {
            tracing::warn!(elapsed_ms, code, %detail, "WGPU 初始化阶段失败：Adapter");
        }
        MirrorInitStage::Device => {
            tracing::warn!(elapsed_ms, code, %detail, "WGPU 初始化阶段失败：Device");
        }
        MirrorInitStage::SurfaceConfigure => {
            tracing::warn!(elapsed_ms, code, %detail, "WGPU 初始化阶段失败：SurfaceConfigure");
        }
        MirrorInitStage::Pipeline => {
            tracing::warn!(elapsed_ms, code, %detail, "WGPU 初始化阶段失败：Pipeline");
        }
        MirrorInitStage::FirstFrame => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏窗口初始化阶段失败：FirstFrame");
        }
        MirrorInitStage::ReadyForward => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏窗口初始化阶段失败：ReadyForward");
        }
        MirrorInitStage::Unknown => {
            tracing::warn!(elapsed_ms, code, %detail, "投屏窗口初始化阶段失败：Unknown");
        }
    }
}

/// 宿主侧记录 `--mirror-window` 上报的明确失败阶段与等待耗时。
pub(crate) fn log_host_subprocess_failed(
    stage: MirrorInitStage,
    elapsed: Duration,
    reason: &str,
    source_ip: &str,
) {
    let elapsed_ms = duration_ms(elapsed);
    let code = stage_failure_code(stage);
    match stage {
        MirrorInitStage::IpcConnect => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：IpcConnect");
        }
        MirrorInitStage::InitRecv => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：InitRecv");
        }
        MirrorInitStage::Decoder => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Decoder");
        }
        MirrorInitStage::NativeWindow => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：NativeWindow");
        }
        MirrorInitStage::Surface => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Surface");
        }
        MirrorInitStage::Adapter => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Adapter");
        }
        MirrorInitStage::Device => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Device");
        }
        MirrorInitStage::SurfaceConfigure => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：SurfaceConfigure");
        }
        MirrorInitStage::Pipeline => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Pipeline");
        }
        MirrorInitStage::FirstFrame => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：FirstFrame");
        }
        MirrorInitStage::ReadyForward => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：ReadyForward");
        }
        MirrorInitStage::Unknown => {
            tracing::warn!(elapsed_ms, code, %reason, source_ip, "--mirror-window 子进程初始化失败：Unknown");
        }
    }
}

/// 宿主侧记录握手/等待 `Ready` 过程中的 I/O 错误或 EOF，并附带强杀前采集的子进程退出状态。
pub(crate) fn log_host_wait_error(
    phase: HostHandshakePhase,
    elapsed: Duration,
    code: &'static str,
    exit: ChildExitObservation,
    err: &dyn fmt::Display,
    source_ip: &str,
) {
    let elapsed_ms = duration_ms(elapsed);
    match (phase, exit) {
        (HostHandshakePhase::Accept, ChildExitObservation::Exited(Some(status))) => {
            tracing::warn!(elapsed_ms, code, status, %err, source_ip, "等待 --mirror-window 子进程握手失败（子进程已退出）");
        }
        (HostHandshakePhase::Accept, ChildExitObservation::StillRunning) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "等待 --mirror-window 子进程握手失败（子进程仍在运行）");
        }
        (
            HostHandshakePhase::Accept,
            ChildExitObservation::Exited(None) | ChildExitObservation::PollError,
        ) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "等待 --mirror-window 子进程握手失败（退出状态未知）");
        }
        (HostHandshakePhase::SendInit, ChildExitObservation::Exited(Some(status))) => {
            tracing::warn!(elapsed_ms, code, status, %err, source_ip, "向 --mirror-window 发送 HostControl::Init 失败（子进程已退出）");
        }
        (HostHandshakePhase::SendInit, ChildExitObservation::StillRunning) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "向 --mirror-window 发送 HostControl::Init 失败（子进程仍在运行）");
        }
        (
            HostHandshakePhase::SendInit,
            ChildExitObservation::Exited(None) | ChildExitObservation::PollError,
        ) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "向 --mirror-window 发送 HostControl::Init 失败（退出状态未知）");
        }
        (HostHandshakePhase::WaitReady, ChildExitObservation::Exited(Some(status))) => {
            tracing::warn!(elapsed_ms, code, status, %err, source_ip, "等待 --mirror-window Ready 应答失败（子进程已退出）");
        }
        (HostHandshakePhase::WaitReady, ChildExitObservation::StillRunning) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "等待 --mirror-window Ready 应答失败（子进程仍在运行）");
        }
        (
            HostHandshakePhase::WaitReady,
            ChildExitObservation::Exited(None) | ChildExitObservation::PollError,
        ) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "等待 --mirror-window Ready 应答失败（退出状态未知）");
        }
        (HostHandshakePhase::WaitReadyEof, ChildExitObservation::Exited(Some(status))) => {
            tracing::warn!(elapsed_ms, code, status, %err, source_ip, "--mirror-window 在返回 Ready 前断开连接（子进程已退出）");
        }
        (HostHandshakePhase::WaitReadyEof, ChildExitObservation::StillRunning) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "--mirror-window 在返回 Ready 前断开连接（子进程仍在运行）");
        }
        (
            HostHandshakePhase::WaitReadyEof,
            ChildExitObservation::Exited(None) | ChildExitObservation::PollError,
        ) => {
            tracing::warn!(elapsed_ms, code, %err, source_ip, "--mirror-window 在返回 Ready 前断开连接（退出状态未知）");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::logging::Reason;

    #[test]
    fn io_error_reason_codes_stay_within_logging_whitelist() {
        let cases = [
            (io::ErrorKind::TimedOut, Reason::Timeout),
            (io::ErrorKind::BrokenPipe, Reason::Disconnected),
            (io::ErrorKind::UnexpectedEof, Reason::Disconnected),
            (io::ErrorKind::ConnectionReset, Reason::Disconnected),
            (io::ErrorKind::NotFound, Reason::NotFound),
            (io::ErrorKind::InvalidData, Reason::InvalidInput),
            (io::ErrorKind::ConnectionRefused, Reason::Transport),
            (io::ErrorKind::Other, Reason::Internal),
        ];
        for (kind, expected) in cases {
            let err = io::Error::new(kind, "fixture-error");
            let code = io_error_reason_code(&err);
            assert_eq!(Reason::from_code(code), Some(expected));
        }
    }

    #[test]
    fn backend_and_first_frame_status_encodings_are_stable() {
        assert_eq!(wgpu_backend_code(wgpu::Backend::Vulkan), 1);
        assert_eq!(wgpu_backend_code(wgpu::Backend::Metal), 2);
        assert_eq!(wgpu_backend_code(wgpu::Backend::Dx12), 3);
        assert_eq!(wgpu_backend_code(wgpu::Backend::Gl), 4);
        assert_eq!(wgpu_backend_code(wgpu::Backend::BrowserWebGpu), 5);

        assert_eq!(first_frame_status(None), 0);
        assert_eq!(first_frame_status(Some(RenderOutcome::Presented)), 1);
        assert_eq!(first_frame_status(Some(RenderOutcome::Reconfigured)), 2);
        assert_eq!(first_frame_status(Some(RenderOutcome::Skipped)), 3);
    }

    #[cfg(unix)]
    #[test]
    fn inspect_child_exit_before_kill_distinguishes_exit_code_signal_and_running() {
        use std::process::{Command, Stdio};

        let mut exited_ok = Command::new("sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("拉起 exit 0 子进程");
        assert_eq!(
            inspect_child_exit_before_kill(&mut exited_ok, true),
            ChildExitObservation::Exited(Some(0))
        );

        let mut exited_err = Command::new("sh")
            .args(["-c", "exit 42"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("拉起 exit 42 子进程");
        assert_eq!(
            inspect_child_exit_before_kill(&mut exited_err, true),
            ChildExitObservation::Exited(Some(42))
        );

        let mut signaled = Command::new("sh")
            .args(["-c", "kill -9 $$"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("拉起自杀信号子进程");
        assert_eq!(
            inspect_child_exit_before_kill(&mut signaled, true),
            ChildExitObservation::Exited(Some(-9))
        );

        let mut sleeping = Command::new("sh")
            .args(["-c", "sleep 10"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("拉起 sleep 子进程");
        assert_eq!(
            inspect_child_exit_before_kill(&mut sleeping, false),
            ChildExitObservation::StillRunning
        );
        let _ = sleeping.kill();
        let _ = sleeping.wait();
    }

    fn assert_registered_and_clean(rows: &[crate::host::logging::Record], secrets: &[&str]) {
        assert!(!rows.is_empty(), "应采集到至少一条脱敏诊断记录");
        for row in rows {
            assert!(!row.file.is_empty(), "日志记录缺少源码路径: {row:?}");
            assert!(row.line > 0, "日志记录缺少源码行号: {row:?}");
            assert_ne!(
                row.message, "外部组件事件",
                "新增投屏初始化日志必须命中静态目录: {row:?}"
            );
            let serialized = serde_json::to_vec(row).expect("序列化诊断记录");
            assert!(
                crate::host::logging::tests::checked_record(&serialized).is_some(),
                "诊断记录未通过 Record::checked 校验: {row:?}"
            );
            let text = String::from_utf8(serialized).expect("UTF-8 JSON");
            for secret in secrets {
                assert!(
                    !text.contains(secret),
                    "脱敏记录泄露敏感字面量 {secret}: {text}"
                );
            }
        }
    }

    #[test]
    fn mirror_init_stage_success_and_adapter_metrics_survive_sanitization() {
        use crate::host::logging::Role;
        let all_stages = [
            MirrorInitStage::IpcConnect,
            MirrorInitStage::InitRecv,
            MirrorInitStage::Decoder,
            MirrorInitStage::NativeWindow,
            MirrorInitStage::Surface,
            MirrorInitStage::Adapter,
            MirrorInitStage::Device,
            MirrorInitStage::SurfaceConfigure,
            MirrorInitStage::Pipeline,
            MirrorInitStage::FirstFrame,
            MirrorInitStage::ReadyForward,
            MirrorInitStage::Unknown,
        ];

        let rows = crate::host::logging::tests::capture_with_role(Role::Mirror, || {
            for (idx, stage) in all_stages.into_iter().enumerate() {
                log_stage_ok(stage, Duration::from_millis((idx as u64 + 1) * 10));
            }
            log_adapter_selected(false, wgpu::Backend::Dx12, Duration::from_millis(245));
            log_adapter_selected(true, wgpu::Backend::Vulkan, Duration::from_millis(890));
            log_first_frame(Duration::from_millis(12), Some(RenderOutcome::Presented));
            log_first_frame(Duration::from_millis(18), Some(RenderOutcome::Reconfigured));
            log_first_frame(Duration::from_millis(7), Some(RenderOutcome::Skipped));
            log_first_frame(Duration::from_millis(3), None);
        });

        assert_eq!(rows.len(), all_stages.len() + 6);
        assert_registered_and_clean(&rows, &[]);

        for (idx, row) in rows[..all_stages.len()].iter().enumerate() {
            assert_eq!(row.metrics.elapsed_ms, Some((idx as u64 + 1) * 10));
        }

        let hw = &rows[all_stages.len()];
        assert_eq!(hw.message, "WGPU 初始化阶段完成：硬件适配器");
        assert_eq!(hw.metrics.elapsed_ms, Some(245));
        assert_eq!(hw.metrics.status, Some(3));

        let sw = &rows[all_stages.len() + 1];
        assert_eq!(sw.message, "WGPU 初始化阶段完成：软件回退适配器");
        assert_eq!(sw.metrics.elapsed_ms, Some(890));
        assert_eq!(sw.metrics.status, Some(1));

        let first_statuses: Vec<Option<i64>> = rows[all_stages.len() + 2..]
            .iter()
            .map(|row| row.metrics.status)
            .collect();
        assert_eq!(first_statuses, vec![Some(1), Some(2), Some(3), Some(0)]);
    }

    #[test]
    fn mirror_init_failures_and_child_exit_status_strip_secrets_and_keep_structured_fields() {
        use crate::host::logging::Role;
        let secret_ip = "fixture-secret-ip";
        let secret_gpu = "fixture-secret-gpu";
        let secret_path = "fixture-secret-path";
        let secrets = [secret_ip, secret_gpu, secret_path];
        let all_stages = [
            MirrorInitStage::IpcConnect,
            MirrorInitStage::InitRecv,
            MirrorInitStage::Decoder,
            MirrorInitStage::NativeWindow,
            MirrorInitStage::Surface,
            MirrorInitStage::Adapter,
            MirrorInitStage::Device,
            MirrorInitStage::SurfaceConfigure,
            MirrorInitStage::Pipeline,
            MirrorInitStage::FirstFrame,
            MirrorInitStage::ReadyForward,
            MirrorInitStage::Unknown,
        ];

        let child_rows = crate::host::logging::tests::capture_with_role(Role::Mirror, || {
            for stage in all_stages {
                log_stage_failed(
                    stage,
                    Duration::from_millis(321),
                    stage_failure_code(stage),
                    &format!("{secret_gpu}:{secret_path}"),
                );
            }
        });
        assert_eq!(child_rows.len(), all_stages.len());
        assert_registered_and_clean(&child_rows, &secrets);
        for (stage, row) in all_stages.into_iter().zip(&child_rows) {
            assert_eq!(row.metrics.elapsed_ms, Some(321));
            assert_eq!(
                row.metrics.code,
                Reason::from_code(stage_failure_code(stage))
            );
        }

        let win_access_violation = i64::from(0xC000_0005_u32 as i32);
        let host_rows = crate::host::logging::tests::capture_with_role(Role::App, || {
            for stage in all_stages {
                log_host_subprocess_failed(
                    stage,
                    Duration::from_millis(456),
                    secret_gpu,
                    secret_ip,
                );
            }
            log_host_wait_error(
                HostHandshakePhase::WaitReady,
                Duration::from_millis(10_002),
                "timeout",
                ChildExitObservation::StillRunning,
                &secret_path,
                secret_ip,
            );
            log_host_wait_error(
                HostHandshakePhase::WaitReadyEof,
                Duration::from_millis(180),
                "disconnected",
                ChildExitObservation::Exited(Some(win_access_violation)),
                &secret_path,
                secret_ip,
            );
            log_host_wait_error(
                HostHandshakePhase::Accept,
                Duration::from_millis(95),
                "disconnected",
                ChildExitObservation::Exited(Some(-11)),
                &secret_path,
                secret_ip,
            );
            log_host_wait_error(
                HostHandshakePhase::SendInit,
                Duration::from_millis(40),
                "transport",
                ChildExitObservation::PollError,
                &secret_path,
                secret_ip,
            );
        });
        assert_eq!(host_rows.len(), all_stages.len() + 4);
        assert_registered_and_clean(&host_rows, &secrets);

        let wait_timeout = &host_rows[all_stages.len()];
        assert_eq!(wait_timeout.metrics.elapsed_ms, Some(10_002));
        assert_eq!(wait_timeout.metrics.code, Some(Reason::Timeout));
        assert_eq!(wait_timeout.metrics.status, None);
        assert!(wait_timeout.message.contains("子进程仍在运行"));

        let win_crash = &host_rows[all_stages.len() + 1];
        assert_eq!(win_crash.metrics.elapsed_ms, Some(180));
        assert_eq!(win_crash.metrics.code, Some(Reason::Disconnected));
        assert_eq!(win_crash.metrics.status, Some(win_access_violation));
        assert!(win_crash.message.contains("子进程已退出"));

        let unix_sig = &host_rows[all_stages.len() + 2];
        assert_eq!(unix_sig.metrics.elapsed_ms, Some(95));
        assert_eq!(unix_sig.metrics.code, Some(Reason::Disconnected));
        assert_eq!(unix_sig.metrics.status, Some(-11));

        let poll_err = &host_rows[all_stages.len() + 3];
        assert_eq!(poll_err.metrics.elapsed_ms, Some(40));
        assert_eq!(poll_err.metrics.code, Some(Reason::Transport));
        assert_eq!(poll_err.metrics.status, None);
        assert!(poll_err.message.contains("退出状态未知"));
    }

    #[test]
    fn mirror_window_ready_and_first_valid_video_frame_telemetry_are_registered_and_clean() {
        use crate::host::logging::Role;

        let rows = crate::host::logging::tests::capture_with_role(Role::Mirror, || {
            log_window_ready(Duration::from_millis(128));
            log_first_keyframe_sent(Duration::from_millis(64));
            log_first_valid_video_frame(
                Duration::from_millis(310),
                Duration::from_millis(14),
                false,
            );
            log_first_valid_video_frame(
                Duration::from_millis(285),
                Duration::from_millis(9),
                true,
            );
        });

        assert_eq!(rows.len(), 4);
        assert_registered_and_clean(&rows, &["192.0.2.1", "/tmp/mirror"]);

        assert_eq!(rows[0].message, "投屏窗口初始化完成：窗口已就绪");
        assert_eq!(rows[0].metrics.elapsed_ms, Some(128));

        assert_eq!(rows[1].message, "投屏窗口已发出首个视频关键帧");
        assert_eq!(rows[1].metrics.elapsed_ms, Some(64));

        assert_eq!(rows[2].message, "投屏窗口首个有效视频帧已呈现");
        assert_eq!(rows[2].metrics.elapsed_ms, Some(310));
        assert_eq!(rows[2].metrics.status, Some(1));

        assert_eq!(rows[3].message, "投屏窗口首个有效视频帧已呈现");
        assert_eq!(rows[3].metrics.elapsed_ms, Some(285));
        assert_eq!(rows[3].metrics.status, Some(2));
    }
}
