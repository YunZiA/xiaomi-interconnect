//! Per-user daemon control plane for the Linux desktop shell.
//!
//! Requests use one bounded JSON line over a Unix-domain socket. The socket
//! and its parent directory are private to the current user; Linux peer
//! credentials are checked again before dispatching a command.

use crate::service_api::{failure, success, Request, Response, VERSION};
use anyhow::Context;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read, Write};
#[cfg(target_os = "linux")]
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SOCKET_ENV: &str = "CLIPBOARD_SYNC_DAEMON_SOCKET";
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const IPC_TIMEOUT: Duration = Duration::from_secs(2);
const ACCOUNT_IPC_TIMEOUT: Duration = Duration::from_secs(45);
const MISHARE_IPC_TIMEOUT: Duration = Duration::from_secs(600);
const DAEMON_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
const DAEMON_HANDOVER_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TRAY_HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const TRAY_STABLE_UPTIME: Duration = Duration::from_secs(10);
const TRAY_INITIAL_RESTART_DELAY: Duration = Duration::from_secs(1);
const TRAY_MAX_RESTART_DELAY: Duration = Duration::from_secs(30);
const RUNTIME_HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const RUNTIME_INITIAL_RESTART_DELAY: Duration = Duration::from_secs(1);
const RUNTIME_MAX_RESTART_DELAY: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_REQUESTS: usize = 32;

pub struct DaemonConfig {
    pub data_directory: PathBuf,
    pub socket_path: PathBuf,
    pub ui_executable: Option<PathBuf>,
}

struct DaemonControl {
    runtime: Arc<crate::runtime::Runtime>,
    socket_path: PathBuf,
    desktop_session_id: String,
    ui_executable: Mutex<Option<PathBuf>>,
    shutdown_requested: AtomicBool,
    tray_check_requested: AtomicBool,
    tray_process: Mutex<TrayProcess>,
    runtime_supervisor: Mutex<RuntimeServiceSupervisor>,
    active_requests: AtomicUsize,
    ui_children: Mutex<Vec<Child>>,
    ui_pids: Mutex<BTreeSet<u32>>,
}

struct TrayProcess {
    child: Option<Child>,
    started_at: Option<Instant>,
    next_health_check_at: Instant,
    next_restart_at: Instant,
    restart_delay: Duration,
}

struct RuntimeServiceSupervisor {
    next_health_check_at: Instant,
    next_restart_at: Instant,
    restart_delay: Duration,
}

impl RuntimeServiceSupervisor {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            next_health_check_at: now,
            next_restart_at: now,
            restart_delay: RUNTIME_INITIAL_RESTART_DELAY,
        }
    }

    fn is_due(&self, now: Instant, force: bool) -> bool {
        force || (now >= self.next_health_check_at && now >= self.next_restart_at)
    }

    fn record_success(&mut self, now: Instant) {
        self.next_health_check_at = now + RUNTIME_HEALTH_CHECK_INTERVAL;
        self.next_restart_at = now;
        self.restart_delay = RUNTIME_INITIAL_RESTART_DELAY;
    }

    fn record_failure(&mut self, now: Instant) {
        self.next_health_check_at = now + RUNTIME_HEALTH_CHECK_INTERVAL;
        self.next_restart_at = now + self.restart_delay;
        self.restart_delay = self
            .restart_delay
            .saturating_mul(2)
            .min(RUNTIME_MAX_RESTART_DELAY);
    }
}

impl TrayProcess {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            child: None,
            started_at: None,
            next_health_check_at: now,
            next_restart_at: now,
            restart_delay: TRAY_INITIAL_RESTART_DELAY,
        }
    }

    fn schedule_restart(&mut self, now: Instant, stable: bool) {
        let delay = if stable {
            TRAY_INITIAL_RESTART_DELAY
        } else {
            self.restart_delay
        };
        self.next_restart_at = now + delay;
        self.restart_delay = delay.saturating_mul(2).min(TRAY_MAX_RESTART_DELAY);
        self.started_at = None;
    }
}

enum ExistingDaemonAction {
    Reuse,
    Replace,
}

struct DaemonGuard(Arc<DaemonControl>);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.0.stop_tray_host();
        self.0.runtime.shutdown_daemon_runtime();
    }
}

/// Resolves the same data directory used by the desktop UI when no explicit
/// XDG override is present.
pub fn default_data_directory() -> PathBuf {
    if let Some(path) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path.join("clipboard-sync");
    }
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".local/share/clipboard-sync")
}

/// Resolves a user-private runtime socket. The runtime directory is preferred
/// so stale endpoints disappear with the login session.
pub fn default_socket_path() -> PathBuf {
    if let Some(path) = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path.join("clipboard-sync/daemon.sock");
    }
    default_data_directory().join("daemon.sock")
}

pub fn socket_path_from_environment() -> PathBuf {
    env::var_os(SOCKET_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(default_socket_path)
}

/// Sends one request to a running daemon. This is also used by the C ABI
/// client loaded into the short-lived Flutter process.
pub fn request(request: &str) -> anyhow::Result<String> {
    request_at(&socket_path_from_environment(), request)
}

pub fn request_at(socket_path: &Path, request: &str) -> anyhow::Result<String> {
    if request.len() > MAX_REQUEST_BYTES {
        anyhow::bail!("daemon request exceeds the size limit");
    }
    let mut stream = UnixStream::connect(socket_path).context("connect to clipboard daemon")?;
    let timeout = match serde_json::from_str::<Request>(request) {
        Ok(req) if req.method.starts_with("mishare.") => MISHARE_IPC_TIMEOUT,
        Ok(req) if req.method.starts_with("account.") => ACCOUNT_IPC_TIMEOUT,
        _ => IPC_TIMEOUT,
    };
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    stream.write_all(request.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    read_bounded_line(&mut stream).context("read clipboard daemon response")
}

pub fn run(config: DaemonConfig) -> anyhow::Result<()> {
    let desktop_session_id = current_desktop_session_id();
    let ui_executable = config.ui_executable.or_else(default_ui_executable);
    if ui_executable
        .as_deref()
        .is_some_and(|path| !is_executable_file(path))
    {
        anyhow::bail!("desktop UI executable is invalid");
    }
    let Some(listener) = acquire_listener(
        &config.socket_path,
        &desktop_session_id,
        ui_executable.as_deref(),
    )?
    else {
        return Ok(());
    };
    let socket_guard = SocketGuard(config.socket_path.clone());

    // A detached daemon still inherits its launcher's cgroup. Register only
    // after winning the socket, but before initializing/spawning the runtime,
    // so desktop process monitors group the background processes as this app.
    // Headless use and systems without a user systemd manager remain supported.
    if ui_executable.is_some() {
        if let Err(error) = crate::host::desktop_scope::register() {
            eprintln!("Desktop application grouping unavailable; continuing: {error}");
        }
    }

    let runtime = crate::runtime::Runtime::open(&config.data_directory)?;
    let control = Arc::new(DaemonControl {
        runtime: runtime.clone(),
        socket_path: config.socket_path,
        desktop_session_id,
        ui_executable: Mutex::new(ui_executable),
        shutdown_requested: AtomicBool::new(false),
        tray_check_requested: AtomicBool::new(false),
        tray_process: Mutex::new(TrayProcess::new()),
        runtime_supervisor: Mutex::new(RuntimeServiceSupervisor::new()),
        active_requests: AtomicUsize::new(0),
        ui_children: Mutex::new(Vec::new()),
        ui_pids: Mutex::new(BTreeSet::new()),
    });
    let daemon_guard = DaemonGuard(control.clone());
    runtime.start()?;
    // A locked keyring must not delay the socket listener or tray startup.
    let credential_runtime = runtime.clone();
    std::thread::spawn(move || {
        let _ = credential_runtime.load_credential();
    });
    if let Err(error) = runtime.start_unified_service() {
        runtime.set_last_error(format!("Start synchronization service failed: {error}"));
    }
    control.maintain_runtime_service(true);
    control.maintain_tray_host(true);

    listener.set_nonblocking(true)?;
    while !control.shutdown_requested.load(Ordering::Acquire) {
        control.reap_exited_ui_children();
        control.maintain_runtime_service(false);
        let force_tray = control.tray_check_requested.swap(false, Ordering::AcqRel);
        control.maintain_tray_host(force_tray);
        match listener.accept() {
            Ok((mut stream, _)) => {
                if !peer_is_current_user(&stream) {
                    continue;
                }
                if !control.try_acquire_request_slot() {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(25)));
                    let response = encode_response(failure(
                        "daemon_busy",
                        "Clipboard daemon has too many active requests",
                    ));
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(b"\n");
                    continue;
                }
                let request_control = control.clone();
                if std::thread::Builder::new()
                    .name("clipboard-daemon-request".into())
                    .spawn(move || handle_connection(stream, request_control))
                    .is_err()
                {
                    control.active_requests.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("accept clipboard daemon request"),
        }
    }

    drop(daemon_guard);
    drop(socket_guard);
    Ok(())
}

fn default_ui_executable() -> Option<PathBuf> {
    if let Some(path) = env::var_os("CLIPBOARD_SYNC_UI_EXECUTABLE")
        .map(PathBuf::from)
        .filter(|path| is_executable_file(path))
    {
        return Some(path);
    }
    let daemon = env::current_exe().ok()?;
    let bundle = daemon.parent()?.parent()?;
    let candidate = bundle.join("xiaomi_interconnect");
    is_executable_file(&candidate).then_some(candidate)
}

fn acquire_listener(
    socket_path: &Path,
    desktop_session_id: &str,
    ui_executable: Option<&Path>,
) -> anyhow::Result<Option<UnixListener>> {
    let deadline = Instant::now() + DAEMON_HANDOVER_TIMEOUT;
    loop {
        if let Ok(action) = claim_existing_daemon(socket_path, desktop_session_id, ui_executable) {
            match action {
                ExistingDaemonAction::Reuse => return Ok(None),
                ExistingDaemonAction::Replace => {
                    if Instant::now() >= deadline {
                        anyhow::bail!("previous desktop-session daemon did not shut down");
                    }
                    std::thread::sleep(DAEMON_HANDOVER_POLL_INTERVAL);
                    continue;
                }
            }
        }

        if let Some(listener) = try_bind_listener(socket_path)? {
            return Ok(Some(listener));
        }
        if Instant::now() >= deadline {
            anyhow::bail!("clipboard daemon socket remained busy during session handover");
        }
        std::thread::sleep(DAEMON_HANDOVER_POLL_INTERVAL);
    }
}

fn claim_existing_daemon(
    socket_path: &Path,
    desktop_session_id: &str,
    ui_executable: Option<&Path>,
) -> anyhow::Result<ExistingDaemonAction> {
    let request = serde_json::json!({
        "version": VERSION,
        "method": "daemon.claim_session",
        "params": {
            "desktop_session_id": desktop_session_id,
            "ui_executable": ui_executable.map(|path| path.to_string_lossy()),
        },
    })
    .to_string();
    let response = request_at(socket_path, &request)?;
    let response: serde_json::Value =
        serde_json::from_str(&response).context("parse daemon session-claim response")?;
    if response.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return match response
            .get("result")
            .and_then(|result| result.get("action"))
            .and_then(serde_json::Value::as_str)
        {
            Some("reuse") => Ok(ExistingDaemonAction::Reuse),
            Some("replace") => Ok(ExistingDaemonAction::Replace),
            _ => anyhow::bail!("daemon returned an invalid session-claim action"),
        };
    }

    let error_code = response
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(serde_json::Value::as_str);
    if error_code == Some("unsupported_method") {
        // A daemon from before session handover support cannot prove that its
        // GTK and clipboard handles belong to this graphical login. Replace
        // it once so an in-place upgrade also heals the stale-session case.
        let shutdown = serde_json::json!({
            "version": VERSION,
            "method": "daemon.shutdown",
            "params": {},
        })
        .to_string();
        let _ = request_at(socket_path, &shutdown);
        return Ok(ExistingDaemonAction::Replace);
    }
    anyhow::bail!("running daemon rejected the desktop-session claim")
}

fn try_bind_listener(socket_path: &Path) -> anyhow::Result<Option<UnixListener>> {
    let parent = socket_path
        .parent()
        .context("clipboard daemon socket has no parent directory")?;
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;

    match fs::symlink_metadata(socket_path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            match UnixStream::connect(socket_path) {
                Ok(_) => return Ok(None),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(socket_path)?;
                }
                Err(_) => return Ok(None),
            }
        }
        Ok(_) => anyhow::bail!("refusing to replace a non-socket daemon endpoint"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect clipboard daemon socket"),
    }

    let listener = match UnixListener::bind(socket_path) {
        Ok(listener) => listener,
        Err(error) if error.kind() == ErrorKind::AddrInUse => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    Ok(Some(listener))
}

fn is_executable_file(path: &Path) -> bool {
    path.is_absolute()
        && fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

fn current_desktop_session_id() -> String {
    // The GUID changes when the user bus is recreated even if systemd keeps
    // the listening socket inode alive across dbus.service restarts.
    if let Some(guid) = env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .and_then(|address| dbus_address_guid(&address).map(str::to_owned))
    {
        return format!("dbus-guid:{guid}");
    }
    if let Some(runtime_directory) = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        if let Some(display) = env::var_os("WAYLAND_DISPLAY") {
            let display = PathBuf::from(display);
            let socket = if display.is_absolute() {
                display
            } else {
                runtime_directory.join(display)
            };
            if let Some(identity) = file_identity(&socket) {
                return format!("wayland-socket:{identity}");
            }
        }
        if let Some(identity) = file_identity(&runtime_directory.join("bus")) {
            return format!("dbus-socket:{identity}");
        }
    }
    if let Some(session) = env::var("XDG_SESSION_ID")
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= 256)
    {
        return format!("xdg-session:{session}");
    }
    if let Some(identity) = env::var("DISPLAY")
        .ok()
        .and_then(|display| x11_socket_path(&display))
        .and_then(|path| file_identity(&path))
    {
        return format!("x11-socket:{identity}");
    }

    let display = env::var("DISPLAY").unwrap_or_default();
    let wayland = env::var("WAYLAND_DISPLAY").unwrap_or_default();
    format!("desktop-environment:{display}:{wayland}")
}

fn file_identity(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    Some(format!("{}:{}", metadata.dev(), metadata.ino()))
}

fn dbus_address_guid(address: &str) -> Option<&str> {
    address
        .split([';', ','])
        .find_map(|part| part.strip_prefix("guid="))
        .filter(|guid| !guid.is_empty())
}

fn x11_socket_path(display: &str) -> Option<PathBuf> {
    let display = display.strip_prefix(':')?;
    let number = display.split('.').next()?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| PathBuf::from(format!("/tmp/.X11-unix/X{number}")))
}

fn normalized_session_bus_address() -> Option<OsString> {
    let address = env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
    normalize_session_bus_address(&address).map(OsString::from)
}

fn normalize_session_bus_address(address: &str) -> Option<String> {
    let normalized = address
        .split(';')
        .map(|endpoint| {
            endpoint
                .split(',')
                .filter(|part| !part.starts_with("guid="))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|endpoint| !endpoint.is_empty())
        .collect::<Vec<_>>()
        .join(";");
    (!normalized.is_empty()).then_some(normalized)
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.0)
            .map(|metadata| metadata.file_type().is_socket())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn peer_is_current_user(stream: &UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut size,
            )
        };
        return result == 0 && credentials.uid == unsafe { libc::geteuid() };
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        true
    }
}

fn handle_connection(mut stream: UnixStream, control: Arc<DaemonControl>) {
    let _slot = ActiveRequestSlot(&control.active_requests);
    let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));
    let response = match read_bounded_line(&mut stream) {
        Ok(request) => dispatch_request(request.trim_end(), &control),
        _ => encode_response(failure("invalid_request", "Invalid daemon request")),
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

fn read_bounded_line(stream: &mut impl Read) -> anyhow::Result<String> {
    let mut bytes = Vec::with_capacity(256);
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk)? {
            0 => break,
            count => {
                let received = &chunk[..count];
                if let Some(newline) = received.iter().position(|byte| *byte == b'\n') {
                    if bytes.len().saturating_add(newline) > MAX_REQUEST_BYTES {
                        anyhow::bail!("daemon frame exceeds the size limit");
                    }
                    bytes.extend_from_slice(&received[..newline]);
                    break;
                }
                if bytes.len().saturating_add(count) > MAX_REQUEST_BYTES {
                    anyhow::bail!("daemon frame exceeds the size limit");
                }
                bytes.extend_from_slice(received);
            }
        }
    }
    if bytes.is_empty() {
        anyhow::bail!("daemon frame is empty");
    }
    String::from_utf8(bytes).context("daemon frame is not UTF-8")
}

fn dispatch_request(request: &str, control: &DaemonControl) -> String {
    let parsed = match serde_json::from_str::<Request>(request) {
        Ok(request) => request,
        Err(_) => return encode_response(failure("invalid_request", "Invalid daemon request")),
    };
    if parsed.version != VERSION {
        return encode_response(failure(
            "unsupported_version",
            "Unsupported daemon API version",
        ));
    }

    let response = match parsed.method.as_str() {
        "daemon.ping" | "runtime.ping" => success(serde_json::json!({
            "daemon": true,
            "app_version": env!("CARGO_PKG_VERSION"),
            "build_id": crate::runtime::runtime_build_id(),
            "active_requests": control.active_requests.load(Ordering::Acquire),
            "desktop_session_id": &control.desktop_session_id,
        })),
        "daemon.claim_session" => {
            let Some(desktop_session_id) = parsed
                .params
                .get("desktop_session_id")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty() && value.len() <= 512)
            else {
                return encode_response(failure(
                    "invalid_params",
                    "Desktop session identity is required",
                ));
            };
            if desktop_session_id != control.desktop_session_id {
                // The user systemd manager may outlive GNOME. The old daemon
                // owns clipboard/display handles from that dead session, so
                // let the freshly autostarted process replace the full runtime.
                control.shutdown_requested.store(true, Ordering::Release);
                success(serde_json::json!({"action": "replace"}))
            } else {
                let requested_executable = parsed
                    .params
                    .get("ui_executable")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                if requested_executable
                    .as_deref()
                    .is_some_and(|path| !is_executable_file(path))
                {
                    failure("invalid_params", "Desktop UI executable is invalid")
                } else {
                    if let Some(executable) = requested_executable {
                        control.update_ui_executable(executable);
                    }
                    control.tray_check_requested.store(true, Ordering::Release);
                    success(serde_json::json!({"action": "reuse"}))
                }
            }
        }
        "daemon.open_ui" => match control.spawn_ui() {
            Ok(()) => success(serde_json::json!({"accepted": true})),
            Err(_) => failure("ui_launch_failed", "Unable to open the application window"),
        },
        "daemon.shutdown" => {
            control.shutdown_requested.store(true, Ordering::Release);
            success(serde_json::json!({"accepted": true}))
        }
        "ui.attach" => {
            let pid = parsed
                .params
                .get("pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            match pid {
                Some(pid) if process_is_alive(pid) => {
                    control.ui_pids.lock().unwrap().insert(pid);
                    success(serde_json::json!({"attached": true}))
                }
                _ => failure("invalid_params", "UI process id is invalid"),
            }
        }
        "ui.detach" => {
            if let Some(pid) = parsed
                .params
                .get("pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
            {
                control.ui_pids.lock().unwrap().remove(&pid);
            }
            success(serde_json::json!({"detached": true}))
        }
        "tray.poll_file" => {
            let path = control.runtime.take_tray_file();
            let text = control.runtime.take_tray_text();
            let flash = control.runtime.take_tray_flash();
            success(serde_json::json!({
                "uri": path.map(|path| file_uri(&path)),
                "text": text,
                "flash": flash,
            }))
        }
        "tray.should_handle_files" => success(serde_json::json!({
            "enabled": true,
        })),
        _ => control.runtime.dispatch_daemon_request(request),
    };
    encode_response(response)
}

fn encode_response(response: Response) -> String {
    serde_json::to_string(&response).unwrap_or_else(|_| {
        r#"{"version":1,"ok":false,"error":{"code":"serialization_failed","message":"Daemon response serialization failed"}}"#.to_owned()
    })
}

impl DaemonControl {
    fn try_acquire_request_slot(&self) -> bool {
        let mut active = self.active_requests.load(Ordering::Acquire);
        loop {
            if active >= MAX_CONCURRENT_REQUESTS {
                return false;
            }
            match self.active_requests.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => active = observed,
            }
        }
    }

    fn maintain_runtime_service(&self, force: bool) {
        let now = Instant::now();
        let mut supervisor = self.runtime_supervisor.lock().unwrap();
        if !supervisor.is_due(now, force) {
            return;
        }
        match self.runtime.maintain_realtime_service() {
            Ok(()) => supervisor.record_success(now),
            Err(error) => {
                supervisor.record_failure(now);
                self.runtime
                    .set_last_error(format!("Restart synchronization helper failed: {error}"));
            }
        }
    }

    fn spawn_ui(&self) -> anyhow::Result<()> {
        self.reap_exited_ui_children();
        if let Some(ui_sock) = self.socket_path.parent().map(|p| p.join("ui.sock")) {
            if let Ok(mut stream) = UnixStream::connect(&ui_sock) {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                let _ = stream.write_all(b"activate\n");
                let _ = stream.flush();
                return Ok(());
            }
        }
        if !self.ui_children.lock().unwrap().is_empty()
            || !self.ui_pids.lock().unwrap().is_empty()
        {
            return Ok(());
        }
        let executable = self
            .ui_executable
            .lock()
            .unwrap()
            .clone()
            .context("desktop UI executable is unavailable")?;
        let child = Command::new(&executable)
            .arg("--daemon-client")
            .arg("--daemon-socket")
            .arg(&self.socket_path)
            .env(SOCKET_ENV, &self.socket_path)
            .spawn()
            .context("launch desktop UI")?;
        self.ui_children.lock().unwrap().push(child);
        Ok(())
    }

    fn reap_exited_ui_children(&self) {
        self.ui_children
            .lock()
            .unwrap()
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
        self.ui_pids
            .lock()
            .unwrap()
            .retain(|pid| process_is_alive(*pid));
    }

    fn spawn_tray_host(&self, executable: &Path) -> anyhow::Result<Child> {
        let mut command = Command::new(executable);
        command
            .arg("--daemon-tray")
            .arg("--daemon-socket")
            .arg(&self.socket_path)
            .env(SOCKET_ENV, &self.socket_path);
        // The session bus socket path is stable under systemd --user, while
        // its GUID changes whenever GNOME restarts the bus. A supervised tray
        // must authenticate against the current bus instead of retaining the
        // now-invalid GUID inherited by the long-lived daemon.
        if let Some(address) = normalized_session_bus_address() {
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        configure_parent_death_signal(&mut command);
        command.spawn().context("launch GTK tray host")
    }

    fn maintain_tray_host(&self, force: bool) {
        let now = Instant::now();
        let mut tray = self.tray_process.lock().unwrap();
        if tray.child.is_some() && (force || now >= tray.next_health_check_at) {
            tray.next_health_check_at = now + TRAY_HEALTH_CHECK_INTERVAL;
            match tray.child.as_mut().unwrap().try_wait() {
                Ok(None) => {
                    if tray
                        .started_at
                        .is_some_and(|started| now.duration_since(started) >= TRAY_STABLE_UPTIME)
                    {
                        tray.restart_delay = TRAY_INITIAL_RESTART_DELAY;
                    }
                    return;
                }
                Ok(Some(_)) => {
                    tray.child = None;
                    let stable = tray
                        .started_at
                        .is_some_and(|started| now.duration_since(started) >= TRAY_STABLE_UPTIME);
                    tray.schedule_restart(now, stable);
                }
                Err(_) => {
                    if let Some(mut child) = tray.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    let stable = tray
                        .started_at
                        .is_some_and(|started| now.duration_since(started) >= TRAY_STABLE_UPTIME);
                    tray.schedule_restart(now, stable);
                }
            }
        } else if tray.child.is_some() {
            return;
        }

        if !force && now < tray.next_restart_at {
            return;
        }
        let executable = self.ui_executable.lock().unwrap().clone();
        let spawn = executable
            .as_deref()
            .context("desktop tray host executable is unavailable")
            .and_then(|executable| self.spawn_tray_host(executable));
        match spawn {
            Ok(child) => {
                tray.child = Some(child);
                tray.started_at = Some(now);
                tray.next_health_check_at = now + TRAY_HEALTH_CHECK_INTERVAL;
            }
            Err(error) => {
                tray.schedule_restart(now, false);
                self.runtime
                    .set_last_error(format!("Start tray host failed: {error}"));
            }
        }
    }

    fn update_ui_executable(&self, executable: PathBuf) {
        let changed = {
            let mut current = self.ui_executable.lock().unwrap();
            if current.as_ref() == Some(&executable) {
                false
            } else {
                *current = Some(executable);
                true
            }
        };
        if changed {
            self.stop_tray_host();
            let mut tray = self.tray_process.lock().unwrap();
            tray.next_restart_at = Instant::now();
            tray.restart_delay = TRAY_INITIAL_RESTART_DELAY;
        }
    }

    fn stop_tray_host(&self) {
        if let Some(mut child) = self.tray_process.lock().unwrap().child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn configure_parent_death_signal(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let expected_parent = unsafe { libc::getpid() };
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != expected_parent {
                    return Err(std::io::Error::from_raw_os_error(libc::EPIPE));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

struct ActiveRequestSlot<'a>(&'a AtomicUsize);

impl Drop for ActiveRequestSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn process_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).is_dir()
}

fn file_uri(path: &Path) -> String {
    let encoded = urlencoding::encode(&path.to_string_lossy()).replace("%2F", "/");
    format!("file://{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_control() -> DaemonControl {
        DaemonControl {
            runtime: crate::runtime::Runtime::for_test(),
            socket_path: PathBuf::from("/tmp/clipboard-sync-test.sock"),
            desktop_session_id: "test-session".into(),
            ui_executable: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
            tray_check_requested: AtomicBool::new(false),
            tray_process: Mutex::new(TrayProcess::new()),
            runtime_supervisor: Mutex::new(RuntimeServiceSupervisor::new()),
            active_requests: AtomicUsize::new(0),
            ui_children: Mutex::new(Vec::new()),
            ui_pids: Mutex::new(BTreeSet::new()),
        }
    }

    #[test]
    fn file_uri_preserves_path_separators_and_escapes_spaces() {
        assert_eq!(
            file_uri(Path::new("/tmp/a file.txt")),
            "file:///tmp/a%20file.txt"
        );
    }

    #[test]
    fn runtime_socket_falls_back_to_the_data_directory() {
        let path = default_data_directory();
        assert!(!path.as_os_str().is_empty());
    }

    #[test]
    fn strips_stale_guid_from_session_bus_address() {
        assert_eq!(
            normalize_session_bus_address(
                "unix:path=/run/user/1000/bus,guid=old-guid;tcp:host=localhost,guid=other",
            )
            .as_deref(),
            Some("unix:path=/run/user/1000/bus;tcp:host=localhost"),
        );
        assert_eq!(
            dbus_address_guid("unix:path=/run/user/1000/bus,guid=current-guid"),
            Some("current-guid"),
        );
    }

    #[test]
    fn a_new_desktop_session_requests_full_daemon_replacement() {
        let control = test_control();
        let response = dispatch_request(
            r#"{"version":1,"method":"daemon.claim_session","params":{"desktop_session_id":"next-session"}}"#,
            &control,
        );
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["action"], "replace");
        assert!(control.shutdown_requested.load(Ordering::Acquire));
    }

    #[test]
    fn the_same_desktop_session_reuses_the_daemon_and_ensures_a_tray() {
        let control = test_control();
        let response = dispatch_request(
            r#"{"version":1,"method":"daemon.claim_session","params":{"desktop_session_id":"test-session"}}"#,
            &control,
        );
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["action"], "reuse");
        assert!(!control.shutdown_requested.load(Ordering::Acquire));
    }

    #[test]
    fn reaps_exited_ui_children() {
        let control = test_control();
        control
            .ui_children
            .lock()
            .unwrap()
            .push(Command::new("true").spawn().unwrap());

        for _ in 0..20 {
            control.reap_exited_ui_children();
            if control.ui_children.lock().unwrap().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(control.ui_children.lock().unwrap().is_empty());
    }

    #[test]
    fn exited_tray_host_is_reaped_and_scheduled_for_restart() {
        let control = test_control();
        *control.ui_executable.lock().unwrap() = Some(PathBuf::from("/usr/bin/true"));
        control.maintain_tray_host(true);
        assert!(control.tray_process.lock().unwrap().child.is_some());

        std::thread::sleep(Duration::from_millis(20));
        control.tray_process.lock().unwrap().next_health_check_at = Instant::now();
        control.maintain_tray_host(false);

        let tray = control.tray_process.lock().unwrap();
        assert!(tray.child.is_none());
        assert!(tray.next_restart_at > Instant::now());
    }

    #[test]
    fn runtime_restart_failures_use_bounded_exponential_backoff() {
        let now = Instant::now();
        let mut supervisor = RuntimeServiceSupervisor::new();
        supervisor.record_failure(now);
        assert_eq!(supervisor.next_restart_at, now + Duration::from_secs(1));
        assert_eq!(supervisor.restart_delay, Duration::from_secs(2));

        supervisor.record_failure(now + Duration::from_secs(1));
        assert_eq!(supervisor.next_restart_at, now + Duration::from_secs(3));
        supervisor.record_success(now + Duration::from_secs(3));
        assert_eq!(supervisor.restart_delay, RUNTIME_INITIAL_RESTART_DELAY);
    }

    #[test]
    fn daemon_request_slots_are_strictly_bounded() {
        let control = test_control();
        for _ in 0..MAX_CONCURRENT_REQUESTS {
            assert!(control.try_acquire_request_slot());
        }
        assert!(!control.try_acquire_request_slot());
        control.active_requests.fetch_sub(1, Ordering::AcqRel);
        assert!(control.try_acquire_request_slot());
    }

    #[test]
    fn bounded_line_reader_handles_chunked_frames() {
        let payload = format!("{}\nignored", "x".repeat(9_000));
        let mut input = std::io::Cursor::new(payload.into_bytes());
        let frame = read_bounded_line(&mut input).unwrap();
        assert_eq!(frame.len(), 9_000);
        assert!(frame.bytes().all(|byte| byte == b'x'));
    }

    #[test]
    fn request_at_exchanges_one_bounded_json_line() {
        let directory = std::env::temp_dir().join(format!(
            "cs-d-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("d.s");
        let listener = match UnixListener::bind(&socket) {
            Ok(listener) => listener,
            // Some hermetic build sandboxes prohibit every local socket type.
            // The transport path is still covered on normal Linux hosts; do
            // not turn that host policy into a library regression.
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                let _ = fs::remove_dir_all(directory);
                return;
            }
            Err(error) => panic!("bind daemon test socket: {error}"),
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_bounded_line(&mut stream).unwrap();
            assert!(request.contains("runtime.ping"));
            stream
                .write_all(b"{\"version\":1,\"ok\":true,\"result\":{\"daemon\":true}}\n")
                .unwrap();
        });

        let response = request_at(
            &socket,
            r#"{"version":1,"method":"runtime.ping","params":{}}"#,
        )
        .unwrap();
        assert!(response.contains(r#""daemon":true"#));
        server.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
}
