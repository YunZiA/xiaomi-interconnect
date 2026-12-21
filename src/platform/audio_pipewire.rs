//! PipeWire 低延迟虚拟音频汇节点与软件混音管线。
//!
//! 负责 48kHz / 16-bit 立体声 PCM 音频流写入、软件音量缩放与静音控制。

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::warn;

/// 分布式播放使用的音频采样格式。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    PcmS16Le,
    PcmF32Le,
    Aac,
}

/// PipeWire 虚拟音频汇节点的流参数配置。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct AudioStreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: AudioFormat,
    pub node_name: String,
}

#[cfg(target_os = "linux")]
impl Default for AudioStreamConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            channels: 2,
            format: AudioFormat::PcmS16Le,
            node_name: "Xiaomi Interconnect Audio Sink".to_string(),
        }
    }
}

/// Linux PipeWire 虚拟音频节点管理器。
pub struct PipeWireAudioSink {
    is_active: Arc<AtomicBool>,
    volume: Arc<std::sync::RwLock<f32>>,
    is_muted: Arc<AtomicBool>,
    player: std::sync::Mutex<Option<std::process::Child>>,
}

impl PipeWireAudioSink {


    /// 将手机端输入的 PCM 音频块送入播放管线；写入前在 S16LE 域应用软件音量缩放。
    pub fn push_audio_samples(&self, pcm_data: &[u8]) -> Result<usize> {
        if !self.is_active.load(Ordering::Acquire) || self.is_muted.load(Ordering::Acquire) {
            return Ok(0);
        }
        let volume = *self.volume.read().unwrap();
        let mut guard = self.player.lock().unwrap();
        let Some(child) = guard.as_mut() else {
            return Ok(0);
        };
        let Some(stdin) = child.stdin.as_mut() else {
            return Ok(0);
        };
        use std::io::Write;
        let scaled: Vec<u8> = if (volume - 1.0).abs() < f32::EPSILON {
            pcm_data.to_vec()
        } else {
            pcm_data
                .chunks_exact(2)
                .flat_map(|pair| {
                    let sample = i16::from_le_bytes([pair[0], pair[1]]);
                    let v = (sample as f32 * volume).clamp(i16::MIN as f32, i16::MAX as f32);
                    (v as i16).to_le_bytes()
                })
                .collect()
        };
        match stdin.write_all(&scaled) {
            Ok(()) => {
                let _ = stdin.flush();
                Ok(scaled.len())
            }
            Err(err) => {
                warn!(?err, "PCM playback write failed; dropping audio");
                Ok(0)
            }
        }
    }

}
