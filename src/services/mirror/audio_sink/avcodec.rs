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
pub(super) struct LinuxAvCodecAudioDecoder {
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
    pub(super) fn new() -> Option<Self> {
        unsafe {
            let avutil_candidates = [
                b"libavutil.so.61\0".as_slice(),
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
                b"libavcodec.so.63\0".as_slice(),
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
                let h = libc::dlopen(
                    cand.as_ptr() as *const _,
                    libc::RTLD_LAZY | libc::RTLD_GLOBAL,
                );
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
