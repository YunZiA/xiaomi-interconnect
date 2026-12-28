//! Linux / macOS 动态 libavcodec AAC 内存解码。

use super::{f32_to_i16_le, split_adts_frames};
use tracing::debug;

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
const LIBRARY_CANDIDATE_PAIRS: [(&str, &str); 10] = [
    ("libavcodec.so.63", "libavutil.so.61"),
    ("libavcodec.so.62", "libavutil.so.60"),
    ("libavcodec.so.61", "libavutil.so.59"),
    ("libavcodec.so.60", "libavutil.so.58"),
    ("libavcodec.so.59", "libavutil.so.57"),
    ("libavcodec.so.58", "libavutil.so.56"),
    ("libavcodec.so", "libavutil.so"),
    (
        "/opt/homebrew/lib/libavcodec.dylib",
        "/opt/homebrew/lib/libavutil.dylib",
    ),
    (
        "/usr/local/lib/libavcodec.dylib",
        "/usr/local/lib/libavutil.dylib",
    ),
    ("libavcodec.dylib", "libavutil.dylib"),
];

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct LinuxAvCodecAudioDecoder {
    _avcodec_lib: libloading::os::unix::Library,
    _avutil_lib: libloading::os::unix::Library,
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
// SAFETY: 解码器独占 `AVCodecContext`、`AVPacket` 与 `AVFrame` 裸指针以及底层动态库句柄，
// 仅在单一可变借用（`&mut self`）下解码或析构，不与外部共享可变别名，因此跨线程转移所有权安全。
unsafe impl Send for LinuxAvCodecAudioDecoder {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LinuxAvCodecAudioDecoder {
    pub(super) fn new() -> Option<Self> {
        Self::open_from_candidates(&LIBRARY_CANDIDATE_PAIRS)
    }

    fn open_from_candidates(candidates: &[(&str, &str)]) -> Option<Self> {
        use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_LAZY};
        candidates
            .iter()
            .find_map(|(avcodec_name, avutil_name)| {
                // SAFETY: 仅按已知系统动态库名加载 libavutil/libavcodec，且不执行任意路径注入；
                // 精简版 FFmpeg 可能未编入 AAC，只有成功初始化目标解码器才选定该版本对。
                let (avutil_lib, avcodec_lib) = unsafe {
                    let avutil_lib =
                        Library::open(Some(avutil_name), RTLD_LAZY | RTLD_GLOBAL).ok()?;
                    let avcodec_lib = Library::open(Some(avcodec_name), RTLD_LAZY).ok()?;
                    (avutil_lib, avcodec_lib)
                };
                Self::from_libraries(avcodec_lib, avutil_lib)
            })
    }

    fn from_libraries(
        avcodec_lib: libloading::os::unix::Library,
        avutil_lib: libloading::os::unix::Library,
    ) -> Option<Self> {
        // SAFETY: 所有符号均使用以 NUL 结尾的 FFmpeg C ABI 符号名与精确签名通过 `Option<Fn>` 查询，
        // 缺失或空指针符号会被 `?` 过滤；句柄创建失败时按逆序释放已分配资源，结构体持有库句柄以保证函数指针生命周期。
        unsafe {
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

            // 必需符号全部解析成功后才创建解码上下文；缺失或未编入 AAC 时由上层尝试下一候选对或回退。
            let find_decoder = (*avcodec_lib
                .get::<Option<FindDecoderFn>>(b"avcodec_find_decoder\0")
                .ok()?)?;
            let alloc_context3 = (*avcodec_lib
                .get::<Option<AllocContext3Fn>>(b"avcodec_alloc_context3\0")
                .ok()?)?;
            let open2 = (*avcodec_lib
                .get::<Option<Open2Fn>>(b"avcodec_open2\0")
                .ok()?)?;
            let avcodec_send_packet = (*avcodec_lib
                .get::<Option<SendPacketFn>>(b"avcodec_send_packet\0")
                .ok()?)?;
            let avcodec_receive_frame = (*avcodec_lib
                .get::<Option<ReceiveFrameFn>>(b"avcodec_receive_frame\0")
                .ok()?)?;
            let avcodec_free_context = (*avcodec_lib
                .get::<Option<FreeContextFn>>(b"avcodec_free_context\0")
                .ok()?)?;
            let packet_alloc = (*avcodec_lib
                .get::<Option<PacketAllocFn>>(b"av_packet_alloc\0")
                .ok()?)?;
            let av_packet_free = (*avcodec_lib
                .get::<Option<PacketFreeFn>>(b"av_packet_free\0")
                .ok()?)?;
            let frame_alloc = (*avutil_lib
                .get::<Option<FrameAllocFn>>(b"av_frame_alloc\0")
                .ok()?)?;
            let av_frame_free = (*avutil_lib
                .get::<Option<FrameFreeFn>>(b"av_frame_free\0")
                .ok()?)?;
            let av_frame_unref = (*avutil_lib
                .get::<Option<FrameUnrefFn>>(b"av_frame_unref\0")
                .ok()?)?;
            let avcodec_flush_buffers = avcodec_lib
                .get::<Option<FlushBuffersFn>>(b"avcodec_flush_buffers\0")
                .ok()
                .and_then(|symbol| *symbol);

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

    /// 将已填充 64 字节尾部安全边界的 `padded_buf[..data_len]` 借给 `AVPacket` 并送入解码器，
    /// 返回前立即清空 `pkt.data/size`，避免悬垂指针。
    fn send_padded_packet(&mut self, data_len: usize) -> libc::c_int {
        // SAFETY: `self.ctx`、`self.pkt` 均在构造期完成非空校验且由 `self` 独占；
        // `self.padded_buf` 至少包含 `data_len + 64` 字节满足 FFmpeg `AV_INPUT_BUFFER_PADDING_SIZE` 要求，
        // 且在本函数返回前即解除引用，不跨越缓冲区重分配边界。
        unsafe {
            let pkt_prefix = &mut *(self.pkt as *mut AvPacketAudioPrefix);
            pkt_prefix.data = self.padded_buf.as_mut_ptr();
            pkt_prefix.size = data_len as libc::c_int;

            let send_rc = (self.avcodec_send_packet)(self.ctx, self.pkt);
            pkt_prefix.data = std::ptr::null_mut();
            pkt_prefix.size = 0;
            send_rc
        }
    }

    fn receive_frame(&mut self) -> libc::c_int {
        // SAFETY: `self.ctx` 与 `self.frame` 均由 `self` 独占且在构造期完成非空校验，
        // `avcodec_receive_frame` 符号指针随 `_avcodec_lib` 存活。
        unsafe { (self.avcodec_receive_frame)(self.ctx, self.frame) }
    }

    fn flush_buffers(&mut self) {
        if let Some(flush) = self.avcodec_flush_buffers {
            // SAFETY: `self.ctx` 由 `self` 独占且非空，`flush` 为已校验的非空 `avcodec_flush_buffers` 符号。
            unsafe { flush(self.ctx) };
        }
    }

    fn unref_frame(&mut self) {
        // SAFETY: `self.frame` 由 `self` 独占且非空，`av_frame_unref` 符号随 `_avutil_lib` 存活。
        unsafe { (self.av_frame_unref)(self.frame) };
    }

    fn copy_current_frame_pcm(&self, adts_channels: u8, out_s16le: &mut Vec<u8>) {
        // SAFETY: 仅在 `receive_frame() == 0` 且尚未调用 `unref_frame()` 期间调用，
        // `self.frame` 指向已填充有效音频平面与采样数的 `AVFrame`。
        unsafe {
            let f = &*(self.frame as *const AvFrameAudioPrefix);
            convert_avframe_audio_to_stereo_s16le(f, adts_channels, out_s16le);
        }
    }

    fn free_resources(&mut self) {
        // SAFETY: 按 `frame -> pkt -> ctx` 顺序释放各自独占的 FFmpeg 句柄，
        // 释放函数会将对应指针置空；`_avcodec_lib`/`_avutil_lib` 在 `Drop` 结束后才卸载。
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

    pub(super) fn decode_adts_packet(
        &mut self,
        es_data: &[u8],
        out_s16le: &mut Vec<u8>,
    ) -> Option<u32> {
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

            let send_rc = self.send_padded_packet(adts_frame.len());
            if send_rc < 0 {
                debug!(send_rc, "avcodec_send_packet rejected ADTS AAC frame");
                self.flush_buffers();
                continue;
            }

            while self.receive_frame() == 0 {
                self.copy_current_frame_pcm(info.channels, out_s16le);
                self.unref_frame();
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
            // SAFETY: 调用方保证 `f` 为 `avcodec_receive_frame` 产出的有效 `AVFrame`，
            // `data[0]`（以及非空时的 `data[1]`）指向至少 `n` 个按 4 字节对齐的平面 `f32` 采样。
            let (ch0, ch1) = unsafe {
                let ch0 = std::slice::from_raw_parts(f.data[0] as *const f32, n);
                let ch1 = if adts_channels >= 2 && !f.data[1].is_null() {
                    std::slice::from_raw_parts(f.data[1] as *const f32, n)
                } else {
                    ch0
                };
                (ch0, ch1)
            };
            for i in 0..n {
                out.extend_from_slice(&f32_to_i16_le(ch0[i]));
                out.extend_from_slice(&f32_to_i16_le(ch1[i]));
            }
        }
        6 => {
            // AV_SAMPLE_FMT_S16P
            // SAFETY: `f` 为有效 `AVFrame`，`data[0]`（以及非空时的 `data[1]`）指向至少 `n` 个平面 `i16` 采样。
            let (ch0, ch1) = unsafe {
                let ch0 = std::slice::from_raw_parts(f.data[0] as *const i16, n);
                let ch1 = if adts_channels >= 2 && !f.data[1].is_null() {
                    std::slice::from_raw_parts(f.data[1] as *const i16, n)
                } else {
                    ch0
                };
                (ch0, ch1)
            };
            for i in 0..n {
                out.extend_from_slice(&ch0[i].to_le_bytes());
                out.extend_from_slice(&ch1[i].to_le_bytes());
            }
        }
        3 => {
            // AV_SAMPLE_FMT_FLT（交织 f32）
            let ch = usize::from(adts_channels.max(1));
            // SAFETY: `f` 为有效交织 `f32` 帧，`data[0]` 至少包含 `n * ch` 个 `f32` 采样。
            let slice = unsafe { std::slice::from_raw_parts(f.data[0] as *const f32, n * ch) };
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
            // SAFETY: `f` 为有效交织 `i16` 帧，`data[0]` 至少包含 `n * ch * 2` 字节 PCM 数据。
            let bytes = unsafe { std::slice::from_raw_parts(f.data[0], n * ch * 2) };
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
            debug!(
                sample_fmt = other,
                "Unsupported AVFrame audio sample format"
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxAvCodecAudioDecoder {
    fn drop(&mut self) {
        self.free_resources();
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};

    // 最小合法 48 kHz 双声道 ADTS AAC-LC 音频帧（1024 采样）。
    const MINIMAL_ADTS_48K_STEREO_AAC: &[u8] = &[
        0xff, 0xf1, 0x4c, 0x80, 0x0f, 0xdf, 0xfc, 0xde, 0x02, 0x00, 0x4c, 0x61, 0x76, 0x63, 0x36,
        0x33, 0x2e, 0x32, 0x34, 0x2e, 0x31, 0x30, 0x30, 0x00, 0x42, 0x58, 0x9f, 0xff, 0xff, 0xff,
        0xc0, 0x00, 0x05, 0x2b, 0x38, 0x70, 0x0b, 0x31, 0xe2, 0x79, 0x6b, 0xd9, 0xa4, 0x0b, 0xb8,
        0x92, 0xe4, 0x91, 0x69, 0x12, 0x03, 0x3b, 0x3b, 0x3b, 0x56, 0xde, 0x35, 0x1d, 0x46, 0x26,
        0x27, 0x23, 0x3b, 0x3a, 0x3b, 0x3b, 0x3b, 0x0b, 0x0b, 0x0b, 0x79, 0xf4, 0xe9, 0xaa, 0x10,
        0x2a, 0x42, 0x10, 0x85, 0x6b, 0x51, 0x01, 0x50, 0x85, 0x6b, 0x54, 0x21, 0x08, 0x2b, 0x52,
        0x10, 0x56, 0xb5, 0x10, 0x85, 0x6b, 0x51, 0x00, 0x10, 0x85, 0x6b, 0x52, 0x10, 0x01, 0x00,
        0x10, 0x82, 0xb5, 0x10, 0x15, 0x10, 0x80, 0x41, 0x08, 0x56, 0xb5, 0x10, 0x2a, 0xa8, 0x00,
        0x1e, 0xf9, 0x80, 0x00, 0x01, 0xc0,
    ];

    fn system_non_ffmpeg_library() -> Option<&'static str> {
        #[cfg(target_os = "macos")]
        {
            Some("/usr/lib/libSystem.B.dylib")
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            Some("libc.so.6")
        }
        #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
        {
            None
        }
    }

    #[test]
    fn audio_decoder_rejects_library_without_required_symbols() {
        let Some(sys_lib) = system_non_ffmpeg_library() else {
            return;
        };
        // SAFETY: 仅加载系统标准基础库以验证缺失 libavcodec 符号时的回退逻辑，不调用其中任意符号。
        let codec = unsafe { Library::open(Some(sys_lib), RTLD_NOW | RTLD_LOCAL) }.unwrap();
        // SAFETY: 同上，加载系统基础库作为无 libavutil 符号的测试桩。
        let util = unsafe { Library::open(Some(sys_lib), RTLD_NOW | RTLD_LOCAL) }.unwrap();
        assert!(LinuxAvCodecAudioDecoder::from_libraries(codec, util).is_none());
    }

    #[test]
    fn audio_open_from_candidates_skips_unusable_pair_and_falls_back() {
        let Some(sys_lib) = system_non_ffmpeg_library() else {
            return;
        };
        let mut candidates = Vec::with_capacity(LIBRARY_CANDIDATE_PAIRS.len() + 1);
        candidates.push((sys_lib, sys_lib));
        candidates.extend_from_slice(&LIBRARY_CANDIDATE_PAIRS);

        let expected = LinuxAvCodecAudioDecoder::new().is_some();
        let actual = LinuxAvCodecAudioDecoder::open_from_candidates(&candidates).is_some();
        assert_eq!(actual, expected);
    }

    #[test]
    fn libav_audio_decodes_minimal_adts_aac_frame() {
        if let Some(mut dec) = LinuxAvCodecAudioDecoder::new() {
            let mut pcm = Vec::new();
            let rate = dec.decode_adts_packet(MINIMAL_ADTS_48K_STEREO_AAC, &mut pcm);
            assert_eq!(rate, Some(48_000));
            assert_eq!(
                pcm.len(),
                1024 * 4,
                "单帧 48kHz 立体声 ADTS AAC-LC 应解码出 1024 采样 S16LE 立体声数据"
            );
        }
    }
}
