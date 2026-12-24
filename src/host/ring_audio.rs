//! 跨平台本地查找响铃提示音播放适配。
//!
//! 将 Linux（PipeWire / PulseAudio / Canberra）与 Windows（Win32 `MessageBeep`）的
//! 宿主音频播放逻辑收敛在 `host` 层，避免平台路径和外部命令泄漏到 `runtime`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 查找设备本地响铃的最大持续时长。
pub const RINGFIND_MAX_DURATION: Duration = Duration::from_secs(30);

/// 启动非阻塞后台响铃告警播放循环。
///
/// 同一时刻最多只运行一个播放线程（由 `active_flag` 防重入）；
/// 每次循环检查 `is_ringing()`，一旦被外部停止或超过 30 秒上限即立刻退出并触发 `on_timeout`。
pub fn start_ring_alert_loop(
    active_flag: Arc<AtomicBool>,
    is_ringing: Arc<dyn Fn() -> bool + Send + Sync>,
    on_timeout: Arc<dyn Fn() + Send + Sync>,
) {
    if active_flag.swap(true, Ordering::SeqCst) {
        return;
    }
    let flag_for_thread = Arc::clone(&active_flag);
    let spawn_result = std::thread::Builder::new()
        .name("xiaomi-ringfind-audio".into())
        .spawn(move || {
            let started = Instant::now();
            play_loop_until(started, &*is_ringing);
            on_timeout();
            flag_for_thread.store(false, Ordering::SeqCst);
        });
    if spawn_result.is_err() {
        active_flag.store(false, Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
fn play_loop_until(started: Instant, is_ringing: &dyn Fn() -> bool) {
    const SOUND_CANDIDATES: &[&str] = &[
        "/usr/share/sounds/freedesktop/stereo/alarm-clock-elapsed.oga",
        "/usr/share/sounds/freedesktop/stereo/phone-incoming-call.oga",
        "/usr/share/sounds/freedesktop/stereo/bell.oga",
    ];
    let sound_path = SOUND_CANDIDATES
        .iter()
        .copied()
        .find(|path| std::path::Path::new(path).is_file())
        .unwrap_or(SOUND_CANDIDATES[0]);

    while started.elapsed() < RINGFIND_MAX_DURATION {
        if !is_ringing() {
            break;
        }
        let mut child_opt = spawn_linux_player(sound_path);
        if let Some(ref mut child) = child_opt {
            loop {
                if !is_ringing() || started.elapsed() >= RINGFIND_MAX_DURATION {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        } else {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(target_os = "linux")]
fn spawn_linux_player(sound_path: &str) -> Option<std::process::Child> {
    use std::process::{Command, Stdio};

    Command::new("pw-play")
        .arg(sound_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
        .or_else(|| {
            Command::new("paplay")
                .arg(sound_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        })
        .or_else(|| {
            Command::new("canberra-gtk-play")
                .args(["-i", "alarm-clock-elapsed"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        })
}

#[cfg(target_os = "windows")]
fn play_loop_until(started: Instant, is_ringing: &dyn Fn() -> bool) {
    /// `MB_ICONEXCLAMATION`：系统醒目告警提示音，不依赖外部文件路径。
    const MB_ICONEXCLAMATION: u32 = 0x0000_0030;

    #[link(name = "user32")]
    extern "system" {
        fn MessageBeep(u_type: u32) -> i32;
    }

    while started.elapsed() < RINGFIND_MAX_DURATION {
        if !is_ringing() {
            break;
        }
        // SAFETY: `MessageBeep` 仅接受预定义系统提示音枚举值，无内存指针参数。
        unsafe {
            MessageBeep(MB_ICONEXCLAMATION);
        }
        for _ in 0..10 {
            if !is_ringing() || started.elapsed() >= RINGFIND_MAX_DURATION {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(target_os = "macos")]
fn play_loop_until(started: Instant, is_ringing: &dyn Fn() -> bool) {
    use std::process::{Command, Stdio};

    /// `kSystemSoundID_UserPreferredAlert`：系统默认告警提示音（无系统音频文件时兜底）。
    const USER_PREFERRED_ALERT: u32 = 0x0000_1000;
    const SOUND_CANDIDATES: &[&str] = &[
        "/System/Library/Sounds/Ping.aiff",
        "/System/Library/Sounds/Glass.aiff",
        "/System/Library/Sounds/Sosumi.aiff",
    ];

    #[link(name = "AudioToolbox", kind = "framework")]
    extern "C" {
        fn AudioServicesPlayAlertSound(in_system_sound_id: u32);
    }

    let available: Vec<&str> = SOUND_CANDIDATES
        .iter()
        .copied()
        .filter(|path| std::path::Path::new(path).is_file())
        .collect();

    let mut index = 0usize;
    while started.elapsed() < RINGFIND_MAX_DURATION {
        if !is_ringing() {
            break;
        }
        let child_opt = if available.is_empty() {
            None
        } else {
            let sound = available[index % available.len()];
            index = index.wrapping_add(1);
            Command::new("afplay")
                .arg(sound)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        };

        if let Some(mut child) = child_opt {
            loop {
                if !is_ringing() || started.elapsed() >= RINGFIND_MAX_DURATION {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        } else {
            // 无系统音频文件或 afplay 不可用时，回退至 AudioToolbox 系统提示音。
            // SAFETY: `AudioServicesPlayAlertSound` 仅接收预定义系统提示音 ID，无指针参数。
            unsafe {
                AudioServicesPlayAlertSound(USER_PREFERRED_ALERT);
            }
            for _ in 0..10 {
                if !is_ringing() || started.elapsed() >= RINGFIND_MAX_DURATION {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn play_loop_until(started: Instant, is_ringing: &dyn Fn() -> bool) {
    while started.elapsed() < RINGFIND_MAX_DURATION && is_ringing() {
        std::thread::sleep(Duration::from_millis(200));
    }
}
