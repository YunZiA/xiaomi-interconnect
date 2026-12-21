//! 妙享投屏低延迟音频解码与跨平台声卡播放管线。
//!
//! 负责消费 [`super::rtp_receiver::MpegTsDemuxer`] 分离出的 `DemuxedMediaFrame::Audio`
//!（标准 7 字节 ADTS 封装的 AAC-LC 音频帧，以及小米 `libmirror-jni.so` `0x83` 私有头或 WFD `0xA0` LPCM 帧），
//! 在独立后台线程中完成内存级解码并送入系统低延迟音频后端：
//! - **Linux**：优先通过 `dlopen` 动态加载 `libpulse-simple.so.0`（同时兼容 PipeWire `pipewire-pulse` 与 PulseAudio，
//!   目标缓冲约 `25ms`）及 `libavcodec.so`（`AV_CODEC_ID_AAC` 内存解码）；缺失时依次回退至 `pw-cat` / `aplay` 与 `ffmpeg`。
//! - **Windows**：优先通过 Media Foundation `IMFTransform`（`CLSID_CMSAACDecMFT`）完成内存级 AAC 解码，
//!   并通过系统内置 `winmm.dll`（`waveOutWrite` 环形缓冲）低延迟输出 S16LE 立体声。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use tracing::{debug, info, warn};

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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    LinuxAvCodec(LinuxAvCodecAudioDecoder),
    #[cfg(target_os = "windows")]
    WindowsMf(WindowsMfAudioDecoder),
    FfmpegPipe(FfmpegAudioPipeDecoder),
}

impl MirrorAacDecoder {
    fn new() -> Option<Self> {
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::LinuxAvCodec(d) => d.decode_adts_packet(es_data, out_s16le),
            #[cfg(target_os = "windows")]
            Self::WindowsMf(d) => d.decode_adts_packet(es_data, out_s16le),
            Self::FfmpegPipe(d) => d.decode_adts_packet(es_data, out_s16le),
        }
    }
}

// ----------------------------------------------------------------------------
// 1A. Linux / macOS 动态 `libavcodec.so` 内存级 AAC 解码器
// ----------------------------------------------------------------------------

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
struct AvFrameAudioPrefix {
    data: [*mut u8; 8],
    linesize: [libc::c_int; 8],
    extended_data: *mut *mut u8,
    width: libc::c_int,
    height: libc::c_int,
    nb_samples: libc::c_int,
    format: libc::c_int,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
struct AvPacketAudioPrefix {
    buf: *mut libc::c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: libc::c_int,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct LinuxAvCodecAudioDecoder {
    _avcodec_lib: *mut libc::c_void,
    _avutil_lib: *mut libc::c_void,
    ctx: *mut libc::c_void,
    pkt: *mut libc::c_void,
    frame: *mut libc::c_void,
    padded_buf: Vec<u8>,
    avcodec_send_packet:
        unsafe extern "C" fn(*mut libc::c_void, *const libc::c_void) -> libc::c_int,
    avcodec_receive_frame:
        unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int,
    avcodec_flush_buffers: Option<unsafe extern "C" fn(*mut libc::c_void)>,
    avcodec_free_context: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_packet_free: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_frame_free: unsafe extern "C" fn(*mut *mut libc::c_void),
    av_frame_unref: unsafe extern "C" fn(*mut libc::c_void),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe impl Send for LinuxAvCodecAudioDecoder {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LinuxAvCodecAudioDecoder {
    fn new() -> Option<Self> {
        unsafe {
            let avutil_candidates = [
                b"libavutil.so.60\0".as_slice(),
                b"libavutil.so.59\0".as_slice(),
                b"libavutil.so.58\0".as_slice(),
                b"libavutil.so.57\0".as_slice(),
                b"libavutil.so.56\0".as_slice(),
                b"libavutil.so\0".as_slice(),
                b"/opt/homebrew/lib/libavutil.dylib\0".as_slice(),
                b"/usr/local/lib/libavutil.dylib\0".as_slice(),
                b"libavutil.dylib\0".as_slice(),
            ];
            let avcodec_candidates = [
                b"libavcodec.so.62\0".as_slice(),
                b"libavcodec.so.61\0".as_slice(),
                b"libavcodec.so.60\0".as_slice(),
                b"libavcodec.so.59\0".as_slice(),
                b"libavcodec.so.58\0".as_slice(),
                b"libavcodec.so\0".as_slice(),
                b"/opt/homebrew/lib/libavcodec.dylib\0".as_slice(),
                b"/usr/local/lib/libavcodec.dylib\0".as_slice(),
                b"libavcodec.dylib\0".as_slice(),
            ];

            let mut avutil_lib = std::ptr::null_mut();
            for cand in avutil_candidates {
                let h = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY | libc::RTLD_GLOBAL);
                if !h.is_null() {
                    avutil_lib = h;
                    break;
                }
            }
            if avutil_lib.is_null() {
                return None;
            }

            let mut avcodec_lib = std::ptr::null_mut();
            for cand in avcodec_candidates {
                let h = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY);
                if !h.is_null() {
                    avcodec_lib = h;
                    break;
                }
            }
            if avcodec_lib.is_null() {
                return None;
            }

            type FindDecoderFn = unsafe extern "C" fn(libc::c_int) -> *const libc::c_void;
            type AllocContext3Fn = unsafe extern "C" fn(*const libc::c_void) -> *mut libc::c_void;
            type Open2Fn = unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_void,
                *mut *mut libc::c_void,
            ) -> libc::c_int;
            type SendPacketFn =
                unsafe extern "C" fn(*mut libc::c_void, *const libc::c_void) -> libc::c_int;
            type ReceiveFrameFn =
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void) -> libc::c_int;
            type FlushBuffersFn = unsafe extern "C" fn(*mut libc::c_void);
            type FreeContextFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type PacketAllocFn = unsafe extern "C" fn() -> *mut libc::c_void;
            type PacketFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type FrameAllocFn = unsafe extern "C" fn() -> *mut libc::c_void;
            type FrameFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);
            type FrameUnrefFn = unsafe extern "C" fn(*mut libc::c_void);

            let find_sym = libc::dlsym(avcodec_lib, b"avcodec_find_decoder\0".as_ptr() as _);
            let alloc_sym = libc::dlsym(avcodec_lib, b"avcodec_alloc_context3\0".as_ptr() as _);
            let open_sym = libc::dlsym(avcodec_lib, b"avcodec_open2\0".as_ptr() as _);
            let send_sym = libc::dlsym(avcodec_lib, b"avcodec_send_packet\0".as_ptr() as _);
            let recv_sym = libc::dlsym(avcodec_lib, b"avcodec_receive_frame\0".as_ptr() as _);
            let flush_sym = libc::dlsym(avcodec_lib, b"avcodec_flush_buffers\0".as_ptr() as _);
            let free_ctx_sym = libc::dlsym(avcodec_lib, b"avcodec_free_context\0".as_ptr() as _);
            let pkt_alloc_sym = libc::dlsym(avcodec_lib, b"av_packet_alloc\0".as_ptr() as _);
            let pkt_free_sym = libc::dlsym(avcodec_lib, b"av_packet_free\0".as_ptr() as _);
            let frm_alloc_sym = libc::dlsym(avutil_lib, b"av_frame_alloc\0".as_ptr() as _);
            let frm_free_sym = libc::dlsym(avutil_lib, b"av_frame_free\0".as_ptr() as _);
            let frm_unref_sym = libc::dlsym(avutil_lib, b"av_frame_unref\0".as_ptr() as _);

            if find_sym.is_null()
                || alloc_sym.is_null()
                || open_sym.is_null()
                || send_sym.is_null()
                || recv_sym.is_null()
                || free_ctx_sym.is_null()
                || pkt_alloc_sym.is_null()
                || pkt_free_sym.is_null()
                || frm_alloc_sym.is_null()
                || frm_free_sym.is_null()
                || frm_unref_sym.is_null()
            {
                return None;
            }

            let find_decoder: FindDecoderFn = std::mem::transmute(find_sym);
            let alloc_context3: AllocContext3Fn = std::mem::transmute(alloc_sym);
            let open2: Open2Fn = std::mem::transmute(open_sym);
            let avcodec_send_packet: SendPacketFn = std::mem::transmute(send_sym);
            let avcodec_receive_frame: ReceiveFrameFn = std::mem::transmute(recv_sym);
            let avcodec_flush_buffers: Option<FlushBuffersFn> = if flush_sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(flush_sym))
            };
            let avcodec_free_context: FreeContextFn = std::mem::transmute(free_ctx_sym);
            let packet_alloc: PacketAllocFn = std::mem::transmute(pkt_alloc_sym);
            let av_packet_free: PacketFreeFn = std::mem::transmute(pkt_free_sym);
            let frame_alloc: FrameAllocFn = std::mem::transmute(frm_alloc_sym);
            let av_frame_free: FrameFreeFn = std::mem::transmute(frm_free_sym);
            let av_frame_unref: FrameUnrefFn = std::mem::transmute(frm_unref_sym);

            // AV_CODEC_ID_AAC = 0x15002 (86018)
            const AV_CODEC_ID_AAC: libc::c_int = 0x15002;
            let av_codec = find_decoder(AV_CODEC_ID_AAC);
            if av_codec.is_null() {
                return None;
            }
            let ctx = alloc_context3(av_codec);
            if ctx.is_null() {
                return None;
            }
            let mut opts: *mut libc::c_void = std::ptr::null_mut();
            if open2(ctx, av_codec, &mut opts) < 0 {
                let mut c = ctx;
                avcodec_free_context(&mut c);
                return None;
            }
            let pkt = packet_alloc();
            let frame = frame_alloc();
            if pkt.is_null() || frame.is_null() {
                if !pkt.is_null() {
                    let mut p = pkt;
                    av_packet_free(&mut p);
                }
                if !frame.is_null() {
                    let mut f = frame;
                    av_frame_free(&mut f);
                }
                let mut c = ctx;
                avcodec_free_context(&mut c);
                return None;
            }

            Some(Self {
                _avcodec_lib: avcodec_lib,
                _avutil_lib: avutil_lib,
                ctx,
                pkt,
                frame,
                padded_buf: Vec::with_capacity(8192),
                avcodec_send_packet,
                avcodec_receive_frame,
                avcodec_flush_buffers,
                avcodec_free_context,
                av_packet_free,
                av_frame_free,
                av_frame_unref,
            })
        }
    }

    fn decode_adts_packet(&mut self, es_data: &[u8], out_s16le: &mut Vec<u8>) -> Option<u32> {
        let frames = split_adts_frames(es_data);
        if frames.is_empty() {
            return None;
        }
        let mut detected_rate = None;
        for (info, adts_frame) in frames {
            detected_rate = Some(info.sample_rate);
            self.padded_buf.clear();
            self.padded_buf.reserve(adts_frame.len() + 64);
            self.padded_buf.extend_from_slice(adts_frame);
            self.padded_buf.resize(adts_frame.len() + 64, 0);

            unsafe {
                let pkt_prefix = &mut *(self.pkt as *mut AvPacketAudioPrefix);
                pkt_prefix.data = self.padded_buf.as_mut_ptr();
                pkt_prefix.size = adts_frame.len() as libc::c_int;

                let send_rc = (self.avcodec_send_packet)(self.ctx, self.pkt);
                pkt_prefix.data = std::ptr::null_mut();
                pkt_prefix.size = 0;

                if send_rc < 0 {
                    debug!(send_rc, "avcodec_send_packet rejected ADTS AAC frame");
                    if let Some(flush) = self.avcodec_flush_buffers {
                        flush(self.ctx);
                    }
                    continue;
                }

                while (self.avcodec_receive_frame)(self.ctx, self.frame) == 0 {
                    let f = &*(self.frame as *const AvFrameAudioPrefix);
                    convert_avframe_audio_to_stereo_s16le(f, info.channels, out_s16le);
                    (self.av_frame_unref)(self.frame);
                }
            }
        }
        detected_rate
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe fn convert_avframe_audio_to_stereo_s16le(
    f: &AvFrameAudioPrefix,
    adts_channels: u8,
    out: &mut Vec<u8>,
) {
    let n = f.nb_samples.max(0) as usize;
    if n == 0 || f.data[0].is_null() {
        return;
    }
    out.reserve(n * 4);
    // AVSampleFormat: S16 = 1, FLT = 3, S16P = 6, FLTP = 8
    match f.format {
        8 => {
            // AV_SAMPLE_FMT_FLTP（FFmpeg 原生 AAC 解码器默认输出格式）
            let ch0 = std::slice::from_raw_parts(f.data[0] as *const f32, n);
            let ch1 = if adts_channels >= 2 && !f.data[1].is_null() {
                std::slice::from_raw_parts(f.data[1] as *const f32, n)
            } else {
                ch0
            };
            for i in 0..n {
                out.extend_from_slice(&f32_to_i16_le(ch0[i]));
                out.extend_from_slice(&f32_to_i16_le(ch1[i]));
            }
        }
        6 => {
            // AV_SAMPLE_FMT_S16P
            let ch0 = std::slice::from_raw_parts(f.data[0] as *const i16, n);
            let ch1 = if adts_channels >= 2 && !f.data[1].is_null() {
                std::slice::from_raw_parts(f.data[1] as *const i16, n)
            } else {
                ch0
            };
            for i in 0..n {
                out.extend_from_slice(&ch0[i].to_le_bytes());
                out.extend_from_slice(&ch1[i].to_le_bytes());
            }
        }
        3 => {
            // AV_SAMPLE_FMT_FLT（交织 f32）
            let ch = usize::from(adts_channels.max(1));
            let slice = std::slice::from_raw_parts(f.data[0] as *const f32, n * ch);
            for frame in slice.chunks_exact(ch) {
                let l = frame[0];
                let r = if ch >= 2 { frame[1] } else { l };
                out.extend_from_slice(&f32_to_i16_le(l));
                out.extend_from_slice(&f32_to_i16_le(r));
            }
        }
        1 => {
            // AV_SAMPLE_FMT_S16（交织 i16）
            let ch = usize::from(adts_channels.max(1));
            let bytes = std::slice::from_raw_parts(f.data[0], n * ch * 2);
            if ch == 2 {
                out.extend_from_slice(bytes);
            } else {
                for frame in bytes.chunks_exact(ch * 2) {
                    out.extend_from_slice(&frame[0..2]);
                    out.extend_from_slice(&frame[0..2]);
                }
            }
        }
        other => {
            debug!(sample_fmt = other, "Unsupported AVFrame audio sample format");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxAvCodecAudioDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                (self.av_frame_free)(&mut self.frame);
            }
            if !self.pkt.is_null() {
                (self.av_packet_free)(&mut self.pkt);
            }
            if !self.ctx.is_null() {
                (self.avcodec_free_context)(&mut self.ctx);
            }
        }
    }
}

// ----------------------------------------------------------------------------
// 1B. Windows Media Foundation (`CLSID_CMSAACDecMFT`) 内存级 AAC 解码器
// ----------------------------------------------------------------------------

#[cfg(target_os = "windows")]
struct WindowsMfAudioDecoder {
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    configured_rate: u32,
    configured_channels: u8,
    output_is_float: bool,
    output_channels: u8,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WindowsMfAudioDecoder {}

#[cfg(target_os = "windows")]
impl WindowsMfAudioDecoder {
    fn new() -> Option<Self> {
        use windows::core::GUID;
        use windows::Win32::Media::MediaFoundation::{IMFTransform, MFStartup, MF_VERSION};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if MFStartup(MF_VERSION, 0).is_err() {
                return None;
            }
            // Microsoft AAC Audio Decoder MFT: {32D186A7-218F-4C75-8876-DD77273A8999}
            let clsid_aac_dec = GUID::from_u128(0x32d186a7_218f_4c75_8876_dd77273a8999);
            let mft: IMFTransform =
                CoCreateInstance(&clsid_aac_dec, None, CLSCTX_INPROC_SERVER).ok()?;
            Some(Self {
                mft,
                configured_rate: 0,
                configured_channels: 0,
                output_is_float: false,
                output_channels: 2,
            })
        }
    }

    fn ensure_configured(&mut self, info: AdtsFrameInfo) -> bool {
        if self.configured_rate == info.sample_rate && self.configured_channels == info.channels {
            return true;
        }
        use windows::Win32::Media::MediaFoundation::{
            MFAudioFormat_AAC, MFAudioFormat_Float, MFAudioFormat_PCM, MFCreateMediaType,
            MFMediaType_Audio, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MF_MT_AAC_PAYLOAD_TYPE,
            MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
        };

        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let Ok(in_type) = MFCreateMediaType() else {
                return false;
            };
            let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC);
            // 1 = Audio Data Transport Stream (ADTS)
            let _ = in_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1);
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, info.sample_rate);
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(info.channels));

            // 构造 HEAACWAVEINFO 尾部所需的 12 字节头 + 2 字节 AudioSpecificConfig
            let asc0 = (info.profile_aot << 3) | ((info.freq_index >> 1) & 0x07);
            let asc1 = ((info.freq_index & 0x01) << 7) | ((info.channels & 0x0F) << 3);
            let mut user_data = [0u8; 14];
            user_data[0] = 1; // wPayloadType = 1 (ADTS)
            user_data[12] = asc0;
            user_data[13] = asc1;
            let _ = in_type.SetBlob(&MF_MT_USER_DATA, &user_data);

            if self.mft.SetInputType(0, &in_type, 0).is_err() {
                return false;
            }

            let mut chosen_out = None;
            let mut is_float = false;
            let mut out_ch = info.channels.max(1);
            for idx in 0..32 {
                let Ok(candidate) = self.mft.GetOutputAvailableType(0, idx) else {
                    break;
                };
                if let Ok(sub) = candidate.GetGUID(&MF_MT_SUBTYPE) {
                    let ch = candidate
                        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                        .unwrap_or(u32::from(info.channels)) as u8;
                    let bits = candidate.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(16);
                    if sub == MFAudioFormat_PCM && bits == 16 {
                        chosen_out = Some(candidate);
                        is_float = false;
                        out_ch = ch.max(1);
                        break;
                    } else if sub == MFAudioFormat_Float && bits == 32 && chosen_out.is_none() {
                        chosen_out = Some(candidate);
                        is_float = true;
                        out_ch = ch.max(1);
                    }
                }
            }
            let Some(out_type) = chosen_out else {
                return false;
            };
            if self.mft.SetOutputType(0, &out_type, 0).is_err() {
                return false;
            }
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            self.configured_rate = info.sample_rate;
            self.configured_channels = info.channels;
            self.output_is_float = is_float;
            self.output_channels = out_ch;
            true
        }
    }

    fn decode_adts_packet(&mut self, es_data: &[u8], out_s16le: &mut Vec<u8>) -> Option<u32> {
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            MFCreateMemoryBuffer, MFCreateSample, MFT_OUTPUT_DATA_BUFFER,
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        };

        let frames = split_adts_frames(es_data);
        if frames.is_empty() {
            return None;
        }
        let mut rate = None;
        for (info, adts_frame) in frames {
            if !self.ensure_configured(info) {
                continue;
            }
            rate = Some(info.sample_rate);
            unsafe {
                let Ok(in_buf) = MFCreateMemoryBuffer(adts_frame.len() as u32) else {
                    continue;
                };
                let mut ptr = std::ptr::null_mut();
                if in_buf.Lock(&mut ptr, None, None).is_ok() && !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(adts_frame.as_ptr(), ptr, adts_frame.len());
                    let _ = in_buf.Unlock();
                    let _ = in_buf.SetCurrentLength(adts_frame.len() as u32);
                }
                let Ok(in_sample) = MFCreateSample() else {
                    continue;
                };
                let _ = in_sample.AddBuffer(&in_buf);
                if self.mft.ProcessInput(0, &in_sample, 0).is_err() {
                    continue;
                }

                loop {
                    let stream_info = self.mft.GetOutputStreamInfo(0).unwrap_or_default();
                    let mft_allocates =
                        (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                    let alloc_sample = if mft_allocates {
                        None
                    } else {
                        let cap = stream_info.cbSize.max(16 * 1024);
                        let Ok(s) = MFCreateSample() else { break };
                        let Ok(b) = MFCreateMemoryBuffer(cap) else {
                            break;
                        };
                        let _ = s.AddBuffer(&b);
                        Some(s)
                    };

                    let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: ManuallyDrop::new(alloc_sample),
                        dwStatus: 0,
                        pEvents: ManuallyDrop::new(None),
                    };
                    let mut status = 0u32;
                    let hr = self
                        .mft
                        .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
                    let sample_opt = ManuallyDrop::into_inner(out_buf.pSample);
                    let _ = ManuallyDrop::into_inner(out_buf.pEvents);
                    if hr.is_err() {
                        break;
                    }
                    if let Some(sample) = sample_opt {
                        if let Ok(contig) = sample.ConvertToContiguousBuffer() {
                            let mut p = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            if contig.Lock(&mut p, None, Some(&mut cur_len)).is_ok()
                                && !p.is_null()
                                && cur_len > 0
                            {
                                let raw = std::slice::from_raw_parts(p, cur_len as usize);
                                let ch = usize::from(self.output_channels.max(1));
                                if self.output_is_float {
                                    let floats = std::slice::from_raw_parts(
                                        raw.as_ptr() as *const f32,
                                        raw.len() / 4,
                                    );
                                    for f_frame in floats.chunks_exact(ch) {
                                        let l = f_frame[0];
                                        let r = if ch >= 2 { f_frame[1] } else { l };
                                        out_s16le.extend_from_slice(&f32_to_i16_le(l));
                                        out_s16le.extend_from_slice(&f32_to_i16_le(r));
                                    }
                                } else if ch == 2 {
                                    out_s16le.extend_from_slice(&raw[..raw.len() & !3]);
                                } else {
                                    for s_frame in raw.chunks_exact(ch * 2) {
                                        out_s16le.extend_from_slice(&s_frame[0..2]);
                                        out_s16le.extend_from_slice(&s_frame[0..2]);
                                    }
                                }
                                let _ = contig.Unlock();
                            }
                        }
                    }
                }
            }
        }
        rate
    }
}

// ----------------------------------------------------------------------------
// 1C. 跨平台 `ffmpeg` 子进程低延迟 AAC 回退解码器
// ----------------------------------------------------------------------------

struct FfmpegAudioPipeDecoder {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    pcm_rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl FfmpegAudioPipeDecoder {
    fn spawn() -> Option<Self> {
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
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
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

    fn decode_adts_packet(&mut self, es_data: &[u8], out_s16le: &mut Vec<u8>) -> Option<u32> {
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

// ============================================================================
// 2. 跨平台低延迟立体声 S16LE 声卡输出后端
// ============================================================================

enum PlatformAudioOutput {
    #[cfg(target_os = "linux")]
    PulseSimple(PulseSimpleSink),
    #[cfg(target_os = "windows")]
    WinMm(WinMmWaveOutSink),
    Subprocess(SubprocessPcmSink),
}

impl PlatformAudioOutput {
    fn open(sample_rate: u32) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            if let Some(pa) = PulseSimpleSink::open(sample_rate) {
                info!(sample_rate, "Opened in-process PulseAudio/PipeWire low-latency mirror audio sink");
                return Some(Self::PulseSimple(pa));
            }
            if let Some(sub) = SubprocessPcmSink::spawn_linux(sample_rate) {
                return Some(Self::Subprocess(sub));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(wo) = WinMmWaveOutSink::open(sample_rate) {
                info!(sample_rate, "Opened native WinMM waveOut low-latency mirror audio sink");
                return Some(Self::WinMm(wo));
            }
            let _ = SubprocessPcmSink::is_unused_placeholder;
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            if let Some(sub) = SubprocessPcmSink::spawn_ffplay_nodisp(sample_rate) {
                return Some(Self::Subprocess(sub));
            }
        }
        warn!(sample_rate, "Failed to open any desktop audio playback output");
        None
    }

    fn sample_rate(&self) -> u32 {
        match self {
            #[cfg(target_os = "linux")]
            Self::PulseSimple(s) => s.sample_rate,
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.sample_rate,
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
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.write(aligned),
            Self::Subprocess(s) => s.write(aligned),
        }
    }

    fn flush_immediate(&mut self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::PulseSimple(s) => s.flush(),
            #[cfg(target_os = "windows")]
            Self::WinMm(s) => s.reset(),
            Self::Subprocess(_) => {}
        }
    }
}

// ----------------------------------------------------------------------------
// 2A. Linux `libpulse-simple.so.0`（PipeWire `pipewire-pulse` / PulseAudio）低延迟输出
// ----------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[repr(C)]
struct PaSampleSpec {
    format: libc::c_int,
    rate: u32,
    channels: u8,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

#[cfg(target_os = "linux")]
struct PulseSimpleSink {
    _lib: *mut libc::c_void,
    handle: *mut libc::c_void,
    sample_rate: u32,
    pa_simple_write: unsafe extern "C" fn(
        *mut libc::c_void,
        *const libc::c_void,
        usize,
        *mut libc::c_int,
    ) -> libc::c_int,
    pa_simple_flush: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_int) -> libc::c_int>,
    pa_simple_free: unsafe extern "C" fn(*mut libc::c_void),
}

#[cfg(target_os = "linux")]
unsafe impl Send for PulseSimpleSink {}

#[cfg(target_os = "linux")]
impl PulseSimpleSink {
    fn open(sample_rate: u32) -> Option<Self> {
        unsafe {
            let candidates = [
                b"libpulse-simple.so.0\0".as_slice(),
                b"libpulse-simple.so\0".as_slice(),
            ];
            let mut lib = std::ptr::null_mut();
            for cand in candidates {
                let h = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY);
                if !h.is_null() {
                    lib = h;
                    break;
                }
            }
            if lib.is_null() {
                return None;
            }

            type PaSimpleNewFn = unsafe extern "C" fn(
                *const libc::c_char,
                *const libc::c_char,
                libc::c_int,
                *const libc::c_char,
                *const libc::c_char,
                *const PaSampleSpec,
                *const libc::c_void,
                *const PaBufferAttr,
                *mut libc::c_int,
            ) -> *mut libc::c_void;
            type PaSimpleWriteFn = unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_void,
                usize,
                *mut libc::c_int,
            ) -> libc::c_int;
            type PaSimpleFlushFn =
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_int) -> libc::c_int;
            type PaSimpleFreeFn = unsafe extern "C" fn(*mut libc::c_void);

            let new_sym = libc::dlsym(lib, b"pa_simple_new\0".as_ptr() as _);
            let write_sym = libc::dlsym(lib, b"pa_simple_write\0".as_ptr() as _);
            let flush_sym = libc::dlsym(lib, b"pa_simple_flush\0".as_ptr() as _);
            let free_sym = libc::dlsym(lib, b"pa_simple_free\0".as_ptr() as _);
            if new_sym.is_null() || write_sym.is_null() || free_sym.is_null() {
                return None;
            }

            let pa_simple_new: PaSimpleNewFn = std::mem::transmute(new_sym);
            let pa_simple_write: PaSimpleWriteFn = std::mem::transmute(write_sym);
            let pa_simple_flush: Option<PaSimpleFlushFn> = if flush_sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(flush_sym))
            };
            let pa_simple_free: PaSimpleFreeFn = std::mem::transmute(free_sym);

            // PA_SAMPLE_S16LE = 3, PA_STREAM_PLAYBACK = 1
            let spec = PaSampleSpec {
                format: 3,
                rate: sample_rate,
                channels: 2,
            };
            let bytes_per_sec = sample_rate.saturating_mul(4);
            let attr = PaBufferAttr {
                maxlength: bytes_per_sec / 8, // 约 125ms 服务端硬上限
                tlength: bytes_per_sec / 40,  // 约 25ms 低延迟目标缓冲
                prebuf: bytes_per_sec / 100,  // 约 10ms 预缓冲即可起播
                minreq: u32::MAX,
                fragsize: u32::MAX,
            };
            let mut err: libc::c_int = 0;
            let handle = pa_simple_new(
                std::ptr::null(),
                b"Xiaomi Interconnect\0".as_ptr() as _,
                1,
                std::ptr::null(),
                b"Screen Mirror Audio\0".as_ptr() as _,
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            );
            if handle.is_null() {
                debug!(err, "pa_simple_new failed");
                return None;
            }

            Some(Self {
                _lib: lib,
                handle,
                sample_rate,
                pa_simple_write,
                pa_simple_flush,
                pa_simple_free,
            })
        }
    }

    fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        unsafe {
            let mut err: libc::c_int = 0;
            let rc = (self.pa_simple_write)(
                self.handle,
                pcm_s16le.as_ptr() as *const _,
                pcm_s16le.len(),
                &mut err,
            );
            rc >= 0
        }
    }

    fn flush(&mut self) {
        if let Some(flush_fn) = self.pa_simple_flush {
            unsafe {
                let mut err: libc::c_int = 0;
                let _ = flush_fn(self.handle, &mut err);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulseSimpleSink {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                (self.pa_simple_free)(self.handle);
            }
        }
    }
}

// ----------------------------------------------------------------------------
// 2B. Windows `winmm.dll` (`waveOutWrite`) 原生低延迟环形缓冲输出
// ----------------------------------------------------------------------------

#[cfg(target_os = "windows")]
#[repr(C)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
extern "system" {
    fn waveOutOpen(
        phwo: *mut isize,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: isize) -> u32;
    fn waveOutClose(hwo: isize) -> u32;
}

#[cfg(target_os = "windows")]
struct WaveSlot {
    hdr: Box<WaveHdr>,
    data: Box<[u8]>,
}

#[cfg(target_os = "windows")]
struct WinMmWaveOutSink {
    hwo: isize,
    sample_rate: u32,
    slots: Vec<WaveSlot>,
    next_slot: usize,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WinMmWaveOutSink {}

#[cfg(target_os = "windows")]
impl WinMmWaveOutSink {
    const SLOT_COUNT: usize = 10;
    const SLOT_CAPACITY: usize = 16 * 1024;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;

    fn open(sample_rate: u32) -> Option<Self> {
        let wfx = WaveFormatEx {
            w_format_tag: 1, // WAVE_FORMAT_PCM
            n_channels: 2,
            n_samples_per_sec: sample_rate,
            n_avg_bytes_per_sec: sample_rate * 4,
            n_block_align: 4,
            w_bits_per_sample: 16,
            cb_size: 0,
        };
        let mut hwo: isize = 0;
        // WAVE_MAPPER = u32::MAX, CALLBACK_NULL = 0
        let rc = unsafe { waveOutOpen(&mut hwo, u32::MAX, &wfx, 0, 0, 0) };
        if rc != 0 || hwo == 0 {
            debug!(rc, "waveOutOpen failed");
            return None;
        }
        let mut slots = Vec::with_capacity(Self::SLOT_COUNT);
        for _ in 0..Self::SLOT_COUNT {
            let mut data = vec![0u8; Self::SLOT_CAPACITY].into_boxed_slice();
            let hdr = Box::new(WaveHdr {
                lp_data: data.as_mut_ptr(),
                dw_buffer_length: Self::SLOT_CAPACITY as u32,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: Self::WHDR_DONE,
                dw_loops: 0,
                lp_next: std::ptr::null_mut(),
                reserved: 0,
            });
            slots.push(WaveSlot { hdr, data });
        }
        Some(Self {
            hwo,
            sample_rate,
            slots,
            next_slot: 0,
        })
    }

    fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        for chunk in pcm_s16le.chunks(Self::SLOT_CAPACITY) {
            let idx = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.slots.len();
            let slot = &mut self.slots[idx];

            // 若槽位仍在声卡队列中播放，最多短等 25ms；若仍未完成则跳过本块以防堆积延迟
            let mut spins = 0;
            while (unsafe { std::ptr::read_volatile(&slot.hdr.dw_flags) } & Self::WHDR_DONE) == 0 {
                if spins >= 25 {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
                spins += 1;
            }

            unsafe {
                if (slot.hdr.dw_flags & Self::WHDR_PREPARED) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                }
                slot.data[..chunk.len()].copy_from_slice(chunk);
                slot.hdr.lp_data = slot.data.as_mut_ptr();
                slot.hdr.dw_buffer_length = chunk.len() as u32;
                slot.hdr.dw_flags = 0;
                if waveOutPrepareHeader(self.hwo, &mut *slot.hdr, hdr_size) != 0 {
                    slot.hdr.dw_flags = Self::WHDR_DONE;
                    return false;
                }
                if waveOutWrite(self.hwo, &mut *slot.hdr, hdr_size) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                    slot.hdr.dw_flags = Self::WHDR_DONE;
                    return false;
                }
            }
        }
        true
    }

    fn reset(&mut self) {
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        unsafe {
            let _ = waveOutReset(self.hwo);
            for slot in &mut self.slots {
                if (slot.hdr.dw_flags & Self::WHDR_PREPARED) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                }
                slot.hdr.dw_flags = Self::WHDR_DONE;
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinMmWaveOutSink {
    fn drop(&mut self) {
        self.reset();
        unsafe {
            let _ = waveOutClose(self.hwo);
        }
    }
}

// ----------------------------------------------------------------------------
// 2C. 子进程裸 PCM 输出回退（Linux `pw-cat` / `aplay`）
// ----------------------------------------------------------------------------

struct SubprocessPcmSink {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    sample_rate: u32,
}

impl SubprocessPcmSink {
    #[cfg(target_os = "windows")]
    fn is_unused_placeholder() {}

    #[cfg(target_os = "linux")]
    fn spawn_linux(sample_rate: u32) -> Option<Self> {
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
                info!(sample_rate, "Opened PipeWire pw-cat low-latency mirror audio sink");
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
                info!(sample_rate, "Opened ALSA aplay low-latency mirror audio sink");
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
    fn spawn_ffplay_nodisp(sample_rate: u32) -> Option<Self> {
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

    fn write(&mut self, pcm_s16le: &[u8]) -> bool {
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

// ============================================================================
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
            let mut guard = lock.lock().unwrap();
            if !guard.packets.is_empty() || !guard.flush_pending {
                guard.packets.clear();
                guard.flush_pending = true;
                cvar.notify_one();
            }
            return;
        }

        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap();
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
            let mut guard = lock.lock().unwrap();
            guard.packets.clear();
            guard.stopped = true;
            cvar.notify_all();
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
            let mut guard = lock.lock().unwrap();
            while guard.packets.is_empty() && !guard.flush_pending && !guard.stopped {
                let (next_guard, _) = cvar
                    .wait_timeout(guard, std::time::Duration::from_millis(100))
                    .unwrap();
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

        if output.as_ref().is_none_or(|s| s.sample_rate() != sample_rate) {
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
        fmt_hdr[4] = 2; // channels = 2
        fmt_hdr[5] = 16; // bits = 16
        fmt_hdr[6..10].copy_from_slice(&48_000u32.to_be_bytes());
        fmt_hdr[10..14].copy_from_slice(&1u32.to_be_bytes());
        xm.extend_from_slice(&fmt_hdr);
        let mut chunk_hdr = [0u8; 16];
        chunk_hdr[2..6].copy_from_slice(&4u32.to_be_bytes()); // 4 bytes S16LE
        xm.extend_from_slice(&chunk_hdr);
        xm.extend_from_slice(&[0x34, 0x12, 0x78, 0x56]); // S16LE samples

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
