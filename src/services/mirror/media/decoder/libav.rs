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
unsafe impl Send for LinuxAvCodecDecoder {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl LinuxAvCodecDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_LAZY};
        unsafe {
            let avcodec_candidates = [
                "libavcodec.so.63",
                "libavcodec.so.62",
                "libavcodec.so.61",
                "libavcodec.so.60",
                "libavcodec.so.59",
                "libavcodec.so.58",
                "libavcodec.so",
                "/opt/homebrew/lib/libavcodec.dylib",
                "/usr/local/lib/libavcodec.dylib",
                "libavcodec.dylib",
            ];
            let avutil_candidates = [
                "libavutil.so.61",
                "libavutil.so.60",
                "libavutil.so.59",
                "libavutil.so.58",
                "libavutil.so.57",
                "libavutil.so.56",
                "libavutil.so",
                "/opt/homebrew/lib/libavutil.dylib",
                "/usr/local/lib/libavutil.dylib",
                "libavutil.dylib",
            ];

            let avutil_lib = avutil_candidates
                .iter()
                .find_map(|name| Library::open(Some(name), RTLD_LAZY | RTLD_GLOBAL).ok())?;
            let avcodec_lib = avcodec_candidates
                .iter()
                .find_map(|name| Library::open(Some(name), RTLD_LAZY).ok())?;
            Self::from_libraries(codec, avcodec_lib, avutil_lib)
        }
    }

    fn from_libraries(
        codec: VideoCodec,
        avcodec_lib: libloading::os::unix::Library,
        avutil_lib: libloading::os::unix::Library,
    ) -> Option<Self> {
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
            type DictSetFn = unsafe extern "C" fn(
                *mut *mut libc::c_void,
                *const libc::c_char,
                *const libc::c_char,
                libc::c_int,
            ) -> libc::c_int;
            type DictFreeFn = unsafe extern "C" fn(*mut *mut libc::c_void);

            // 必需符号全部解析成功后才创建解码上下文；缺失时由上层选择回退解码器。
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
            let dict_set = avutil_lib
                .get::<Option<DictSetFn>>(b"av_dict_set\0")
                .ok()
                .and_then(|symbol| *symbol);
            let dict_free = avutil_lib
                .get::<Option<DictFreeFn>>(b"av_dict_free\0")
                .ok()
                .and_then(|symbol| *symbol);

            // 编解码器枚举值：H264 为 27，HEVC 为 173。
            let codec_id = match codec {
                VideoCodec::H264 => 27,
                VideoCodec::Hevc => 173,
            };
            let av_codec = find_decoder(codec_id);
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

        unsafe {
            let pkt_prefix = &mut *(self.pkt as *mut AvPacketPrefix);
            pkt_prefix.data = self.padded_buf.as_mut_ptr();
            pkt_prefix.size = annex_b.len() as libc::c_int;

            let send_rc = (self.avcodec_send_packet)(self.ctx, self.pkt);
            pkt_prefix.data = std::ptr::null_mut();
            pkt_prefix.size = 0;

            if send_rc < 0 {
                debug!(
                    send_rc,
                    "avcodec_send_packet rejected Annex-B AU; flushing decoder"
                );
                if let Some(flush_fn) = self.avcodec_flush_buffers {
                    flush_fn(self.ctx);
                }
                return false;
            }

            let mut any_error = false;
            loop {
                let recv_rc = (self.avcodec_receive_frame)(self.ctx, self.frame);
                if recv_rc != 0 {
                    // -EAGAIN (-11) 或 AVERROR_EOF (-541478725) 表示就绪帧已全部取出
                    if recv_rc != -libc::EAGAIN && recv_rc != -541478725 {
                        any_error = true;
                    }
                    break;
                }
                if emit_yuv {
                    let f = &*(self.frame as *const AvFramePrefix);
                    if let Some(yuv) = copy_avframe_to_yuv420p(
                        f.width.max(0) as u32,
                        f.height.max(0) as u32,
                        f.format,
                        &f.data,
                        &f.linesize,
                    ) {
                        out.push(yuv);
                    }
                }
                (self.av_frame_unref)(self.frame);
            }
            if any_error {
                out.clear();
                if let Some(flush_fn) = self.avcodec_flush_buffers {
                    flush_fn(self.ctx);
                }
                return false;
            }
            true
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxAvCodecDecoder {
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

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;
    use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};

    #[test]
    fn decoder_rejects_library_without_required_symbols() {
        // libc 可加载但不提供 libavcodec 所需符号，覆盖缺符号而非缺库的回退路径。
        let codec = unsafe { Library::open(Some("libc.so.6"), RTLD_NOW | RTLD_LOCAL) }.unwrap();
        let util = unsafe { Library::open(Some("libc.so.6"), RTLD_NOW | RTLD_LOCAL) }.unwrap();
        assert!(LinuxAvCodecDecoder::from_libraries(VideoCodec::H264, codec, util).is_none());
    }
}
