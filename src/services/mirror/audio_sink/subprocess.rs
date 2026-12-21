//! 跨平台子进程 PCM 输出回退。

use tracing::info;

pub(super) struct SubprocessPcmSink {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    pub(super) sample_rate: u32,
}

impl SubprocessPcmSink {
    #[cfg(target_os = "linux")]
    pub(super) fn spawn_linux(sample_rate: u32) -> Option<Self> {
        use std::process::{Command, Stdio};
        let rate_str = sample_rate.to_string();

        if let Ok(mut child) = Command::new("pw-cat")
            .args([
                "--playback",
                "--raw",
                "--format",
                "s16",
                "--rate",
                &rate_str,
                "--channels",
                "2",
                "--latency",
                "20ms",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(stdin) = child.stdin.take() {
                info!(
                    sample_rate,
                    "Opened PipeWire pw-cat low-latency mirror audio sink"
                );
                return Some(Self {
                    child,
                    stdin: Some(stdin),
                    sample_rate,
                });
            }
            let _ = child.kill();
        }

        if let Ok(mut child) = Command::new("aplay")
            .args([
                "-q",
                "-t",
                "raw",
                "-f",
                "S16_LE",
                "-r",
                &rate_str,
                "-c",
                "2",
                "--buffer-size=2048",
                "--period-size=512",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(stdin) = child.stdin.take() {
                info!(
                    sample_rate,
                    "Opened ALSA aplay low-latency mirror audio sink"
                );
                return Some(Self {
                    child,
                    stdin: Some(stdin),
                    sample_rate,
                });
            }
            let _ = child.kill();
        }
        None
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub(super) fn spawn_ffplay_nodisp(sample_rate: u32) -> Option<Self> {
        use std::process::{Command, Stdio};
        let rate_str = sample_rate.to_string();
        let mut child = Command::new("ffplay")
            .args([
                "-nodisp",
                "-loglevel",
                "quiet",
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "-f",
                "s16le",
                "-ar",
                &rate_str,
                "-ac",
                "2",
                "-i",
                "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some(Self {
            child,
            stdin: Some(stdin),
            sample_rate,
        })
    }

    pub(super) fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        use std::io::Write;
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        stdin.write_all(pcm_s16le).is_ok() && stdin.flush().is_ok()
    }
}

impl Drop for SubprocessPcmSink {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
