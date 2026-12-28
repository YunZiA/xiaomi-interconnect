//! 动态 libavcodec/libavutil 内存解码后端。

use super::{copy_avframe_to_yuv420p, DecodedYuvFrame, VideoCodec};
use tracing::debug;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
struct AvFramePrefix {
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
struct AvPacketPrefix {
    buf: *mut libc::c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: libc::c_int,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct LinuxAvCodecDecoder {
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
// SAFETY: 解码器独占 `AVCodecContext`、`AVPacket`、`AVFrame` 句柄与底层动态库对象，
// 所有解码与释放均通过 `&mut self` 串行执行，不向外部暴露共享可变引用。
unsafe impl Send for LinuxAvCodecDecoder {}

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
impl LinuxAvCodecDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        Self::open_from_candidates(codec, &LIBRARY_CANDIDATE_PAIRS)
    }

    fn open_from_candidates(codec: VideoCodec, candidates: &[(&str, &str)]) -> Option<Self> {
        use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_LAZY};
        candidates
            .iter()
            .find_map(|(avcodec_name, avutil_name)| {
                // SAFETY: 按同一 FFmpeg ABI 主版本成对加载已知系统库名，当前库缺少目标解码器时继续尝试后续候选对。
                let (avutil_lib, avcodec_lib) = unsafe {
                    let avutil_lib =
                        Library::open(Some(avutil_name), RTLD_LAZY | RTLD_GLOBAL).ok()?;
                    let avcodec_lib = Library::open(Some(avcodec_name), RTLD_LAZY).ok()?;
                    (avutil_lib, avcodec_lib)
                };
                Self::from_libraries(codec, avcodec_lib, avutil_lib)
            })
    }

    fn from_libraries(
        codec: VideoCodec,
        avcodec_lib: libloading::os::unix::Library,
        avutil_lib: libloading::os::unix::Library,
    ) -> Option<Self> {
        // SAFETY: 所有符号均以 NUL 结尾的 FFmpeg C ABI 名称与匹配签名通过 `Option<Fn>` 查询，
        // 缺失或空指针符号会被 `?` 过滤；资源分配任一步失败均按逆序释放已分配句柄，
        // 返回的 `Self` 持有库句柄确保所有函数指针在其生命周期内有效。
        unsafe {
            type FindDecoderFn = unsafe extern "C" fn(libc::c_int) -> *const libc::c_void;
            type FindDecoderByNameFn =
                unsafe extern "C" fn(*const libc::c_char) -> *const libc::c_void;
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
            type DictSetFn = unsafe extern "C" fn(
                *mut *mut libc::c_void,
                *const libc::c_char,
                *const libc::c_char,
                libc::c_int,
            ) -> libc::c_int;
            type DictFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);

            // 必需符号全部解析成功后才创建解码上下文；缺失时由上层选择回退解码器。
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
            let dict_set = avutil_lib
                .get::<Option<DictSetFn>>(b"av_dict_set\0")
                .ok()
                .and_then(|symbol| *symbol);
            let dict_free = avutil_lib
                .get::<Option<DictFreeFn>>(b"av_dict_free\0")
                .ok()
                .and_then(|symbol| *symbol);

            let av_codec = match codec {
                VideoCodec::H264 => {
                    // H.264 枚举值 27 在 FFmpeg 4–9 保持稳定，按 ID 查找可兼容 Fedora 的 libopenh264 实现。
                    let find_decoder = (*avcodec_lib
                        .get::<Option<FindDecoderFn>>(b"avcodec_find_decoder\0")
                        .ok()?)?;
                    find_decoder(27)
                }
                VideoCodec::Hevc => {
                    // FFmpeg 9 删除前序编码项后 HEVC 枚举值发生漂移，沿用旧编号会误选 FIC 解码器，故按名称查找。
                    let find_by_name = (*avcodec_lib
                        .get::<Option<FindDecoderByNameFn>>(b"avcodec_find_decoder_by_name\0")
                        .ok()?)?;
                    find_by_name(b"hevc\0".as_ptr().cast())
                }
            };
            if av_codec.is_null() {
                return None;
            }
            let ctx = alloc_context3(av_codec);
            if ctx.is_null() {
                return None;
            }

            let mut opts: *mut libc::c_void = std::ptr::null_mut();
            // 字典的创建和释放接口必须成对存在。
            if let (Some(dict_set), Some(_)) = (dict_set, dict_free) {
                dict_set(
                    &mut opts,
                    b"flags\0".as_ptr() as _,
                    b"+low_delay\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"flags2\0".as_ptr() as _,
                    b"+fast\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"err_recognition\0".as_ptr() as _,
                    b"explode\0".as_ptr() as _,
                    0,
                );
                // 仅启用零帧缓冲的条带级并行（FF_THREAD_SLICE），禁用会产生多帧流水线延迟的帧级并行（FF_THREAD_FRAME）。
                dict_set(
                    &mut opts,
                    b"thread_type\0".as_ptr() as _,
                    b"slice\0".as_ptr() as _,
                    0,
                );
                dict_set(
                    &mut opts,
                    b"threads\0".as_ptr() as _,
                    b"4\0".as_ptr() as _,
                    0,
                );
            }

            let open_res = open2(ctx, av_codec, &mut opts);
            if let Some(dict_free) = dict_free {
                if !opts.is_null() {
                    dict_free(&mut opts);
                }
            }
            if open_res < 0 {
                let mut ctx_mut = ctx;
                avcodec_free_context(&mut ctx_mut);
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
                padded_buf: Vec::with_capacity(256 * 1024),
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

    /// 将已填充 64 字节尾部安全边界的 `padded_buf[..data_len]` 借给 `AVPacket` 并送入视频解码器，
    /// 返回前立即清空 `pkt.data/size`，避免悬垂指针。
    fn send_padded_packet(&mut self, data_len: usize) -> libc::c_int {
        // SAFETY: `self.ctx` 与 `self.pkt` 在构造期非空且由 `self` 独占；
        // `self.padded_buf` 至少包含 `data_len + 64` 字节满足 `AV_INPUT_BUFFER_PADDING_SIZE`，
        // 且返回前立即清零 `pkt_prefix.data/size`。
        unsafe {
            let pkt_prefix = &mut *(self.pkt as *mut AvPacketPrefix);
            pkt_prefix.data = self.padded_buf.as_mut_ptr();
            pkt_prefix.size = data_len as libc::c_int;

            let send_rc = (self.avcodec_send_packet)(self.ctx, self.pkt);
            pkt_prefix.data = std::ptr::null_mut();
            pkt_prefix.size = 0;
            send_rc
        }
    }

    fn receive_frame(&mut self) -> libc::c_int {
        // SAFETY: `self.ctx` 与 `self.frame` 均非空且由 `self` 独占，`avcodec_receive_frame` 符号随 `_avcodec_lib` 存活。
        unsafe { (self.avcodec_receive_frame)(self.ctx, self.frame) }
    }

    fn flush_buffers(&mut self) {
        if let Some(flush_fn) = self.avcodec_flush_buffers {
            // SAFETY: `self.ctx` 非空且由 `self` 独占，`flush_fn` 为已校验的非空 `avcodec_flush_buffers` 符号。
            unsafe { flush_fn(self.ctx) };
        }
    }

    fn unref_frame(&mut self) {
        // SAFETY: `self.frame` 非空且由 `self` 独占，`av_frame_unref` 符号随 `_avutil_lib` 存活。
        unsafe { (self.av_frame_unref)(self.frame) };
    }

    fn copy_current_frame_yuv(&self) -> Option<DecodedYuvFrame> {
        // SAFETY: 仅在 `receive_frame() == 0` 且尚未调用 `unref_frame()` 期间调用，
        // `self.frame` 指向已填充有效像素平面指针与步长的 `AVFrame`。
        unsafe {
            let f = &*(self.frame as *const AvFramePrefix);
            copy_avframe_to_yuv420p(
                f.width.max(0) as u32,
                f.height.max(0) as u32,
                f.format,
                &f.data,
                &f.linesize,
            )
        }
    }

    fn free_resources(&mut self) {
        // SAFETY: 按 `frame -> pkt -> ctx` 顺序释放独占的 FFmpeg 句柄并由释放函数置空，
        // `_avcodec_lib`/`_avutil_lib` 在 `Drop::drop` 结束后才卸载。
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

    pub fn decode(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        self.decode_opts(annex_b, true, out)
    }

    pub fn decode_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        if annex_b.is_empty() {
            return true;
        }
        // 按 AV_INPUT_BUFFER_PADDING_SIZE 为输入保留 64 字节。
        self.padded_buf.clear();
        self.padded_buf.reserve(annex_b.len() + 64);
        self.padded_buf.extend_from_slice(annex_b);
        self.padded_buf.resize(annex_b.len() + 64, 0);

        let send_rc = self.send_padded_packet(annex_b.len());
        if send_rc < 0 {
            debug!(
                send_rc,
                "avcodec_send_packet rejected Annex-B AU; flushing decoder"
            );
            self.flush_buffers();
            return false;
        }

        let mut any_error = false;
        loop {
            let recv_rc = self.receive_frame();
            if recv_rc != 0 {
                // -EAGAIN (-11) 或 AVERROR_EOF (-541478725) 表示就绪帧已全部取出
                if recv_rc != -libc::EAGAIN && recv_rc != -541478725 {
                    any_error = true;
                }
                break;
            }
            if emit_yuv {
                if let Some(yuv) = self.copy_current_frame_yuv() {
                    out.push(yuv);
                }
            }
            self.unref_frame();
        }
        if any_error {
            out.clear();
            self.flush_buffers();
            return false;
        }
        true
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxAvCodecDecoder {
    fn drop(&mut self) {
        self.free_resources();
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};

    // 最小合法 64x64 H.264（Constrained Baseline）Annex-B IDR 访问单元（SPS + PPS + IDR）。
    const MINIMAL_H264_64X64_IDR: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xdc, 0x42, 0x6c, 0x04, 0x40, 0x00, 0x00,
        0x03, 0x00, 0x40, 0x00, 0x00, 0x03, 0x00, 0x83, 0xc4, 0x89, 0xe0, 0x00, 0x00, 0x00, 0x01,
        0x68, 0xce, 0x0f, 0x2c, 0x80, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x04, 0xbc, 0x46, 0x28,
        0x00, 0x0a, 0x8b, 0xc7, 0x00, 0x01, 0x27, 0xb8, 0xe0, 0x00, 0x26, 0x67, 0x27, 0x27, 0x27,
        0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x80,
    ];

    // 最小合法 64x64 HEVC（Main Profile）Annex-B IDR 访问单元（VPS + SPS + PPS + IDR）。
    const MINIMAL_HEVC_64X64_IDR: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03,
        0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0xba, 0x02, 0x40, 0x00, 0x00, 0x00,
        0x01, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x1e, 0xa0, 0x20, 0x81, 0x05, 0x96, 0xea, 0x49, 0x32, 0xbc, 0x05, 0xa0, 0x20,
        0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x00, 0x21, 0x00, 0x00, 0x00, 0x01, 0x44,
        0x01, 0xc1, 0x72, 0xb0, 0x22, 0x40, 0x00, 0x00, 0x01, 0x28, 0x01, 0xaf, 0x78, 0xeb, 0x02,
        0x01, 0xff, 0xed, 0xd1, 0xff, 0xf6, 0x64, 0x8f, 0xf4, 0x37, 0x54, 0x54, 0x79, 0xc0,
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
    fn decoder_rejects_library_without_required_symbols() {
        let Some(sys_lib) = system_non_ffmpeg_library() else {
            return;
        };
        // 系统基础库可加载但不提供 libavcodec 所需符号，覆盖缺符号而非缺库的回退路径。
        for codec_kind in [VideoCodec::H264, VideoCodec::Hevc] {
            // SAFETY: 仅加载系统标准基础库以验证缺失 libavcodec 符号时的回退逻辑，不调用其中任意符号。
            let codec = unsafe { Library::open(Some(sys_lib), RTLD_NOW | RTLD_LOCAL) }.unwrap();
            // SAFETY: 同上，加载系统基础库作为无 libavutil 符号的测试桩。
            let util = unsafe { Library::open(Some(sys_lib), RTLD_NOW | RTLD_LOCAL) }.unwrap();
            assert!(LinuxAvCodecDecoder::from_libraries(codec_kind, codec, util).is_none());
        }
    }

    #[test]
    fn open_from_candidates_skips_unusable_pair_and_falls_back() {
        let Some(sys_lib) = system_non_ffmpeg_library() else {
            return;
        };
        let mut candidates = Vec::with_capacity(LIBRARY_CANDIDATE_PAIRS.len() + 1);
        candidates.push((sys_lib, sys_lib));
        candidates.extend_from_slice(&LIBRARY_CANDIDATE_PAIRS);

        let expected = LinuxAvCodecDecoder::new(VideoCodec::H264).is_some();
        let actual =
            LinuxAvCodecDecoder::open_from_candidates(VideoCodec::H264, &candidates).is_some();
        assert_eq!(actual, expected);
    }

    #[test]
    fn libav_decodes_minimal_h264_and_hevc_idr_frames() {
        if let Some(mut dec) = LinuxAvCodecDecoder::new(VideoCodec::H264) {
            let mut frames = Vec::new();
            assert!(
                dec.decode(MINIMAL_H264_64X64_IDR, &mut frames),
                "H.264 libavcodec 解码器应能成功解码最小 64x64 IDR 帧"
            );
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].width, 64);
            assert_eq!(frames[0].height, 64);
        }

        if let Some(mut dec) = LinuxAvCodecDecoder::new(VideoCodec::Hevc) {
            let mut frames = Vec::new();
            assert!(
                dec.decode(MINIMAL_HEVC_64X64_IDR, &mut frames),
                "HEVC libavcodec 解码器应能成功解码最小 64x64 IDR 帧（防止 FFmpeg 9 误选 FIC 解码器）"
            );
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].width, 64);
            assert_eq!(frames[0].height, 64);
        }
    }
}
