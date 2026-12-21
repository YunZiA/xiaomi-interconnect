//! 原生解码器不可用时回退到 ffmpeg 子进程。

use super::{DecodedYuvFrame, VideoCodec};
use std::time::Duration;

pub struct FfmpegYuvPipeDecoder {
    codec: VideoCodec,
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: std::sync::mpsc::Receiver<DecodedYuvFrame>,
}

impl FfmpegYuvPipeDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let codec_fmt = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
        };
        let out_w = 540u32;
        let out_h = 1200u32;
        let size_arg = format!("{out_w}x{out_h}");

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-loglevel",
            "error",
            "-flags",
            "low_delay",
            "-err_recognition",
            "explode",
            "-fflags",
            "nobuffer+fastseek+flush_packets+discardcorrupt",
            "-probesize",
            "4096",
            "-analyzeduration",
            "0",
            "-threads",
            "1",
            "-f",
            codec_fmt,
            "-i",
            "pipe:0",
            "-an",
            "-fps_mode",
            "passthrough",
            "-s",
            &size_arg,
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take()?;

        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        std::thread::Builder::new()
            .name("mirror-ffmpeg-yuv-reader".into())
            .spawn(move || {
                let y_len = (out_w * out_h) as usize;
                let uv_len = ((out_w / 2) * (out_h / 2)) as usize;
                let total_len = y_len + uv_len * 2;
                let mut buf = vec![0u8; total_len];
                while stdout.read_exact(&mut buf).is_ok() {
                    let frame = DecodedYuvFrame {
                        width: out_w,
                        height: out_h,
                        y_plane: buf[0..y_len].to_vec(),
                        u_plane: buf[y_len..y_len + uv_len].to_vec(),
                        v_plane: buf[y_len + uv_len..total_len].to_vec(),
                    };
                    let _ = tx.try_send(frame);
                }
            })
            .ok()?;

        Some(Self {
            codec,
            child,
            stdin,
            rx,
        })
    }

    pub fn decode(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        use std::io::Write;
        const ZERO_PAD: [u8; 1024] = [0u8; 1024];
        let aud: &[u8] = match self.codec {
            VideoCodec::H264 => &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0],
            VideoCodec::Hevc => &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50],
        };
        if let Some(stdin) = self.stdin.as_mut() {
            if stdin.write_all(annex_b).is_err() {
                return false;
            }
            if !annex_b.ends_with(aud) && stdin.write_all(aud).is_err() {
                return false;
            }
            // 追加 1024B 零填充以立即冲刷 `libavformat/rawdec.c` 与裸流解析器，避免当前帧滞留到下一帧到达。
            if stdin.write_all(&ZERO_PAD).is_err() {
                return false;
            }
            let _ = stdin.flush();
        }
        while let Ok(frame) = self.rx.try_recv() {
            out.push(frame);
        }
        if out.is_empty() {
            if let Ok(frame) = self.rx.recv_timeout(Duration::from_millis(3)) {
                out.push(frame);
            }
        }
        true
    }
}

impl Drop for FfmpegYuvPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
