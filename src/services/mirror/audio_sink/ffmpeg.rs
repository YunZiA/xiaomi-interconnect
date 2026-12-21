//! 跨平台 ffmpeg 子进程 AAC 回退解码。

pub(super) struct FfmpegAudioPipeDecoder {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    pcm_rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl FfmpegAudioPipeDecoder {
    pub(super) fn spawn() -> Option<Self> {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-loglevel",
            "quiet",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-fflags",
            "nobuffer+flush_packets+discardcorrupt",
            "-flags",
            "low_delay",
            "-f",
            "aac",
            "-i",
            "pipe:0",
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW，避免子进程弹出控制台窗口。
        }

        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take()?;
        let mut stdout = child.stdout.take()?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("mirror-ffmpeg-audio-out".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stdout.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;

        Some(Self {
            child,
            stdin: Some(stdin),
            pcm_rx: rx,
        })
    }

    pub(super) fn decode_adts_packet(
        &mut self,
        es_data: &[u8],
        out_s16le: &mut Vec<u8>,
    ) -> Option<u32> {
        use std::io::Write;
        let stdin = self.stdin.as_mut()?;
        if stdin.write_all(es_data).is_err() || stdin.flush().is_err() {
            return None;
        }
        while let Ok(chunk) = self.pcm_rx.try_recv() {
            out_s16le.extend_from_slice(&chunk);
        }
        Some(48_000)
    }
}

impl Drop for FfmpegAudioPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
