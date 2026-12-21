//! PipeWire low-latency virtual audio sink node and mixer pipeline.
//!
//! Provides:
//! - Virtual audio sink creation via PipeWire native/PulseAudio compatibility layer.
//! - PCM 48kHz / 16-bit stereo stream ingestion.
//! - Software volume control and channel muting.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Audio sample format for distributed playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    PcmS16Le,
    PcmF32Le,
    Aac,
}

/// Parameters for the PipeWire virtual audio sink node.
#[derive(Debug, Clone)]
pub struct AudioStreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: AudioFormat,
    pub node_name: String,
}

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

/// Linux PipeWire virtual audio node manager.
pub struct PipeWireAudioSink {
    #[allow(dead_code)]
    config: AudioStreamConfig,
    is_active: Arc<AtomicBool>,
    volume: Arc<std::sync::RwLock<f32>>,
    is_muted: Arc<AtomicBool>,
    player: std::sync::Mutex<Option<std::process::Child>>,
}

impl PipeWireAudioSink {
    /// Check if PipeWire daemon or PulseAudio emulation socket is active.
    pub fn is_pipewire_available() -> bool {
        // Standard user runtime PipeWire socket
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let pw_sock = std::path::Path::new(&runtime_dir).join("pipewire-0");
            let pulse_sock = std::path::Path::new(&runtime_dir)
                .join("pulse")
                .join("native");
            if pw_sock.exists() || pulse_sock.exists() {
                return true;
            }
        }
        false
    }

    /// Create and initialize virtual audio sink.
    pub fn create(config: AudioStreamConfig) -> Result<Self> {
        let child = Self::spawn_player(&config);
        match &child {
            Some(_) => info!(
                node = %config.node_name,
                rate = config.sample_rate,
                channels = config.channels,
                "Started PipeWire/Pulse/ALSA PCM playback pipeline"
            ),
            None => warn!(
                "No PCM player found (tried pw-cat, paplay, aplay); audio will be dropped"
            ),
        }

        Ok(Self {
            config,
            is_active: Arc::new(AtomicBool::new(true)),
            volume: Arc::new(std::sync::RwLock::new(1.0)),
            is_muted: Arc::new(AtomicBool::new(false)),
            player: std::sync::Mutex::new(child),
        })
    }

    /// Spawn the first available PCM playback helper: pw-cat, paplay, or aplay.
    /// Each accepts raw S16LE PCM on stdin at the configured rate/channels.
    fn spawn_player(config: &AudioStreamConfig) -> Option<std::process::Child> {
        use std::process::{Command, Stdio};
        let candidates: Vec<(&str, Vec<String>)> = vec![
            (
                "pw-cat",
                vec![
                    "--playback".into(),
                    "--rate".into(), config.sample_rate.to_string(),
                    "--channels".into(), config.channels.to_string(),
                    "--format".into(), "s16".into(),
                    "-".into(),
                ],
            ),
            (
                "paplay",
                vec![
                    "--raw".into(),
                    "--format=s16le".into(),
                    format!("--rate={}", config.sample_rate),
                    format!("--channels={}", config.channels),
                ],
            ),
            (
                "aplay",
                vec![
                    "-f".into(), "S16_LE".into(),
                    "-r".into(), config.sample_rate.to_string(),
                    "-c".into(), config.channels.to_string(),
                    "-".into(),
                ],
            ),
        ];
        for (bin, args) in candidates {
            match Command::new(bin)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    debug!(bin, "spawned PCM playback helper");
                    return Some(child);
                }
                Err(_) => continue,
            }
        }
        None
    }

    /// Feed audio PCM chunk from phone to the playback pipeline.
    /// Applies volume scaling in the S16LE domain before writing.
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

    /// Adjust playback volume [0.0, 1.0].
    pub fn set_volume(&self, vol: f32) {
        let clamped = vol.clamp(0.0, 1.0);
        *self.volume.write().unwrap() = clamped;
        info!(volume = clamped, "Updated PipeWire sink volume");
    }

    /// Mute or unmute playback.
    pub fn set_mute(&self, muted: bool) {
        self.is_muted.store(muted, Ordering::Release);
        info!(muted, "Toggled PipeWire sink mute state");
    }
}
