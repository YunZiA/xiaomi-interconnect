//! macOS VideoToolbox 零外部依赖硬件视频解码后端（H.264 / HEVC）。
//!
//! 直接链接系统 `VideoToolbox`、`CoreMedia`、`CoreVideo` 与 `CoreFoundation` 框架：
//! 解析 Annex-B 起始码（`00 00 01` / `00 00 00 01`）并提取 H.264 SPS/PPS 或 HEVC VPS/SPS/PPS，
//! 将切片 NALU 转换为 4 字节大端长度前缀 AVCC/HVCC 载荷，同步解码为 NV12 `CVPixelBuffer`
//! 并转换为紧凑 [`DecodedYuvFrame`]（YUV420P）。

use super::{DecodedYuvFrame, VideoCodec};
use objc2::rc::autoreleasepool;
use std::ffi::{c_void, CStr};
use std::os::raw::{c_char, c_int};
use std::ptr;
use tracing::{debug, info};

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CFStringRef = *const c_void;
type CMVideoFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type VTDecodeFrameFlags = u32;
type VTDecodeInfoFlags = u32;
type CVPixelBufferLockFlags = u64;

/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`（`'420v'`，NV12 双平面）。
const K_CV_PIXEL_FORMAT_NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");
/// `kCFNumberSInt32Type` 枚举值。
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
/// `kCVPixelBufferLock_ReadOnly`。
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: CVPixelBufferLockFlags = 1;
/// `kCFStringEncodingUTF8`。
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

type VTDecompressionOutputCallback = unsafe extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: Option<VTDecompressionOutputCallback>,
    decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    static kCVImageBufferColorPrimariesKey: CFStringRef;
    static kCVImageBufferTransferFunctionKey: CFStringRef;

    fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
    fn CVBufferCopyAttachment(
        buffer: CVImageBufferRef,
        key: CFStringRef,
        attachment_mode: *mut u32,
    ) -> CFTypeRef;
    fn CVPixelBufferLockBaseAddress(
        pixel_buffer: CVPixelBufferRef,
        lock_flags: CVPixelBufferLockFlags,
    ) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(
        pixel_buffer: CVPixelBufferRef,
        unlock_flags: CVPixelBufferLockFlags,
    ) -> OSStatus;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: c_int,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: c_int,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;

    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMVideoFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: VTDecodeFrameFlags,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut VTDecodeInfoFlags,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);

    fn VTSessionSetProperty(
        session: CFTypeRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
}

/// 解析 Annex-B 字节流中的全部 NALU 切片（兼容 `00 00 01` 与 `00 00 00 01` 起始码）。
pub(crate) fn parse_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();

    let find_start_code = |buf: &[u8], mut pos: usize| -> Option<(usize, usize)> {
        while pos + 3 <= buf.len() {
            if buf[pos] == 0 && buf[pos + 1] == 0 {
                if buf[pos + 2] == 1 {
                    return Some((pos, 3));
                }
                if pos + 4 <= buf.len() && buf[pos + 2] == 0 && buf[pos + 3] == 1 {
                    return Some((pos, 4));
                }
            }
            pos += 1;
        }
        None
    };

    let Some((first_pos, first_sc_len)) = find_start_code(data, 0) else {
        if !data.is_empty() {
            nalus.push(data);
        }
        return nalus;
    };
    let mut i = first_pos + first_sc_len;

    while i < len {
        let (next_pos, next_sc_len) = match find_start_code(data, i) {
            Some(found) => found,
            None => (len, 0),
        };
        let mut end = next_pos;
        while end > i && data[end - 1] == 0 {
            end -= 1;
        }
        if end > i {
            nalus.push(&data[i..end]);
        }
        if next_sc_len == 0 {
            break;
        }
        i = next_pos + next_sc_len;
    }

    nalus
}

/// 将单个 Annex-B 访问单元拆分为参数集更新与 4 字节大端长度前缀的 AVCC/HVCC 载荷。
pub(crate) struct ParsedAccessUnit<'a> {
    pub(crate) vps: Option<&'a [u8]>,
    pub(crate) sps: Option<&'a [u8]>,
    pub(crate) pps: Option<&'a [u8]>,
    pub(crate) avcc_payload: Vec<u8>,
}

pub(crate) fn annex_b_to_avcc(codec: VideoCodec, annex_b: &[u8]) -> ParsedAccessUnit<'_> {
    let nalus = parse_annex_b_nalus(annex_b);
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let mut avcc_payload = Vec::with_capacity(annex_b.len().saturating_add(16));

    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        match codec {
            VideoCodec::H264 => {
                let nalu_type = nalu[0] & 0x1F;
                match nalu_type {
                    7 => sps = Some(nalu),
                    8 => pps = Some(nalu),
                    9 => {} // 跳过 AUD 分隔符
                    _ => {
                        avcc_payload.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                        avcc_payload.extend_from_slice(nalu);
                    }
                }
            }
            VideoCodec::Hevc => {
                let nalu_type = (nalu[0] >> 1) & 0x3F;
                match nalu_type {
                    32 => vps = Some(nalu),
                    33 => sps = Some(nalu),
                    34 => pps = Some(nalu),
                    35 => {} // 跳过 AUD 分隔符
                    _ => {
                        avcc_payload.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                        avcc_payload.extend_from_slice(nalu);
                    }
                }
            }
        }
    }

    ParsedAccessUnit {
        vps,
        sps,
        pps,
        avcc_payload,
    }
}

/// 读取 `CVImageBuffer` 的指定字符串附件并释放临时 `CFTypeRef`。
unsafe fn copy_cv_attachment_string(
    image_buffer: CVImageBufferRef,
    key: CFStringRef,
) -> Option<String> {
    let val = unsafe { CVBufferCopyAttachment(image_buffer, key, ptr::null_mut()) };
    if val.is_null() {
        return None;
    }
    let result = if unsafe { CFGetTypeID(val) == CFStringGetTypeID() } {
        let mut buf = [0 as c_char; 128];
        let ok = unsafe {
            CFStringGetCString(
                val,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok != 0 {
            unsafe { CStr::from_ptr(buf.as_ptr()) }
                .to_str()
                .ok()
                .map(str::to_owned)
        } else {
            None
        }
    } else {
        None
    };
    unsafe { CFRelease(val) };
    result
}

fn format_fourcc(code: u32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{code:08x}")
    }
}

/// 同步解码回调上下文，仅在 `VTDecompressionSessionDecodeFrame` 调用栈期间有效。
struct DecodeCallbackContext<'a> {
    emit_yuv: bool,
    color_metadata_logged: &'a mut bool,
    out: &'a mut Vec<DecodedYuvFrame>,
}

unsafe extern "C" fn vt_decompression_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: VTDecodeInfoFlags,
    image_buffer: CVImageBufferRef,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || source_frame_ref_con.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(source_frame_ref_con as *mut DecodeCallbackContext<'_>) };
    if !*ctx.color_metadata_logged {
        *ctx.color_metadata_logged = true;
        let pixel_format = unsafe { CVPixelBufferGetPixelFormatType(image_buffer) };
        let ycbcr_matrix =
            unsafe { copy_cv_attachment_string(image_buffer, kCVImageBufferYCbCrMatrixKey) };
        let color_primaries =
            unsafe { copy_cv_attachment_string(image_buffer, kCVImageBufferColorPrimariesKey) };
        let transfer_function =
            unsafe { copy_cv_attachment_string(image_buffer, kCVImageBufferTransferFunctionKey) };
        info!(
            fourcc = %format_fourcc(pixel_format),
            ?ycbcr_matrix,
            ?color_primaries,
            ?transfer_function,
            "VideoToolbox 解码会话首个 CVPixelBuffer 色彩元数据"
        );
    }
    if !ctx.emit_yuv {
        return;
    }

    if unsafe { CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) } != 0
    {
        return;
    }

    let width = unsafe { CVPixelBufferGetWidth(image_buffer) };
    let height = unsafe { CVPixelBufferGetHeight(image_buffer) };
    let y_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0) as *const u8 };
    let y_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0) };
    let uv_ptr = unsafe { CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1) as *const u8 };
    let uv_stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1) };

    if let Some(frame) =
        unsafe { nv12_planes_to_yuv420p(width, height, y_ptr, y_stride, uv_ptr, uv_stride) }
    {
        ctx.out.push(frame);
    }

    unsafe {
        let _ = CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
}

unsafe fn nv12_planes_to_yuv420p(
    width: usize,
    height: usize,
    y_ptr: *const u8,
    y_stride: usize,
    uv_ptr: *const u8,
    uv_stride: usize,
) -> Option<DecodedYuvFrame> {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 || y_ptr.is_null() || uv_ptr.is_null() || y_stride < w || uv_stride < w {
        return None;
    }
    let cw = w / 2;
    let ch = h / 2;

    let mut y_plane = vec![0u8; w * h];
    for row in 0..h {
        let src = unsafe { std::slice::from_raw_parts(y_ptr.add(row * y_stride), w) };
        y_plane[row * w..(row + 1) * w].copy_from_slice(src);
    }

    let mut u_plane = vec![128u8; cw * ch];
    let mut v_plane = vec![128u8; cw * ch];
    for row in 0..ch {
        let src = unsafe { std::slice::from_raw_parts(uv_ptr.add(row * uv_stride), cw * 2) };
        let u_row = &mut u_plane[row * cw..(row + 1) * cw];
        let v_row = &mut v_plane[row * cw..(row + 1) * cw];
        for i in 0..cw {
            u_row[i] = src[i * 2];
            v_row[i] = src[i * 2 + 1];
        }
    }

    Some(DecodedYuvFrame {
        width: w as u32,
        height: h as u32,
        y_plane,
        u_plane,
        v_plane,
    })
}

/// VideoToolbox 单次解码状态，用于区分参数集尚未齐备与硬件会话创建失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VideoToolboxDecodeStatus {
    Ok,
    WaitingForParameterSets,
    SessionInitFailed,
    FrameError,
}

/// 基于 macOS VideoToolbox 的低延迟硬件视频解码器。
pub struct VideoToolboxDecoder {
    codec: VideoCodec,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    format_desc: CMVideoFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    color_metadata_logged: bool,
    #[cfg(test)]
    force_session_init_fail: bool,
}

unsafe impl Send for VideoToolboxDecoder {}

impl VideoToolboxDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        Some(Self {
            codec,
            vps: None,
            sps: None,
            pps: None,
            format_desc: ptr::null(),
            session: ptr::null_mut(),
            color_metadata_logged: false,
            #[cfg(test)]
            force_session_init_fail: false,
        })
    }

    pub(super) fn codec(&self) -> VideoCodec {
        self.codec
    }

    #[cfg(test)]
    pub(super) fn set_force_session_init_fail_for_test(&mut self, fail: bool) {
        self.force_session_init_fail = fail;
    }

    fn destroy_session(&mut self) {
        autoreleasepool(|_| unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
                self.session = ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc as CFTypeRef);
                self.format_desc = ptr::null();
            }
        });
    }

    fn rebuild_session(&mut self) -> bool {
        #[cfg(test)]
        if self.force_session_init_fail {
            return false;
        }
        autoreleasepool(|_| self.rebuild_session_inner())
    }

    fn rebuild_session_inner(&mut self) -> bool {
        self.destroy_session();

        let mut format_desc: CMVideoFormatDescriptionRef = ptr::null();
        let fmt_status = match self.codec {
            VideoCodec::H264 => {
                let (Some(sps), Some(pps)) = (self.sps.as_ref(), self.pps.as_ref()) else {
                    return false;
                };
                let ptrs = [sps.as_ptr(), pps.as_ptr()];
                let sizes = [sps.len(), pps.len()];
                unsafe {
                    CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        kCFAllocatorDefault,
                        2,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        &mut format_desc,
                    )
                }
            }
            VideoCodec::Hevc => {
                let (Some(vps), Some(sps), Some(pps)) =
                    (self.vps.as_ref(), self.sps.as_ref(), self.pps.as_ref())
                else {
                    return false;
                };
                let ptrs = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
                let sizes = [vps.len(), sps.len(), pps.len()];
                unsafe {
                    CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        kCFAllocatorDefault,
                        3,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        ptr::null(),
                        &mut format_desc,
                    )
                }
            }
        };

        if fmt_status != 0 || format_desc.is_null() {
            debug!(
                status = fmt_status,
                codec = ?self.codec,
                "VideoToolbox 创建 CMVideoFormatDescription 失败"
            );
            return false;
        }

        let pixel_format_i32 = K_CV_PIXEL_FORMAT_NV12_VIDEO_RANGE as i32;
        let pixel_format_num = unsafe {
            CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                (&pixel_format_i32 as *const i32).cast(),
            )
        };
        if pixel_format_num.is_null() {
            unsafe { CFRelease(format_desc as CFTypeRef) };
            return false;
        }

        let keys = [unsafe { kCVPixelBufferPixelFormatTypeKey as *const c_void }];
        let values = [pixel_format_num as *const c_void];
        let dest_attrs = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            )
        };
        unsafe { CFRelease(pixel_format_num as CFTypeRef) };
        if dest_attrs.is_null() {
            unsafe { CFRelease(format_desc as CFTypeRef) };
            return false;
        }

        let callback_record = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: Some(vt_decompression_output_callback),
            decompression_output_ref_con: ptr::null_mut(),
        };

        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        let create_status = unsafe {
            VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                format_desc,
                ptr::null(),
                dest_attrs,
                &callback_record,
                &mut session,
            )
        };
        unsafe { CFRelease(dest_attrs as CFTypeRef) };

        if create_status != 0 || session.is_null() {
            debug!(
                status = create_status,
                codec = ?self.codec,
                "VideoToolbox 创建 VTDecompressionSession 失败"
            );
            unsafe { CFRelease(format_desc as CFTypeRef) };
            return false;
        }

        // 开启实时低延迟模式。
        unsafe {
            let _ = VTSessionSetProperty(
                session as CFTypeRef,
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );
        }

        self.format_desc = format_desc;
        self.session = session;
        self.color_metadata_logged = false;
        true
    }

    pub fn decode_opts(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> bool {
        matches!(
            self.decode_opts_status(annex_b, emit_yuv, out),
            VideoToolboxDecodeStatus::Ok
        )
    }

    /// 执行单帧解码并返回细分状态，便于上层在硬件会话创建失败时立即回退软件解码器。
    pub(super) fn decode_opts_status(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> VideoToolboxDecodeStatus {
        // 裸 `std::thread` 无默认 ObjC autoreleasepool，每帧包裹以立即回收 VideoToolbox 内部临时对象。
        autoreleasepool(|_| self.decode_opts_inner(annex_b, emit_yuv, out))
    }

    fn decode_opts_inner(
        &mut self,
        annex_b: &[u8],
        emit_yuv: bool,
        out: &mut Vec<DecodedYuvFrame>,
    ) -> VideoToolboxDecodeStatus {
        if annex_b.is_empty() {
            return VideoToolboxDecodeStatus::Ok;
        }
        let parsed = annex_b_to_avcc(self.codec, annex_b);

        let mut params_changed = false;
        if let Some(vps) = parsed.vps {
            if self.vps.as_deref() != Some(vps) {
                self.vps = Some(vps.to_vec());
                params_changed = true;
            }
        }
        if let Some(sps) = parsed.sps {
            if self.sps.as_deref() != Some(sps) {
                self.sps = Some(sps.to_vec());
                params_changed = true;
            }
        }
        if let Some(pps) = parsed.pps {
            if self.pps.as_deref() != Some(pps) {
                self.pps = Some(pps.to_vec());
                params_changed = true;
            }
        }

        let has_required_params = match self.codec {
            VideoCodec::H264 => self.sps.is_some() && self.pps.is_some(),
            VideoCodec::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
        };

        if !has_required_params {
            if self.session.is_null() || self.format_desc.is_null() {
                return VideoToolboxDecodeStatus::WaitingForParameterSets;
            }
        } else if (params_changed || self.session.is_null()) && !self.rebuild_session() {
            return VideoToolboxDecodeStatus::SessionInitFailed;
        }

        if parsed.avcc_payload.is_empty() {
            return VideoToolboxDecodeStatus::Ok;
        }
        if self.session.is_null() || self.format_desc.is_null() {
            return VideoToolboxDecodeStatus::SessionInitFailed;
        }

        let mut avcc = parsed.avcc_payload;
        let payload_len = avcc.len();
        let mut block_buf: CMBlockBufferRef = ptr::null_mut();
        let block_status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                avcc.as_mut_ptr().cast(),
                payload_len,
                kCFAllocatorNull,
                ptr::null(),
                0,
                payload_len,
                0,
                &mut block_buf,
            )
        };
        if block_status != 0 || block_buf.is_null() {
            return VideoToolboxDecodeStatus::FrameError;
        }

        let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
        let sample_status = unsafe {
            CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block_buf,
                self.format_desc,
                1,
                0,
                ptr::null(),
                1,
                &payload_len,
                &mut sample_buf,
            )
        };
        if sample_status != 0 || sample_buf.is_null() {
            unsafe { CFRelease(block_buf as CFTypeRef) };
            return VideoToolboxDecodeStatus::FrameError;
        }

        let mut callback_ctx = DecodeCallbackContext {
            emit_yuv,
            color_metadata_logged: &mut self.color_metadata_logged,
            out,
        };
        let mut info_flags: VTDecodeInfoFlags = 0;
        // `decode_flags = 0` 表示同步解码：回调在函数返回前完成执行。
        let decode_status = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session,
                sample_buf,
                0,
                (&mut callback_ctx as *mut DecodeCallbackContext<'_>).cast(),
                &mut info_flags,
            )
        };

        unsafe {
            CFRelease(sample_buf as CFTypeRef);
            CFRelease(block_buf as CFTypeRef);
        }

        if decode_status != 0 {
            debug!(
                status = decode_status,
                info_flags,
                "VideoToolbox 解码单帧失败"
            );
            return VideoToolboxDecodeStatus::FrameError;
        }
        VideoToolboxDecodeStatus::Ok
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_annex_b_start_codes_and_converts_h264_to_avcc() {
        let mut stream = Vec::new();
        // 4 字节起始码 + H.264 SPS (type = 7)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E]);
        // 3 字节起始码 + H.264 PPS (type = 8)
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80]);
        // 4 字节起始码 + AUD (type = 9，应过滤)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0x10]);
        // 4 字节起始码 + IDR Slice (type = 5)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0]);

        let nalus = parse_annex_b_nalus(&stream);
        assert_eq!(nalus.len(), 4);

        let parsed = annex_b_to_avcc(VideoCodec::H264, &stream);
        assert_eq!(parsed.sps, Some(&[0x67, 0x42, 0x00, 0x1E][..]));
        assert_eq!(parsed.pps, Some(&[0x68, 0xCE, 0x3C, 0x80][..]));
        assert_eq!(
            parsed.avcc_payload,
            vec![0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0xA0]
        );
    }

    #[test]
    fn converts_hevc_parameter_sets_and_slice_to_hvcc() {
        let mut stream = Vec::new();
        // HEVC VPS (type = 32 -> 0x40)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C]);
        // HEVC SPS (type = 33 -> 0x42)
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x42, 0x01, 0x01]);
        // HEVC PPS (type = 34 -> 0x44)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1]);
        // HEVC IDR_W_RADL (type = 19 -> 0x26)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x01]);

        let parsed = annex_b_to_avcc(VideoCodec::Hevc, &stream);
        assert_eq!(parsed.vps, Some(&[0x40, 0x01, 0x0C][..]));
        assert_eq!(parsed.sps, Some(&[0x42, 0x01, 0x01][..]));
        assert_eq!(parsed.pps, Some(&[0x44, 0x01, 0xC1][..]));
        assert_eq!(
            parsed.avcc_payload,
            vec![0x00, 0x00, 0x00, 0x04, 0x26, 0x01, 0xAF, 0x01]
        );
    }

    #[test]
    fn videotoolbox_decodes_h264_idr_frame_to_yuv420p_when_ffmpeg_available() {
        let Ok(output) = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
        else {
            return;
        };
        if !output.status.success() || output.stdout.is_empty() {
            return;
        }

        let mut dec = VideoToolboxDecoder::new(VideoCodec::H264).expect("videotoolbox init");
        let mut skipped = Vec::new();
        assert!(dec.decode_opts(&output.stdout, false, &mut skipped));
        assert!(skipped.is_empty(), "emit_yuv = false 不应拷贝输出帧");

        let mut frames = Vec::new();
        assert!(dec.decode_opts(&output.stdout, true, &mut frames));
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f.width, 64);
        assert_eq!(f.height, 64);
        assert_eq!(f.y_plane.len(), 64 * 64);
        assert_eq!(f.u_plane.len(), 32 * 32);
        assert_eq!(f.v_plane.len(), 32 * 32);
    }

    #[test]
    fn videotoolbox_repeated_decode_on_raw_thread_succeeds() {
        let Ok(output) = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=256x256:rate=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
        else {
            return;
        };
        if !output.status.success() || output.stdout.is_empty() {
            return;
        }
        let idr = output.stdout;

        std::thread::spawn(move || {
            let mut dec = VideoToolboxDecoder::new(VideoCodec::H264).expect("videotoolbox init");
            let mut frames = Vec::with_capacity(2);
            for _ in 0..120 {
                frames.clear();
                assert!(dec.decode_opts(&idr, true, &mut frames));
                assert_eq!(frames.len(), 1);
                assert_eq!(frames[0].width, 256);
                assert_eq!(frames[0].height, 256);
                assert_eq!(frames[0].y_plane.len(), 256 * 256);
                assert_eq!(frames[0].u_plane.len(), 128 * 128);
                assert_eq!(frames[0].v_plane.len(), 128 * 128);
            }
        })
        .join()
        .expect("裸线程连续 120 次 VideoToolbox 解码应成功完成");
    }

    #[test]
    fn decode_opts_status_distinguishes_waiting_params_from_session_init_failure() {
        let mut dec = VideoToolboxDecoder::new(VideoCodec::H264).expect("videotoolbox init");
        let mut frames = Vec::new();

        // 仅收到 SPS 缺少 PPS 时，应报告 WaitingForParameterSets，而非 SessionInitFailed。
        let sps_only = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E];
        assert_eq!(
            dec.decode_opts_status(&sps_only, true, &mut frames),
            VideoToolboxDecodeStatus::WaitingForParameterSets
        );

        // 尚未凑齐参数集前收到切片，同样应报告 WaitingForParameterSets。
        let slice_only = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0];
        assert_eq!(
            dec.decode_opts_status(&slice_only, true, &mut frames),
            VideoToolboxDecodeStatus::WaitingForParameterSets
        );

        // 补齐损坏的 PPS 后触发 rebuild_session 失败，应报告 SessionInitFailed。
        let malformed_pps = [0x00, 0x00, 0x00, 0x01, 0x68, 0xFF, 0xFF];
        assert_eq!(
            dec.decode_opts_status(&malformed_pps, true, &mut frames),
            VideoToolboxDecodeStatus::SessionInitFailed
        );
    }
}
