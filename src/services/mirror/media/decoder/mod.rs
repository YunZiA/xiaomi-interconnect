//! H.264/HEVC 解码入口，优先选择原生解码器。

use crate::services::mirror::rtp_receiver::VideoCodec;
use tracing::info;
mod ffmpeg;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod libav;
#[cfg(target_os = "windows")]
mod media_foundation;
use ffmpeg::FfmpegYuvPipeDecoder;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use libav::LinuxAvCodecDecoder;
#[cfg(target_os = "windows")]
use media_foundation::WindowsMfDecoder;

/// 紧密排列的 YUV420P（I420）视频帧，可直接上传为 GPU 纹理。
#[derive(Clone)]
pub struct DecodedYuvFrame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
}

pub enum MirrorVideoDecoder {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    LibAvCodec(LinuxAvCodecDecoder),
    #[cfg(target_os = "windows")]
    MediaFoundation(WindowsMfDecoder),
    FfmpegPipe(FfmpegYuvPipeDecoder),
}

impl MirrorVideoDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if let Some(dec) = LinuxAvCodecDecoder::new(codec) {
                info!(?codec, "Using in-memory libavcodec low-delay video decoder");
                return Some(Self::LibAvCodec(dec));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(dec) = WindowsMfDecoder::new(codec) {
                info!(
                    ?codec,
                    "Using Windows Media Foundation IMFTransform low-latency video decoder"
                );
                return Some(Self::MediaFoundation(dec));
            }
        }
        if let Some(pipe_dec) = FfmpegYuvPipeDecoder::new(codec) {
            info!(?codec, "Using background ffmpeg YUV420P pipe video decoder");
            return Some(Self::FfmpegPipe(pipe_dec));
        }
        None
    }

    pub fn decode_annex_b(&mut self, annex_b: &[u8], out: &mut Vec<DecodedYuvFrame>) -> bool {
        self.decode_annex_b_opts(annex_b, true, out)
    }

    /// 解码单个 Annex-B 访问单元；当 `emit_yuv = false` 时仅推进解码器参考帧状态而不拷出 YUV 平面，
    /// 用于突发积压追赶时跳过中间过期 P 帧的大块内存分配与拷贝。
    pub fn decode_annex_b_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::LibAvCodec(dec) => dec.decode_opts(annex_b, emit_yuv, out),
            #[cfg(target_os = "windows")]
            Self::MediaFoundation(dec) => dec.decode_opts(annex_b, emit_yuv, out),
            Self::FfmpegPipe(dec) => dec.decode(annex_b, out),
        }
    }
}

/// 将三平面 I420（YUV420P / YUVJ420P）或双平面 NV12（Y + 交错 UV）转成紧密排列的 YUV420P。

pub(super) unsafe fn copy_avframe_to_yuv420p(
    width: u32,
    height: u32,
    format: i32,
    data: &[*mut u8; 8],
    linesize: &[i32; 8],
) -> Option<DecodedYuvFrame> {
    if width == 0 || height == 0 || data[0].is_null() {
        return None;
    }
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let cw = w / 2;
    let ch = h / 2;

    let y_stride = linesize[0] as usize;
    if y_stride < w {
        return None;
    }
    let mut y_plane = vec![0u8; w * h];
    for row in 0..h {
        let src = unsafe { std::slice::from_raw_parts(data[0].add(row * y_stride), w) };
        y_plane[row * w..(row + 1) * w].copy_from_slice(src);
    }

    let mut u_plane = vec![128u8; cw * ch];
    let mut v_plane = vec![128u8; cw * ch];

    // NV12 的 AVPixelFormat 枚举值为 23。
    if format == 23 && !data[1].is_null() {
        let uv_stride = linesize[1] as usize;
        if uv_stride >= cw * 2 {
            for row in 0..ch {
                let src =
                    unsafe { std::slice::from_raw_parts(data[1].add(row * uv_stride), cw * 2) };
                let u_row = &mut u_plane[row * cw..(row + 1) * cw];
                let v_row = &mut v_plane[row * cw..(row + 1) * cw];
                for i in 0..cw {
                    u_row[i] = src[i * 2];
                    v_row[i] = src[i * 2 + 1];
                }
            }
        }
    } else if !data[1].is_null() && !data[2].is_null() {
        // I420 支持 YUV420P（0）与 YUVJ420P（12）。
        let u_stride = linesize[1] as usize;
        let v_stride = linesize[2] as usize;
        if u_stride >= cw && v_stride >= cw {
            for row in 0..ch {
                let u_src = unsafe { std::slice::from_raw_parts(data[1].add(row * u_stride), cw) };
                let v_src = unsafe { std::slice::from_raw_parts(data[2].add(row * v_stride), cw) };
                u_plane[row * cw..(row + 1) * cw].copy_from_slice(u_src);
                v_plane[row * cw..(row + 1) * cw].copy_from_slice(v_src);
            }
        }
    } else {
        return None;
    }

    Some(DecodedYuvFrame {
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
    })
}
