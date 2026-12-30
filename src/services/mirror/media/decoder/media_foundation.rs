//! Windows Media Foundation 原生解码后端。

use super::{mf_layout::MfLayout, DecodedYuvFrame, VideoCodec};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MFVideoArea, MFVideoFormat_IYUV, MFVideoFormat_NV12,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_GEOMETRIC_APERTURE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
};

/// Windows Media Foundation 单次解码状态，用于区分普通帧错误与无法完成输出协商的会话级失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MfDecodeStatus {
    Ok,
    FrameError,
    SessionFailed,
}

/// 维护与 `MFStartup` 配对的 `MFShutdown` 生命周期，确保构造中途失败或析构时都成对释放。
struct MfSessionGuard;

impl MfSessionGuard {
    fn startup() -> Option<Self> {
        use windows::Win32::Media::MediaFoundation::{
            MFStartup, MFSTARTUP_NOSOCKET, MF_API_VERSION,
        };
        // SAFETY: 按 Media Foundation 契约以 `MF_API_VERSION` 初始化运行时，成功后的引用计数由 `Drop` 成对释放。
        unsafe { MFStartup((2 << 16) | MF_API_VERSION, MFSTARTUP_NOSOCKET) }.ok()?;
        Some(Self)
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::MFShutdown;
        // SAFETY: 仅在 `MFStartup` 成功构造 `MfSessionGuard` 后执行一次配对的 `MFShutdown`。
        let _ = unsafe { MFShutdown() };
    }
}

pub struct WindowsMfDecoder {
    codec: VideoCodec,
    transform: IMFTransform,
    /// 是否已在 MFT 输出流上成功调用过至少一次 `SetOutputType`。
    output_type_set: bool,
    /// 输入尚未给出参数集时 MFT 可能只提供占位类型，此时不可按旧尺寸读取输出。
    layout: Option<MfLayout>,
    /// 必须声明在 `transform` 之后，保证先释放 `IMFTransform` 再执行 `MFShutdown`。
    _mf_session: MfSessionGuard,
}

// SAFETY: `WindowsMfDecoder` 在多线程 COM 套间（MTA）中创建并独占 `IMFTransform` 实例，
// 所有配置与解码调用均经由 `&mut self` 串行访问，跨线程转移所有权安全。
unsafe impl Send for WindowsMfDecoder {}

/// 参照 Microsoft Learn 的 MF_MT_MINIMUM_DISPLAY_APERTURE 和 MF_MT_DEFAULT_STRIDE。
/// IMFMediaBuffer::Lock 读取连续表示，按媒体类型给出的默认行距解释。
fn output_layout(media: &IMFMediaType, nv12: bool) -> Option<MfLayout> {
    // SAFETY: `media` 为有效 `IMFMediaType` COM 引用，查询已知静态属性 GUID。
    let size = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    // SAFETY: `media` 为有效 `IMFMediaType` COM 引用，查询默认行距属性。
    let stride = unsafe { media.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.ok();
    let areas = [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE]
        .into_iter()
        .filter_map(|key| {
            let mut bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
            let mut len = 0;
            // SAFETY: `bytes` 缓冲区长度等于 `size_of::<MFVideoArea>()`，用于接收只读属性字节。
            unsafe { media.GetBlob(&key, &mut bytes, Some(&mut len)) }.ok()?;
            if len as usize != bytes.len() {
                return None;
            }
            // MFVideoArea 只有整数成员，字节数组不保证结构体对齐。小数起点向内取整。
            // SAFETY: 已校验 `len == size_of::<MFVideoArea>()`，`MFVideoArea` 为纯整数 POD 布局，非对齐读取安全。
            let area = unsafe { bytes.as_ptr().cast::<MFVideoArea>().read_unaligned() };
            let dx = i32::from(area.OffsetX.fract != 0);
            let dy = i32::from(area.OffsetY.fract != 0);
            Some([
                i32::from(area.OffsetX.value) + dx,
                i32::from(area.OffsetY.value) + dy,
                area.Area.cx.checked_sub(dx)?,
                area.Area.cy.checked_sub(dy)?,
            ])
        });
    MfLayout::new(
        (size >> 32) as u32,
        size as u32,
        stride.map(|s| s as i32),
        nv12,
        areas,
    )
}

/// 仅在锁有效期间借用解码缓冲区，空指针或残帧也必须释放成功取得的锁。
fn copy_sample(sample: &IMFSample, layout: &MfLayout) -> Option<DecodedYuvFrame> {
    // SAFETY: `sample` 为有效 `IMFSample` COM 引用，转换为连续 `IMFMediaBuffer`。
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    let mut ptr = std::ptr::null_mut();
    let mut len = 0;
    // SAFETY: `buffer` 有效，锁定后将在本函数返回前配对调用 `Unlock`。
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }.ok()?;
    let frame = if !ptr.is_null() && len >= layout.buffer_size() {
        // SAFETY: `buffer.Lock` 刚成功返回且校验 `!ptr.is_null() && len >= layout.buffer_size()`，
        // 切片借用严格限定在 `Unlock()` 之前。
        let bytes = unsafe { std::slice::from_raw_parts(ptr, layout.buffer_size() as usize) };
        layout.copy_frame(bytes)
    } else {
        None
    };
    // SAFETY: 与上方成功的 `buffer.Lock` 严格成对释放。
    let _ = unsafe { buffer.Unlock() };
    frame
}

impl WindowsMfDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use windows::core::GUID;
        use windows::Win32::Media::MediaFoundation::{
            CLSID_MSH264DecoderMFT, MFCreateMediaType, MFMediaType_Video, MFVideoFormat_H264,
            MFVideoFormat_HEVC, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MF_MT_MAJOR_TYPE,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        };

        // SAFETY: 初始化多线程 COM 套间与 Media Foundation 运行时，按 H.264/HEVC MFT CLSID 创建
        // 进程内 `IMFTransform` 并完成输入/初始输出媒体类型设置。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _mf_session = MfSessionGuard::startup()?;

            // HEVC 解码器 CLSID_CMSH265DecoderMFT：{420A51A3-D605-430C-B4FC-45274FA6C562}
            const CLSID_CMSH265_DECODER_MFT: GUID =
                GUID::from_u128(0x420a51a3_d605_430c_b4fc_45274fa6c562);
            // 低延迟模式属性 CODECAPI_AVLowLatencyMode：{9C27891A-ED7A-40E1-88E8-B22727A024EE}
            const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
                GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

            let clsid = match codec {
                VideoCodec::H264 => CLSID_MSH264DecoderMFT,
                VideoCodec::Hevc => CLSID_CMSH265_DECODER_MFT,
            };

            let transform: IMFTransform =
                CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER).ok()?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
            }

            let input_type: IMFMediaType = MFCreateMediaType().ok()?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ok()?;
            let subtype = match codec {
                VideoCodec::H264 => MFVideoFormat_H264,
                VideoCodec::Hevc => MFVideoFormat_HEVC,
            };
            input_type.SetGUID(&MF_MT_SUBTYPE, &subtype).ok()?;
            transform.SetInputType(0, &input_type, 0).ok()?;

            let mut dec = Self {
                codec,
                transform,
                output_type_set: false,
                layout: None,
                _mf_session,
            };
            // 输入类型只有编解码器时，MFT 可能只提供不含画面尺寸的占位输出类型或暂不可枚举；
            // 此时只需设好一次占位输出类型，完整像素布局留待首个参数集触发 `MF_E_TRANSFORM_STREAM_CHANGE` 后确认。
            let _ = dec.select_output_type(false);
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Some(dec)
        }
    }

    pub(super) fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub(super) fn supports(codec: VideoCodec) -> bool {
        Self::new(codec).is_some()
    }

    /// 枚举并设置 MFT 的 NV12/IYUV 输出类型。
    /// `require_layout = false` 用于首帧前建立占位输出类型（设好一次即停止，不反复覆盖）；
    /// `require_layout = true` 用于 `MF_E_TRANSFORM_STREAM_CHANGE` 后确认完整尺寸与行距。
    fn select_output_type(&mut self, require_layout: bool) -> bool {
        self.layout = None;
        let mut idx = 0u32;
        loop {
            // SAFETY: `self.transform` 为有效 `IMFTransform` COM 实例，枚举第 `idx` 个可用输出类型。
            let Ok(out_type) = (unsafe { self.transform.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            idx += 1;
            // SAFETY: `out_type` 为刚获取的有效 `IMFMediaType` COM 引用。
            let Ok(sub) = (unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) }) else {
                continue;
            };
            if sub == MFVideoFormat_IYUV || sub == MFVideoFormat_NV12 {
                // SAFETY: `self.transform` 与 `out_type` 均为有效 COM 对象，设置输出流媒体类型。
                let set_ok = unsafe { self.transform.SetOutputType(0, &out_type, 0) }.is_ok();
                if set_ok {
                    self.output_type_set = true;
                    // SAFETY: 设置输出类型成功后只读查询当前生效的输出 `IMFMediaType`。
                    let current =
                        unsafe { self.transform.GetOutputCurrentType(0) }.unwrap_or(out_type);
                    if let Some(layout) = output_layout(&current, sub == MFVideoFormat_NV12) {
                        self.layout = Some(layout);
                        return true;
                    }
                    if !require_layout {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 仅只读查询当前生效的 `IMFMediaType` 以刷新像素布局，绝不修改已设置的输出格式。
    fn refresh_current_layout(&mut self) -> Option<&MfLayout> {
        if self.layout.is_none() {
            // SAFETY: `self.transform` 为有效 `IMFTransform` COM 实例，仅只读查询当前输出媒体类型。
            let current = unsafe { self.transform.GetOutputCurrentType(0) }.ok()?;
            // SAFETY: `current` 为刚获取的有效 `IMFMediaType` COM 引用。
            let sub = unsafe { current.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
            let nv12 = if sub == MFVideoFormat_NV12 {
                true
            } else if sub == MFVideoFormat_IYUV {
                false
            } else {
                return None;
            };
            self.layout = output_layout(&current, nv12);
        }
        self.layout.as_ref()
    }

    pub(super) fn decode_opts_status(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> MfDecodeStatus {
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            MFCreateMemoryBuffer, MFCreateSample, MFT_OUTPUT_DATA_BUFFER,
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_TRANSFORM_NEED_MORE_INPUT,
            MF_E_TRANSFORM_STREAM_CHANGE, MF_E_TRANSFORM_TYPE_NOT_SET,
        };

        if annex_b.is_empty() {
            return MfDecodeStatus::Ok;
        }
        let failure_status = |has_layout: bool| {
            if has_layout {
                MfDecodeStatus::FrameError
            } else {
                MfDecodeStatus::SessionFailed
            }
        };

        // SAFETY: `self.transform` 由 `self` 独占且有效；输入缓冲区按 `annex_b.len()` 精确分配、加锁拷贝后立即解锁，
        // `ManuallyDrop` 持有的输出 COM 样本在同轮迭代通过 `ManuallyDrop::take` 回收所有权。
        unsafe {
            let Ok(len) = u32::try_from(annex_b.len()) else {
                return MfDecodeStatus::FrameError;
            };
            let Ok(in_buf) = MFCreateMemoryBuffer(len) else {
                return MfDecodeStatus::FrameError;
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            if in_buf.Lock(&mut ptr, None, None).is_err() {
                return MfDecodeStatus::FrameError;
            }
            if ptr.is_null() {
                let _ = in_buf.Unlock();
                return MfDecodeStatus::FrameError;
            }
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            if in_buf.Unlock().is_err() || in_buf.SetCurrentLength(len).is_err() {
                return MfDecodeStatus::FrameError;
            }
            let Ok(in_sample) = MFCreateSample() else {
                return MfDecodeStatus::FrameError;
            };
            if in_sample.AddBuffer(&in_buf).is_err() {
                return MfDecodeStatus::FrameError;
            }
            if let Err(err) = self.transform.ProcessInput(0, &in_sample, 0) {
                if err.code() == MF_E_TRANSFORM_TYPE_NOT_SET
                    || (!self.output_type_set && self.layout.is_none())
                {
                    return MfDecodeStatus::SessionFailed;
                }
                return MfDecodeStatus::FrameError;
            }

            // 仅在构造阶段尚未设置过任何输出类型时，送入首个访问单元后再尝试一次初始输出设置；
            // 已设过输出类型时交由 `ProcessOutput` 触发 `MF_E_TRANSFORM_STREAM_CHANGE`，避免覆盖状态。
            if !self.output_type_set {
                let _ = self.select_output_type(false);
            }

            let mut stream_changes = 0u8;
            loop {
                let Ok(stream_info) = self.transform.GetOutputStreamInfo(0) else {
                    return failure_status(self.layout.is_some());
                };
                let provides_samples =
                    (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

                let out_sample = if !provides_samples {
                    let alloc_size = stream_info
                        .cbSize
                        .max(self.layout.as_ref().map_or(0, MfLayout::buffer_size));
                    let Ok(buf) = MFCreateMemoryBuffer(alloc_size) else {
                        return failure_status(self.layout.is_some());
                    };
                    let Ok(samp) = MFCreateSample() else {
                        return failure_status(self.layout.is_some());
                    };
                    if samp.AddBuffer(&buf).is_err() {
                        return failure_status(self.layout.is_some());
                    }
                    Some(samp)
                } else {
                    None
                };

                let mut output_buffer = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(out_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self
                    .transform
                    .ProcessOutput(0, &mut output_buffer, &mut status);

                let sample_opt = ManuallyDrop::take(&mut output_buffer[0].pSample);
                let _events_opt = ManuallyDrop::take(&mut output_buffer[0].pEvents);

                if let Err(err) = res {
                    if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                        stream_changes = stream_changes.saturating_add(1);
                        if stream_changes > 4 || !self.select_output_type(true) {
                            return MfDecodeStatus::SessionFailed;
                        }
                        continue;
                    }
                    if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                        break;
                    }
                    // 其他 HRESULT 表示当前访问单元无法继续取出输出；若尚未成功建立输出布局，
                    // 上报会话级失败以便切换回退解码器，否则交由上层重新请求关键帧。
                    return failure_status(self.layout.is_some());
                }

                if let Some(sample) = sample_opt.filter(|_| emit_yuv) {
                    let Some(layout) = self.refresh_current_layout() else {
                        return MfDecodeStatus::SessionFailed;
                    };
                    let Some(frame) = copy_sample(&sample, layout) else {
                        return MfDecodeStatus::FrameError;
                    };
                    out.push(frame);
                }
            }
            MfDecodeStatus::Ok
        }
    }
}
