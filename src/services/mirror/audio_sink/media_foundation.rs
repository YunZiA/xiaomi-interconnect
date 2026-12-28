//! Windows Media Foundation AAC 内存解码。

use super::{AdtsFrameInfo, f32_to_i16_le, split_adts_frames};

#[cfg(target_os = "windows")]
pub(super) struct WindowsMfAudioDecoder {
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    configured_rate: u32,
    configured_channels: u8,
    output_is_float: bool,
    output_channels: u8,
}

#[cfg(target_os = "windows")]
// SAFETY: `WindowsMfAudioDecoder` 在多线程 COM 套间（MTA）中创建并独占 `IMFTransform` 实例，
// 所有配置与解码均经由 `&mut self` 串行调用，跨线程转移所有权安全。
unsafe impl Send for WindowsMfAudioDecoder {}

#[cfg(target_os = "windows")]
impl WindowsMfAudioDecoder {
    pub(super) fn new() -> Option<Self> {
        use windows::Win32::Media::MediaFoundation::{IMFTransform, MF_VERSION, MFStartup};
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::core::GUID;

        // SAFETY: 初始化多线程 COM 套间与 Media Foundation 运行时，并按标准 AAC MFT CLSID 创建
        // 进程内 `IMFTransform` COM 实例；失败时直接返回 `None`。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if MFStartup(MF_VERSION, 0).is_err() {
                return None;
            }
            // Windows AAC 解码器的 MFT 类标识：{32D186A7-218F-4C75-8876-DD77273A8999}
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
            MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
            MFAudioFormat_AAC, MFAudioFormat_Float, MFAudioFormat_PCM, MFCreateMediaType,
            MFMediaType_Audio, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        };

        // SAFETY: `self.mft` 为构造期已校验的有效 `IMFTransform` COM 对象，所有媒体类型属性与
        // `user_data` 字节切片均满足 Media Foundation ABI 与长度边界约束。
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let Ok(in_type) = MFCreateMediaType() else {
                return false;
            };
            let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC);
            // 1 表示 ADTS 封装。
            let _ = in_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1);
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, info.sample_rate);
            let _ = in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(info.channels));

            // 构造 HEAACWAVEINFO 尾部所需的 12 字节头 + 2 字节 AudioSpecificConfig
            let asc0 = (info.profile_aot << 3) | ((info.freq_index >> 1) & 0x07);
            let asc1 = ((info.freq_index & 0x01) << 7) | ((info.channels & 0x0F) << 3);
            let mut user_data = [0u8; 14];
            user_data[0] = 1; // wPayloadType 为 1，表示 ADTS。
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
                    let bits = candidate
                        .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
                        .unwrap_or(16);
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

    pub(super) fn decode_adts_packet(
        &mut self,
        es_data: &[u8],
        out_s16le: &mut Vec<u8>,
    ) -> Option<u32> {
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
            // SAFETY: `self.mft` 有效且由 `self` 独占；输入/输出 `IMFMediaBuffer` 仅在 `Lock` 成功后
            // 按返回指针与有效字节长度读写并配对 `Unlock`，`ManuallyDrop` 持有的 COM 输出样本在同轮即回收。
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
                    let hr =
                        self.mft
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
