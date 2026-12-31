//! H.264/HEVC 解码入口，优先选择原生解码器。

use crate::services::mirror::rtp_receiver::VideoCodec;
use tracing::info;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use tracing::warn;
mod ffmpeg;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod libav;
#[cfg(target_os = "windows")]
mod media_foundation;
#[cfg(any(target_os = "windows", test))]
mod mf_layout;
#[cfg(target_os = "macos")]
mod videotoolbox;
use ffmpeg::FfmpegYuvPipeDecoder;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use libav::LinuxAvCodecDecoder;
#[cfg(target_os = "windows")]
use media_foundation::{MfDecodeStatus, WindowsMfDecoder};
#[cfg(target_os = "macos")]
use videotoolbox::{VideoToolboxDecodeStatus, VideoToolboxDecoder};

/// 解码后的色度平面数据：三平面 YUV420P（I420）或双平面交织 NV12。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedPixelPlanes {
    Yuv420p { u_plane: Vec<u8>, v_plane: Vec<u8> },
    Nv12 { uv_plane: Vec<u8> },
}

/// 紧密排列的视频帧（YUV420P 或 NV12），可直接上传为 GPU 纹理。
#[derive(Clone)]
pub struct DecodedYuvFrame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub chroma: DecodedPixelPlanes,
}

impl DecodedYuvFrame {
    /// 构造三平面 YUV420P（I420）视频帧。
    pub fn yuv420p(
        width: u32,
        height: u32,
        y_plane: Vec<u8>,
        u_plane: Vec<u8>,
        v_plane: Vec<u8>,
    ) -> Self {
        Self {
            width,
            height,
            y_plane,
            chroma: DecodedPixelPlanes::Yuv420p { u_plane, v_plane },
        }
    }

    /// 构造双平面 NV12（Y + 交织 UV）视频帧。
    pub fn nv12(width: u32, height: u32, y_plane: Vec<u8>, uv_plane: Vec<u8>) -> Self {
        Self {
            width,
            height,
            y_plane,
            chroma: DecodedPixelPlanes::Nv12 { uv_plane },
        }
    }

    /// 当前帧是否为双平面 NV12 布局。
    #[inline]
    pub fn is_nv12(&self) -> bool {
        matches!(self.chroma, DecodedPixelPlanes::Nv12 { .. })
    }

    /// 若当前帧为 NV12，返回紧凑交织 UV 平面切片。
    #[inline]
    pub fn nv12_uv_plane(&self) -> Option<&[u8]> {
        match &self.chroma {
            DecodedPixelPlanes::Nv12 { uv_plane } => Some(uv_plane),
            DecodedPixelPlanes::Yuv420p { .. } => None,
        }
    }

    /// 若当前帧为 YUV420P，返回 `(u_plane, v_plane)` 切片对。
    #[inline]
    pub fn yuv420p_planes(&self) -> Option<(&[u8], &[u8])> {
        match &self.chroma {
            DecodedPixelPlanes::Yuv420p { u_plane, v_plane } => Some((u_plane, v_plane)),
            DecodedPixelPlanes::Nv12 { .. } => None,
        }
    }
}

pub enum MirrorVideoDecoder {
    #[cfg(target_os = "macos")]
    VideoToolbox(VideoToolboxDecoder),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    LibAvCodec(LinuxAvCodecDecoder),
    #[cfg(target_os = "windows")]
    MediaFoundation(WindowsMfDecoder),
    FfmpegPipe(FfmpegYuvPipeDecoder),
}

impl MirrorVideoDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            if let Some(dec) = VideoToolboxDecoder::new(codec) {
                info!(
                    ?codec,
                    "Using macOS VideoToolbox hardware low-delay video decoder"
                );
                return Some(Self::VideoToolbox(dec));
            }
        }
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

    /// 检测本机是否具备指定编码的原生内存解码能力（不含 `ffmpeg` 管道降级）。
    /// 用于 RTSP M3 能力宣告，避免在缺少原生 HEVC 解码器时协商 HEVC 后落入低画质管道或启动失败。
    pub fn supports_native(codec: VideoCodec) -> bool {
        #[cfg(target_os = "macos")]
        {
            VideoToolboxDecoder::supports(codec)
        }
        #[cfg(target_os = "linux")]
        {
            LinuxAvCodecDecoder::supports(codec)
        }
        #[cfg(target_os = "windows")]
        {
            WindowsMfDecoder::supports(codec)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = codec;
            false
        }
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
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(dec) => match dec.decode_opts_status(annex_b, emit_yuv, out) {
                VideoToolboxDecodeStatus::Ok => true,
                VideoToolboxDecodeStatus::WaitingForParameterSets
                | VideoToolboxDecodeStatus::FrameError => false,
                VideoToolboxDecodeStatus::SessionInitFailed => {
                    let codec = dec.codec();
                    let fallback = if let Some(av) = LinuxAvCodecDecoder::new(codec) {
                        warn!(
                            ?codec,
                            "macOS VideoToolbox 延迟会话初始化失败，回退至 libavcodec 解码器并重放当前关键帧"
                        );
                        Some(Self::LibAvCodec(av))
                    } else if let Some(pipe) = FfmpegYuvPipeDecoder::new(codec) {
                        warn!(
                            ?codec,
                            "macOS VideoToolbox 延迟会话初始化失败，回退至 ffmpeg pipe 解码器并重放当前关键帧"
                        );
                        Some(Self::FfmpegPipe(pipe))
                    } else {
                        warn!(
                            ?codec,
                            "macOS VideoToolbox 延迟会话初始化失败且无可用回退解码器"
                        );
                        None
                    };
                    let Some(next_decoder) = fallback else {
                        return false;
                    };
                    *self = next_decoder;
                    self.decode_annex_b_opts(annex_b, emit_yuv, out)
                }
            },
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::LibAvCodec(dec) => dec.decode_opts(annex_b, emit_yuv, out),
            #[cfg(target_os = "windows")]
            Self::MediaFoundation(dec) => match dec.decode_opts_status(annex_b, emit_yuv, out) {
                MfDecodeStatus::Ok => true,
                MfDecodeStatus::FrameError => false,
                MfDecodeStatus::SessionFailed => {
                    let codec = dec.codec();
                    let Some(pipe) = FfmpegYuvPipeDecoder::new(codec) else {
                        warn!(
                            ?codec,
                            "Windows Media Foundation 输出协商或解码会话失败且无可用 ffmpeg 回退解码器"
                        );
                        return false;
                    };
                    warn!(
                        ?codec,
                        "Windows Media Foundation 会话失败，回退至 ffmpeg pipe 解码器并重放当前访问单元"
                    );
                    *self = Self::FfmpegPipe(pipe);
                    self.decode_annex_b_opts(annex_b, emit_yuv, out)
                }
            },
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
        // SAFETY: 调用方保证 `data[0]` 指向至少 `h` 行、行步长 `y_stride >= w` 的有效 Y 平面内存。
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
                // SAFETY: `data[1]` 非空且行步长 `uv_stride >= cw * 2`，调用方保证 NV12 UV 交织平面至少含 `ch` 行有效像素。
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
                // SAFETY: `data[1]` 非空且行步长 `u_stride >= cw`，调用方保证 U 平面至少含 `ch` 行有效像素。
                let u_src = unsafe { std::slice::from_raw_parts(data[1].add(row * u_stride), cw) };
                // SAFETY: `data[2]` 非空且行步长 `v_stride >= cw`，调用方保证 V 平面至少含 `ch` 行有效像素。
                let v_src = unsafe { std::slice::from_raw_parts(data[2].add(row * v_stride), cw) };
                u_plane[row * cw..(row + 1) * cw].copy_from_slice(u_src);
                v_plane[row * cw..(row + 1) * cw].copy_from_slice(v_src);
            }
        }
    } else {
        return None;
    }

    Some(DecodedYuvFrame::yuv420p(
        w as u32,
        h as u32,
        y_plane,
        u_plane,
        v_plane,
    ))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn videotoolbox_waiting_params_does_not_trigger_fallback_but_session_init_failure_replays_keyframe()
    {
        let mut vt = VideoToolboxDecoder::new(VideoCodec::H264).expect("videotoolbox init");
        vt.set_force_session_init_fail_for_test(true);
        let mut decoder = MirrorVideoDecoder::VideoToolbox(vt);
        let mut frames = Vec::new();

        // 参数集尚未齐全时仅返回 false，不应触发解码器降级。
        let sps_only = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E];
        assert!(!decoder.decode_annex_b_opts(&sps_only, true, &mut frames));
        assert!(matches!(decoder, MirrorVideoDecoder::VideoToolbox(_)));

        // 仅当本机存在软件回退后端时，用内嵌最小 64x64 H.264 IDR 验证降级后立即重放并产出 YUV 帧。
        if LinuxAvCodecDecoder::new(VideoCodec::H264).is_none()
            && FfmpegYuvPipeDecoder::new(VideoCodec::H264).is_none()
        {
            return;
        }

        let decoded = decoder.decode_annex_b_opts(libav::MINIMAL_H264_64X64_IDR, true, &mut frames);
        assert!(
            !matches!(decoder, MirrorVideoDecoder::VideoToolbox(_)),
            "SessionInitFailed 后应已切换为回退解码器"
        );
        assert!(decoded, "回退解码器应立即重放当前关键帧并解码成功");
        assert!(
            !frames.is_empty(),
            "回退并重放关键帧后应立即产出 YUV420P 帧"
        );
        assert_eq!(frames[0].width, 64);
        assert_eq!(frames[0].height, 64);
    }
}
