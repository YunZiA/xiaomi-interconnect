//! Windows Media Foundation 原生解码后端。

use super::{DecodedYuvFrame, VideoCodec};

#[cfg(target_os = "windows")]
pub struct WindowsMfDecoder {
    transform: windows::Win32::Media::MediaFoundation::IMFTransform,
    out_width: u32,
    out_height: u32,
    out_is_nv12: bool,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WindowsMfDecoder {}

#[cfg(target_os = "windows")]
impl WindowsMfDecoder {
    pub fn new(codec: VideoCodec) -> Option<Self> {
        use windows::core::GUID;
        use windows::Win32::Media::MediaFoundation::{
            CLSID_MSH264DecoderMFT, IMFMediaType, IMFTransform, MFCreateMediaType,
            MFMediaType_Video, MFStartup, MFVideoFormat_H264, MFVideoFormat_HEVC,
            MFVideoFormat_IYUV, MFVideoFormat_NV12, MFSTARTUP_NOSOCKET,
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MF_API_VERSION,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup((2 << 16) | MF_API_VERSION, MFSTARTUP_NOSOCKET).ok()?;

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
                transform,
                out_width: 1080,
                out_height: 2400,
                out_is_nv12: true,
            };
            let _ = dec.negotiate_output_type();
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            let _ = (MFVideoFormat_IYUV, MFVideoFormat_NV12);
            Some(dec)
        }
    }

    unsafe fn negotiate_output_type(&mut self) -> Option<()> {
        use windows::Win32::Media::MediaFoundation::{
            MFVideoFormat_IYUV, MFVideoFormat_NV12, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
        };

        let mut idx = 0u32;
        while let Ok(out_type) = unsafe { self.transform.GetOutputAvailableType(0, idx) } {
            idx += 1;
            if let Ok(sub) = unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) } {
                if sub == MFVideoFormat_IYUV || sub == MFVideoFormat_NV12 {
                    if unsafe { self.transform.SetOutputType(0, &out_type, 0) }.is_ok() {
                        self.out_is_nv12 = sub == MFVideoFormat_NV12;
                        if let Ok(packed_size) = unsafe { out_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
                            let w = (packed_size >> 32) as u32;
                            let h = (packed_size & 0xFFFF_FFFF) as u32;
                            if w > 0 && h > 0 {
                                self.out_width = w;
                                self.out_height = h;
                            }
                        }
                        return Some(());
                    }
                }
            }
        }
        None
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
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaBuffer, IMFSample, MFCreateMemoryBuffer, MFCreateSample,
            MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
            MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        };

        if annex_b.is_empty() {
            return true;
        }
        unsafe {
            let Ok(in_buf): Result<IMFMediaBuffer, _> = MFCreateMemoryBuffer(annex_b.len() as u32)
            else {
                return false;
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            if in_buf.Lock(&mut ptr, None, None).is_ok() && !ptr.is_null() {
                std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
                let _ = in_buf.Unlock();
                let _ = in_buf.SetCurrentLength(annex_b.len() as u32);
            }
            let Ok(in_sample): Result<IMFSample, _> = MFCreateSample() else {
                return false;
            };
            let _ = in_sample.AddBuffer(&in_buf);
            if self.transform.ProcessInput(0, &in_sample, 0).is_err() {
                return false;
            }

            loop {
                let Ok(stream_info) = self.transform.GetOutputStreamInfo(0) else {
                    break;
                };
                let provides_samples =
                    (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

                let out_sample = if !provides_samples {
                    let alloc_size = stream_info
                        .cbSize
                        .max(self.out_width * self.out_height * 3 / 2)
                        .max(1080 * 2400 * 3 / 2);
                    let Ok(buf) = MFCreateMemoryBuffer(alloc_size) else {
                        break;
                    };
                    let Ok(samp) = MFCreateSample() else {
                        break;
                    };
                    let _ = samp.AddBuffer(&buf);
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
                        let _ = self.negotiate_output_type();
                        continue;
                    }
                    if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                        break;
                    }
                    break;
                }

                if let Some(sample) = sample_opt.filter(|_| emit_yuv) {
                    if let Ok(contig) = sample.ConvertToContiguousBuffer() {
                        let mut raw_ptr: *mut u8 = std::ptr::null_mut();
                        let mut cur_len: u32 = 0;
                        if contig.Lock(&mut raw_ptr, None, Some(&mut cur_len)).is_ok()
                            && !raw_ptr.is_null()
                        {
                            let w = (self.out_width & !1) as usize;
                            let h = (self.out_height & !1) as usize;
                            let expected = w * h * 3 / 2;
                            if w > 0 && h > 0 && (cur_len as usize) >= expected {
                                let slice = std::slice::from_raw_parts(raw_ptr, expected);
                                let y_plane = slice[0..w * h].to_vec();
                                let cw = w / 2;
                                let ch = h / 2;
                                let mut u_plane = vec![0u8; cw * ch];
                                let mut v_plane = vec![0u8; cw * ch];
                                if self.out_is_nv12 {
                                    let uv = &slice[w * h..expected];
                                    for i in 0..(cw * ch) {
                                        u_plane[i] = uv[i * 2];
                                        v_plane[i] = uv[i * 2 + 1];
                                    }
                                } else {
                                    u_plane.copy_from_slice(&slice[w * h..w * h + cw * ch]);
                                    v_plane.copy_from_slice(&slice[w * h + cw * ch..expected]);
                                }
                                out.push(DecodedYuvFrame {
                                    width: w as u32,
                                    height: h as u32,
                                    y_plane,
                                    u_plane,
                                    v_plane,
                                });
                            }
                            let _ = contig.Unlock();
                        }
                    }
                }
            }
            true
        }
    }
}
