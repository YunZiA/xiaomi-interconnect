//! 妙享投屏低延迟音频解码与跨平台声卡播放管线。
//!
//! 负责消费 [`super::rtp_receiver::MpegTsDemuxer`] 分离出的 `DemuxedMediaFrame::Audio`
//!（标准 7 字节 ADTS 封装的 AAC-LC 音频帧，以及小米 `libmirror-jni.so` `0x83` 私有头或 WFD `0xA0` LPCM 帧），
//! 在独立后台线程中完成内存级解码并送入系统低延迟音频后端：
//! - **Linux**：优先通过 `dlopen` 动态加载 `libpulse-simple.so.0`（同时兼容 PipeWire `pipewire-pulse` 与 PulseAudio，
//!   目标缓冲约 `25ms`）及 `libavcodec.so`（`AV_CODEC_ID_AAC` 内存解码）；缺失时依次回退至 `pw-cat` / `aplay` 与 `ffmpeg`。
//! - **Windows**：优先通过 Media Foundation `IMFTransform`（`CLSID_CMSAACDecMFT`）完成内存级 AAC 解码，
//!   并通过系统内置 `winmm.dll`（`waveOutWrite` 环形缓冲）低延迟输出 S16LE 立体声。
//! - **macOS**：优先通过系统内置 `AudioToolbox`（`AudioConverter` 内存解码 AAC-LC + `AudioQueue` 环形缓冲）
//!   实现零外部依赖的低延迟解码与声卡输出；失败时依次回退至 `libavcodec` / `ffmpeg` 与子进程输出。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use tracing::{info, warn};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod avcodec;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use avcodec::LinuxAvCodecAudioDecoder;
#[cfg(target_os = "macos")]
mod coreaudio;
#[cfg(target_os = "macos")]
use coreaudio::{CoreAudioAacDecoder, CoreAudioOutputSink};
#[cfg(target_os = "windows")]
mod media_foundation;
#[cfg(target_os = "windows")]
use media_foundation::WindowsMfAudioDecoder;
mod ffmpeg;
use ffmpeg::FfmpegAudioPipeDecoder;
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
use pulse::PulseSimpleSink;
#[cfg(target_os = "windows")]
mod winmm;
#[cfg(target_os = "windows")]
use winmm::WinMmWaveOutSink;
#[cfg(not(target_os = "windows"))]
mod subprocess;
#[cfg(not(target_os = "windows"))]
use subprocess::SubprocessPcmSink;

use super::rtp_receiver::AudioCodec;

/// 音频队列最大积压包数（48kHz AAC 每帧 1024 采样 ≈ 21.3ms，8 帧约 170ms 上限）。
/// 超出后自动丢弃最旧帧并保留最近 2 帧，防止系统瞬时调度抖动后音画持续脱节。
const MAX_QUEUED_AUDIO_PACKETS: usize = 8;
const TRIM_TARGET_AUDIO_PACKETS: usize = 2;

/// 单帧 ADTS 头部解析出的音频采样参数与帧边界。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdtsFrameInfo {
    pub sample_rate: u32,
    pub channels: u8,
    pub profile_aot: u8,
    pub freq_index: u8,
    pub header_len: usize,
    pub frame_len: usize,
}

const ADTS_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// 解析缓冲区起始处的单个 ADTS 帧头。
pub fn parse_adts_header(buf: &[u8]) -> Option<AdtsFrameInfo> {
    if buf.len() < 7 {
        return None;
    }
    // 12-bit syncword = 0xFFF，且 layer 固定为 00
    if buf[0] != 0xFF || (buf[1] & 0xF6) != 0xF0 {
        return None;
    }
    let protection_absent = (buf[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    if buf.len() < header_len {
        return None;
    }
    let profile_aot = ((buf[2] >> 6) & 0x03) + 1;
    let freq_index = (buf[2] >> 2) & 0x0F;
    let sample_rate = *ADTS_SAMPLE_RATES.get(freq_index as usize)?;
    let chan_cfg = ((buf[2] & 0x01) << 2) | ((buf[3] >> 6) & 0x03);
    let channels = if chan_cfg == 0 { 2 } else { chan_cfg.min(2) };
    let frame_len = (((buf[3] & 0x03) as usize) << 11)
        | ((buf[4] as usize) << 3)
        | (((buf[5] >> 5) & 0x07) as usize);
    if frame_len < header_len || frame_len > buf.len() {
        return None;
    }
    Some(AdtsFrameInfo {
        sample_rate,
        channels,
        profile_aot,
        freq_index,
        header_len,
        frame_len,
    })
}

/// 将单个 PES 载荷中可能串联的多帧 ADTS AAC 拆分为逐帧切片。
pub fn split_adts_frames(es_data: &[u8]) -> Vec<(AdtsFrameInfo, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 7 <= es_data.len() {
        if let Some(info) = parse_adts_header(&es_data[pos..]) {
            out.push((info, &es_data[pos..pos + info.frame_len]));
            pos += info.frame_len;
        } else {
            pos += 1;
        }
    }
    out
}

/// 从 PES 音频载荷中解包 LPCM / 裸 PCM 数据并统一转换为立体声 `S16LE` 字节流。
///
/// 同时兼容三种封装格式：
/// 1. 小米 `libmirror-jni.so`（`stream_type = 0x83`）在 `dequeueAccessUnitPCMAudio` 中使用的多标志位私有头 + S16LE；
/// 2. 标准 Wi-Fi Display LPCM（`0xA0` 子流头 4 字节 + 大端 S16BE）；
/// 3. 无头裸双声道 S16LE。
pub fn extract_pcm_stereo_s16le(es_data: &[u8]) -> Option<(u32, Vec<u8>)> {
    if es_data.len() < 4 {
        return None;
    }

    // 1. 检测小米 `libmirror-jni.so` `0x83` 私有 PCM 头：
    //    `es_data[1]` 为标志位：bit0 (0x01) = 14B 格式块，bit1 (0x02) = 16B 分片长度/PTS 块，bit2 (0x04) = 变长元数据块。
    let xm_flags = es_data[1];
    if es_data[0] != 0xA0 && (xm_flags & 0x03) != 0 && (xm_flags & !0x07) == 0 {
        let mut cursor = 2usize;
        let mut sample_rate = 48_000u32;
        let mut channels = 2u8;
        let mut valid_xm = true;
        let mut declared_pcm_bytes: Option<usize> = None;

        if (xm_flags & 0x01) != 0 {
            if es_data.len() < cursor + 14 {
                valid_xm = false;
            } else {
                let ch = es_data[cursor + 4];
                let bits = es_data[cursor + 5];
                let rate = u32::from_be_bytes([
                    es_data[cursor + 6],
                    es_data[cursor + 7],
                    es_data[cursor + 8],
                    es_data[cursor + 9],
                ]);
                if (1..=2).contains(&ch)
                    && bits == 16
                    && matches!(rate, 44_100 | 48_000 | 32_000 | 16_000)
                {
                    channels = ch;
                    sample_rate = rate;
                    cursor += 14;
                } else {
                    valid_xm = false;
                }
            }
        }
        if valid_xm && (xm_flags & 0x02) != 0 {
            if es_data.len() < cursor + 16 {
                valid_xm = false;
            } else {
                let len = u32::from_be_bytes([
                    es_data[cursor + 2],
                    es_data[cursor + 3],
                    es_data[cursor + 4],
                    es_data[cursor + 5],
                ]) as usize;
                declared_pcm_bytes = Some(len);
                cursor += 16;
            }
        }
        if valid_xm && (xm_flags & 0x04) != 0 {
            if es_data.len() < cursor + 4 {
                valid_xm = false;
            } else {
                let meta_len = u32::from_be_bytes([
                    es_data[cursor],
                    es_data[cursor + 1],
                    es_data[cursor + 2],
                    es_data[cursor + 3],
                ]) as usize;
                cursor = cursor.saturating_add(4).saturating_add(meta_len);
                if cursor > es_data.len() {
                    valid_xm = false;
                }
            }
        }
        if valid_xm && cursor < es_data.len() {
            let avail = &es_data[cursor..];
            let pcm = match declared_pcm_bytes {
                Some(n) if n > 0 && n <= avail.len() => &avail[..n],
                _ => avail,
            };
            let aligned = &pcm[..pcm.len() & !1];
            if !aligned.is_empty() {
                return Some((sample_rate, ensure_stereo_s16le(aligned, channels)));
            }
        }
    }

    // 2. 检测标准 Wi-Fi Display LPCM 4 字节头（首字节 sub_stream_id = 0xA0，大端 S16BE 采样）
    if es_data[0] == 0xA0 && es_data.len() > 4 {
        let freq_bits = (es_data[3] >> 3) & 0x07;
        let sample_rate = match freq_bits {
            1 => 44_100,
            2 => 48_000,
            _ => 48_000,
        };
        let channels = ((es_data[3] & 0x07) + 1).min(2);
        let payload = &es_data[4..];
        let aligned = &payload[..payload.len() & !1];
        if !aligned.is_empty() {
            let mut s16le = Vec::with_capacity(aligned.len());
            for pair in aligned.chunks_exact(2) {
                // S16BE -> S16LE
                s16le.push(pair[1]);
                s16le.push(pair[0]);
            }
            return Some((sample_rate, ensure_stereo_s16le(&s16le, channels)));
        }
    }

    // 3. 回退按裸双声道 48kHz S16LE 处理
    let aligned = &es_data[..es_data.len() & !3];
    if aligned.is_empty() {
        None
    } else {
        Some((48_000, aligned.to_vec()))
    }
}

fn ensure_stereo_s16le(pcm_s16le: &[u8], channels: u8) -> Vec<u8> {
    if channels != 1 {
        let even_stereo = pcm_s16le.len() & !3;
        return pcm_s16le[..even_stereo].to_vec();
    }
    let mut stereo = Vec::with_capacity(pcm_s16le.len() * 2);
    for sample in pcm_s16le.chunks_exact(2) {
        stereo.extend_from_slice(sample);
        stereo.extend_from_slice(sample);
    }
    stereo
}

#[inline]
fn f32_to_i16_le(sample: f32) -> [u8; 2] {
    let scaled = (sample * 32767.0).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    scaled.to_le_bytes()
}

// ============================================================================
// 1. 跨平台低延迟 AAC 解码器
// ============================================================================

enum MirrorAacDecoder {
    #[cfg(target_os = "macos")]
    CoreAudioAac(CoreAudioAacDecoder),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    LinuxAvCodec(LinuxAvCodecAudioDecoder),
    #[cfg(target_os = "windows")]
    WindowsMf(WindowsMfAudioDecoder),
    FfmpegPipe(FfmpegAudioPipeDecoder),
}

impl MirrorAacDecoder {
    fn new() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            if let Some(dec) = CoreAudioAacDecoder::new() {
                info!("Using native macOS AudioToolbox CoreAudio AAC audio decoder");
                return Some(Self::CoreAudioAac(dec));
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if let Some(dec) = LinuxAvCodecAudioDecoder::new() {
                info!("Using in-memory libavcodec low-latency AAC audio decoder");
                return Some(Self::LinuxAvCodec(dec));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(dec) = WindowsMfAudioDecoder::new() {
                info!("Using native Windows Media Foundation MFT AAC audio decoder");
                return Some(Self::WindowsMf(dec));
            }
        }
        if let Some(pipe) = FfmpegAudioPipeDecoder::spawn() {
            info!("Using ffmpeg low-latency pipe AAC audio decoder");
            return Some(Self::FfmpegPipe(pipe));
        }
        warn!("No AAC audio decoder available (libavcodec / MediaFoundation / ffmpeg missing)");
        None
    }

    fn decode_adts_packet(&mut self, es_data: &[u8], out_s16le: &mut Vec<u8>) -> Option<u32> {
        match self {
            #[cfg(target_os = "macos")]
            Self::CoreAudioAac(d) => d.decode_adts_packet(es_data, out_s16le),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::LinuxAvCodec(d) => d.decode_adts_packet(es_data, out_s16le),
            #[cfg(target_os = "windows")]
            Self::WindowsMf(d) => d.decode_adts_packet(es_data, out_s16le),
            Self::FfmpegPipe(d) => d.decode_adts_packet(es_data, out_s16le),
        }
    }
}

// ----------------------------------------------------------------------------
// 2. 跨平台低延迟立体声 S16LE 声卡输出后端
// ============================================================================

enum PlatformAudioOutput {
    #[cfg(target_os = "linux")]
    PulseSimple(PulseSimpleSink),
    #[cfg(target_os = "macos")]
    CoreAudioQueue(CoreAudioOutputSink),
    #[cfg(target_os = "windows")]
    WinMm(WinMmWaveOutSink),
    #[cfg(not(target_os = "windows"))]
    Subprocess(SubprocessPcmSink),
}

impl PlatformAudioOutput {
    fn open(sample_rate: u32) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            if let Some(pa) = PulseSimpleSink::open(sample_rate) {
                info!(
                    sample_rate,
                    "Opened in-process PulseAudio/PipeWire low-latency mirror audio sink"
                );
                return Some(Self::PulseSimple(pa));
            }
            if let Some(sub) = SubprocessPcmSink::spawn_linux(sample_rate) {
                return Some(Self::Subprocess(sub));
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(aq) = CoreAudioOutputSink::open(sample_rate) {
                info!(
                    sample_rate,
                    "Opened native macOS CoreAudio AudioQueue low-latency mirror audio sink"
                );
                return Some(Self::CoreAudioQueue(aq));
            }
            if let Some(sub) = SubprocessPcmSink::spawn_ffplay_nodisp(sample_rate) {
                return Some(Self::Subprocess(sub));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(wo) = WinMmWaveOutSink::open(sample_rate) {
                info!(
                    sample_rate,
                    "Opened native WinMM waveOut low-latency mirror audio sink"
                );
                return Some(Self::WinMm(wo));
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            if let Some(sub) = SubprocessPcmSink::spawn_ffplay_nodisp(sample_rate) {
                return Some(Self::Subprocess(sub));
            }
        }
        warn!(
            sample_rate,
            "Failed to open any desktop audio playback output"
        );
        None
    }

    fn sample_rate(&self) -> u32 {
        match self {
            #[cfg(target_os = "linux")]
            Self::PulseSimple(s) => s.sample_rate,
            #[cfg(target_os = "macos")]
            Self::CoreAudioQueue(s) => s.sample_rate,
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.sample_rate,
            #[cfg(not(target_os = "windows"))]
            Self::Subprocess(s) => s.sample_rate,
        }
    }

    fn write_s16le_stereo(&mut self, pcm_s16le: &[u8]) -> bool {
        let aligned = &pcm_s16le[..pcm_s16le.len() & !3];
        if aligned.is_empty() {
            return true;
        }
        match self {
            #[cfg(target_os = "linux")]
            Self::PulseSimple(s) => s.write(aligned),
            #[cfg(target_os = "macos")]
            Self::CoreAudioQueue(s) => s.write(aligned),
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.write(aligned),
            #[cfg(not(target_os = "windows"))]
            Self::Subprocess(s) => s.write(aligned),
        }
    }

    fn flush_immediate(&mut self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::PulseSimple(s) => s.flush(),
            #[cfg(target_os = "macos")]
            Self::CoreAudioQueue(s) => s.flush_immediate(),
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.reset(),
            #[cfg(not(target_os = "windows"))]
            Self::Subprocess(_) => {}
        }
    }
}

// ----------------------------------------------------------------------------
// 3. 异步非阻塞投屏音频播放器 (`MirrorAudioPlayer`)
// ============================================================================

struct AudioQueueState {
    packets: VecDeque<(AudioCodec, Vec<u8>)>,
    flush_pending: bool,
    stopped: bool,
}

/// 绑定到单路投屏会话的后台低延迟音频解码与声卡输出句柄。
///
/// 通过有界队列与 RTSP/RTP 网络接收线程解耦，绝不因声卡缓冲阻塞视频接收；
/// 支持随时通过共享 `audio_enabled` 原子开关瞬时静音/恢复。
pub struct MirrorAudioPlayer {
    audio_enabled: Arc<AtomicBool>,
    queue: Arc<(Mutex<AudioQueueState>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MirrorAudioPlayer {
    /// 启动指定投屏源的音频解码播放线程（`#[cfg(test)]` 下若未启用窗口/声卡可传 `enable_output = false`）。
    pub fn spawn(
        source_ip: &str,
        enable_output: bool,
        audio_enabled: Arc<AtomicBool>,
        stop_flag: Arc<AtomicBool>,
    ) -> Option<Self> {
        if !enable_output {
            return None;
        }
        let queue = Arc::new((
            Mutex::new(AudioQueueState {
                packets: VecDeque::with_capacity(MAX_QUEUED_AUDIO_PACKETS + 2),
                flush_pending: false,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let q_worker = Arc::clone(&queue);
        let enabled_worker = Arc::clone(&audio_enabled);
        let ip_tag = source_ip.to_string();

        let thread = std::thread::Builder::new()
            .name(format!("mirror-audio-{ip_tag}"))
            .spawn(move || {
                run_audio_worker_loop(q_worker, enabled_worker, stop_flag);
            })
            .ok()?;

        Some(Self {
            audio_enabled,
            queue,
            thread: Some(thread),
        })
    }

    /// 入队一帧解复用后的投屏音频载荷（AAC ADTS 或 LPCM）。
    pub fn enqueue(&self, codec: AudioCodec, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if !self.audio_enabled.load(Ordering::Acquire) {
            let (lock, cvar) = &*self.queue;
            if let Ok(mut guard) = lock.lock() {
                if !guard.packets.is_empty() || !guard.flush_pending {
                    guard.packets.clear();
                    guard.flush_pending = true;
                    cvar.notify_one();
                }
            }
            return;
        }

        let (lock, cvar) = &*self.queue;
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        if guard.stopped {
            return;
        }
        if guard.packets.len() >= MAX_QUEUED_AUDIO_PACKETS {
            let drop_count = guard
                .packets
                .len()
                .saturating_sub(TRIM_TARGET_AUDIO_PACKETS);
            guard.packets.drain(..drop_count);
        }
        guard.packets.push_back((codec, data.to_vec()));
        cvar.notify_one();
    }
}

impl Drop for MirrorAudioPlayer {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.queue;
            if let Ok(mut guard) = lock.lock() {
                guard.packets.clear();
                guard.stopped = true;
                cvar.notify_all();
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_audio_worker_loop(
    queue: Arc<(Mutex<AudioQueueState>, Condvar)>,
    audio_enabled: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut aac_decoder: Option<MirrorAacDecoder> = None;
    let mut aac_init_attempted = false;
    let mut output: Option<PlatformAudioOutput> = None;
    let mut pcm_scratch = Vec::with_capacity(16 * 1024);

    let (lock, cvar) = &*queue;
    while !stop_flag.load(Ordering::Acquire) {
        let (pkt_opt, do_flush) = {
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            while guard.packets.is_empty() && !guard.flush_pending && !guard.stopped {
                let Ok((next_guard, _)) =
                    cvar.wait_timeout(guard, std::time::Duration::from_millis(100))
                else {
                    return;
                };
                guard = next_guard;
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
            }
            if guard.stopped {
                break;
            }
            let flush = std::mem::replace(&mut guard.flush_pending, false);
            let pkt = guard.packets.pop_front();
            (pkt, flush)
        };

        if do_flush {
            if let Some(sink) = output.as_mut() {
                sink.flush_immediate();
            }
        }

        let Some((codec, raw)) = pkt_opt else {
            continue;
        };

        if !audio_enabled.load(Ordering::Acquire) {
            if let Some(sink) = output.as_mut() {
                sink.flush_immediate();
            }
            continue;
        }

        pcm_scratch.clear();
        let sample_rate = match codec {
            AudioCodec::Aac => {
                if !aac_init_attempted {
                    aac_init_attempted = true;
                    aac_decoder = MirrorAacDecoder::new();
                }
                let Some(dec) = aac_decoder.as_mut() else {
                    continue;
                };
                match dec.decode_adts_packet(&raw, &mut pcm_scratch) {
                    Some(r) if !pcm_scratch.is_empty() => r,
                    _ => continue,
                }
            }
            AudioCodec::Pcm => match extract_pcm_stereo_s16le(&raw) {
                Some((r, stereo)) => {
                    pcm_scratch.extend_from_slice(&stereo);
                    r
                }
                None => continue,
            },
        };

        if output
            .as_ref()
            .is_none_or(|s| s.sample_rate() != sample_rate)
        {
            output = PlatformAudioOutput::open(sample_rate);
        }
        if let Some(sink) = output.as_mut() {
            if !sink.write_s16le_stereo(&pcm_scratch) {
                // 若声卡设备热插拔导致流失效，下次收到帧时自动重连默认输出设备
                output = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_dummy_adts_frame(freq_idx: u8, chan_cfg: u8, payload: &[u8]) -> Vec<u8> {
        let frame_len = 7 + payload.len();
        let mut out = Vec::with_capacity(frame_len);
        out.push(0xFF);
        out.push(0xF1); // MPEG-4, Layer 0, protection_absent = 1
        out.push((1 << 6) | ((freq_idx & 0x0F) << 2) | ((chan_cfg >> 2) & 0x01));
        out.push(((chan_cfg & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8));
        out.push(((frame_len >> 3) & 0xFF) as u8);
        out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
        out.push(0xFC);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn splits_concatenated_adts_frames_and_extracts_48khz_stereo() {
        let f1 = build_dummy_adts_frame(3, 2, &[0xDE, 0xAD, 0xBE, 0xEF]);
        let f2 = build_dummy_adts_frame(3, 2, &[0x11, 0x22]);
        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);

        let frames = split_adts_frames(&combined);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.sample_rate, 48_000);
        assert_eq!(frames[0].0.channels, 2);
        assert_eq!(frames[0].1, f1.as_slice());
        assert_eq!(frames[1].1, f2.as_slice());
    }

    #[test]
    fn unpacks_xiaomi_0x83_custom_lpcm_and_wfd_0xa0_be_lpcm() {
        // 1. 小米 `libmirror-jni.so` `0x83` 私有头（flags = 0x03：14B 格式块 + 16B 分片头 + S16LE 数据）
        let mut xm = vec![0x00, 0x03];
        let mut fmt_hdr = [0u8; 14];
        fmt_hdr[4] = 2; // 声道数 = 2
        fmt_hdr[5] = 16; // 位深 = 16
        fmt_hdr[6..10].copy_from_slice(&48_000u32.to_be_bytes());
        fmt_hdr[10..14].copy_from_slice(&1u32.to_be_bytes());
        xm.extend_from_slice(&fmt_hdr);
        let mut chunk_hdr = [0u8; 16];
        chunk_hdr[2..6].copy_from_slice(&4u32.to_be_bytes()); // 4 字节 S16LE
        xm.extend_from_slice(&chunk_hdr);
        xm.extend_from_slice(&[0x34, 0x12, 0x78, 0x56]); // S16LE 采样

        let (rate, pcm) = extract_pcm_stereo_s16le(&xm).expect("xiaomi lpcm");
        assert_eq!(rate, 48_000);
        assert_eq!(pcm, vec![0x34, 0x12, 0x78, 0x56]);

        // 2. 标准 WFD 0xA0 4 字节头 + 大端 S16BE 采样
        let wfd = [0xA0, 0x01, 0x00, (2 << 3) | 1, 0x12, 0x34, 0x56, 0x78];
        let (wfd_rate, wfd_pcm) = extract_pcm_stereo_s16le(&wfd).expect("wfd lpcm");
        assert_eq!(wfd_rate, 48_000);
        assert_eq!(wfd_pcm, vec![0x34, 0x12, 0x78, 0x56]);
    }
}
