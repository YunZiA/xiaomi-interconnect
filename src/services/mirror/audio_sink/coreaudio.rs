//! macOS AudioToolbox（CoreAudio）零外部依赖 AAC 解码与低延迟声卡输出。
//!
//! - [`CoreAudioAacDecoder`]：使用 `AudioConverterNew` + `AudioConverterFillComplexBuffer`
//!   在内存中将剥离 ADTS 头后的 AAC-LC 原始帧解码为立体声 S16LE PCM，随采样率/声道变化自动重建。
//! - [`CoreAudioOutputSink`]：使用 `AudioQueueNewOutput` + 6 块低延迟环形缓冲直接输出至系统默认声卡，
//!   回调自动归还空闲缓冲，满时有界等待避免堆积高延迟。

use super::split_adts_frames;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::debug;

type OSStatus = i32;
type AudioConverterRef = *mut c_void;
type AudioQueueRef = *mut c_void;

/// `kAudioFormatLinearPCM` (`'lpcm'`)。
const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatMPEG4AAC` (`'aac '`)。
const K_AUDIO_FORMAT_MPEG4_AAC: u32 = u32::from_be_bytes(*b"aac ");
/// `kLinearPCMFormatFlagIsSignedInteger`。
const K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
/// `kLinearPCMFormatFlagIsPacked`。
const K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
/// `kMPEG4Object_AAC_LC`。
const K_MPEG4_OBJECT_AAC_LC: u32 = 2;
/// `AudioConverterFillComplexBuffer` 输入回调耗尽当前单帧时的哨兵返回码。
const NO_MORE_INPUT_DATA_STATUS: OSStatus = 0x6E6F_6461; // 'noda'

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AudioStreamBasicDescription {
    m_sample_rate: f64,
    m_format_id: u32,
    m_format_flags: u32,
    m_bytes_per_packet: u32,
    m_frames_per_packet: u32,
    m_bytes_per_frame: u32,
    m_channels_per_frame: u32,
    m_bits_per_channel: u32,
    m_reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AudioStreamPacketDescription {
    m_start_offset: i64,
    m_variable_frames_in_packet: u32,
    m_data_byte_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBufferList {
    m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

#[repr(C)]
struct AudioQueueBuffer {
    m_audio_data_bytes_capacity: u32,
    m_audio_data: *mut c_void,
    m_audio_data_byte_size: u32,
    m_user_data: *mut c_void,
    m_packet_description_capacity: u32,
    m_packet_descriptions: *mut AudioStreamPacketDescription,
    m_packet_description_count: u32,
}

type AudioQueueBufferRef = *mut AudioQueueBuffer;

type AudioConverterComplexInputDataProc = unsafe extern "C" fn(
    in_audio_converter: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList,
    out_data_packet_description: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> OSStatus;

type AudioQueueOutputCallback = unsafe extern "C" fn(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buffer: AudioQueueBufferRef,
);

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioConverterNew(
        in_source_format: *const AudioStreamBasicDescription,
        in_destination_format: *const AudioStreamBasicDescription,
        out_audio_converter: *mut AudioConverterRef,
    ) -> OSStatus;
    fn AudioConverterDispose(in_audio_converter: AudioConverterRef) -> OSStatus;
    fn AudioConverterFillComplexBuffer(
        in_audio_converter: AudioConverterRef,
        in_input_data_proc: AudioConverterComplexInputDataProc,
        in_input_data_proc_user_data: *mut c_void,
        io_output_data_packet_size: *mut u32,
        out_output_data: *mut AudioBufferList,
        out_packet_description: *mut AudioStreamPacketDescription,
    ) -> OSStatus;

    fn AudioQueueNewOutput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: AudioQueueOutputCallback,
        in_user_data: *mut c_void,
        in_callback_run_loop: *const c_void,
        in_callback_run_loop_mode: *const c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueAllocateBuffer(
        in_aq: AudioQueueRef,
        in_buffer_byte_size: u32,
        out_buffer: *mut AudioQueueBufferRef,
    ) -> OSStatus;
    fn AudioQueueEnqueueBuffer(
        in_aq: AudioQueueRef,
        in_buffer: AudioQueueBufferRef,
        in_num_packet_descs: u32,
        in_packet_descs: *const AudioStreamPacketDescription,
    ) -> OSStatus;
    fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
    fn AudioQueueReset(in_aq: AudioQueueRef) -> OSStatus;
    fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
}

fn s16le_stereo_asbd(sample_rate: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        m_sample_rate: sample_rate as f64,
        m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        m_format_flags: K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER
            | K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED,
        m_bytes_per_packet: 4,
        m_frames_per_packet: 1,
        m_bytes_per_frame: 4,
        m_channels_per_frame: 2,
        m_bits_per_channel: 16,
        m_reserved: 0,
    }
}

fn aac_lc_asbd(sample_rate: u32, channels: u8) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        m_sample_rate: sample_rate as f64,
        m_format_id: K_AUDIO_FORMAT_MPEG4_AAC,
        m_format_flags: K_MPEG4_OBJECT_AAC_LC,
        m_bytes_per_packet: 0,
        m_frames_per_packet: 1024,
        m_bytes_per_frame: 0,
        m_channels_per_frame: u32::from(channels.max(1)),
        m_bits_per_channel: 0,
        m_reserved: 0,
    }
}

/// 剥离单个 ADTS 帧头部，返回裸 AAC 负载切片。
pub(crate) fn strip_adts_header<'a>(header_len: usize, frame: &'a [u8]) -> Option<&'a [u8]> {
    if header_len >= frame.len() {
        return None;
    }
    Some(&frame[header_len..])
}

struct AacInputPacketContext {
    data: *const u8,
    len: u32,
    channels: u32,
    consumed: bool,
    packet_desc: AudioStreamPacketDescription,
}

unsafe extern "C" fn aac_input_data_proc(
    _in_audio_converter: AudioConverterRef,
    io_number_data_packets: *mut u32,
    io_data: *mut AudioBufferList,
    out_data_packet_description: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> OSStatus {
    if in_user_data.is_null() || io_number_data_packets.is_null() || io_data.is_null() {
        return NO_MORE_INPUT_DATA_STATUS;
    }
    // SAFETY: `in_user_data` 由 `decode_adts_packet` 同步传入栈上 `AacInputPacketContext` 指针，
    // 仅在单次 `AudioConverterFillComplexBuffer` 同步调用栈期间借用且已校验非空。
    let ctx = unsafe { &mut *(in_user_data as *mut AacInputPacketContext) };
    if ctx.consumed {
        // SAFETY: `io_number_data_packets` 与 `io_data` 由 CoreAudio 提供且已校验非空，指向可写缓冲列表。
        unsafe {
            *io_number_data_packets = 0;
            (*io_data).m_buffers[0].m_data = ptr::null_mut();
            (*io_data).m_buffers[0].m_data_byte_size = 0;
        }
        return NO_MORE_INPUT_DATA_STATUS;
    }
    ctx.consumed = true;
    // SAFETY: `io_number_data_packets`、`io_data` 已校验非空；`ctx.data` 指向仍在当前调用栈存活的裸 AAC 切片，
    // CoreAudio 仅只读消费；`out_data_packet_description` 非空时写入指向 `ctx.packet_desc` 的有效指针。
    unsafe {
        *io_number_data_packets = 1;
        (*io_data).m_number_buffers = 1;
        (*io_data).m_buffers[0] = AudioBuffer {
            m_number_channels: ctx.channels,
            m_data_byte_size: ctx.len,
            m_data: ctx.data as *mut c_void,
        };
        if !out_data_packet_description.is_null() {
            *out_data_packet_description = &mut ctx.packet_desc;
        }
    }
    0
}

/// 基于 `AudioConverter` 的内存级低延迟 AAC-LC 解码器。
pub(super) struct CoreAudioAacDecoder {
    converter: AudioConverterRef,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `CoreAudioAacDecoder` 独占 `AudioConverterRef` 句柄，仅经由 `&mut self` 串行解码与销毁，不共享可变状态。
unsafe impl Send for CoreAudioAacDecoder {}

impl CoreAudioAacDecoder {
    pub(super) fn new() -> Option<Self> {
        let mut dec = Self {
            converter: ptr::null_mut(),
            sample_rate: 0,
            channels: 0,
        };
        // 启动时探测默认 48kHz 立体声转换器是否可用。
        if !dec.ensure_converter(48_000, 2) {
            return None;
        }
        Some(dec)
    }

    fn dispose_converter(&mut self) {
        if !self.converter.is_null() {
            // SAFETY: `self.converter` 由 `AudioConverterNew` 创建且仅在此处释放一次并立即置空。
            unsafe {
                let _ = AudioConverterDispose(self.converter);
            }
            self.converter = ptr::null_mut();
        }
    }

    fn ensure_converter(&mut self, sample_rate: u32, channels: u8) -> bool {
        let ch = channels.clamp(1, 2);
        if !self.converter.is_null() && self.sample_rate == sample_rate && self.channels == ch {
            return true;
        }
        self.dispose_converter();
        let src = aac_lc_asbd(sample_rate, ch);
        let dst = s16le_stereo_asbd(sample_rate);
        let mut converter: AudioConverterRef = ptr::null_mut();
        // SAFETY: `&src`、`&dst` 与 `&mut converter` 均为有效栈对象，符合 `AudioConverterNew` C ABI 契约。
        let status = unsafe { AudioConverterNew(&src, &dst, &mut converter) };
        if status != 0 || converter.is_null() {
            debug!(
                status,
                sample_rate,
                channels = ch,
                "AudioConverterNew 初始化 AAC 解码器失败"
            );
            return false;
        }
        self.converter = converter;
        self.sample_rate = sample_rate;
        self.channels = ch;
        true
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

        let mut last_sample_rate = None;
        let mut pcm_buf = [0u8; 1024 * 4];

        for (info, frame_bytes) in frames {
            let Some(raw_aac) = strip_adts_header(info.header_len, frame_bytes) else {
                continue;
            };
            if !self.ensure_converter(info.sample_rate, info.channels) {
                continue;
            }
            last_sample_rate = Some(info.sample_rate);

            let mut input_ctx = AacInputPacketContext {
                data: raw_aac.as_ptr(),
                len: raw_aac.len() as u32,
                channels: u32::from(self.channels),
                consumed: false,
                packet_desc: AudioStreamPacketDescription {
                    m_start_offset: 0,
                    m_variable_frames_in_packet: 0,
                    m_data_byte_size: raw_aac.len() as u32,
                },
            };

            let mut out_packets: u32 = 1024;
            let mut out_list = AudioBufferList {
                m_number_buffers: 1,
                m_buffers: [AudioBuffer {
                    m_number_channels: 2,
                    m_data_byte_size: pcm_buf.len() as u32,
                    m_data: pcm_buf.as_mut_ptr().cast(),
                }],
            };

            // SAFETY: `self.converter` 已由 `ensure_converter` 校验非空；`input_ctx` 与 `pcm_buf`
            // 在本次同步解码调用期间保持有效，输出缓冲容量精确为 `pcm_buf.len()` 字节。
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    aac_input_data_proc,
                    (&mut input_ctx as *mut AacInputPacketContext).cast(),
                    &mut out_packets,
                    &mut out_list,
                    ptr::null_mut(),
                )
            };

            if (status == 0 || status == NO_MORE_INPUT_DATA_STATUS) && out_packets > 0 {
                let byte_len = ((out_packets as usize) * 4).min(pcm_buf.len());
                out_s16le.extend_from_slice(&pcm_buf[..byte_len]);
            }
        }

        last_sample_rate
    }
}

impl Drop for CoreAudioAacDecoder {
    fn drop(&mut self) {
        self.dispose_converter();
    }
}

/// 跨线程共享的空闲 `AudioQueueBufferRef` 环形池（以 `usize` 包装避免裸指针 `!Send`）。
struct BufferPool {
    free: Mutex<VecDeque<usize>>,
    cvar: Condvar,
}

unsafe extern "C" fn audio_queue_output_callback(
    in_user_data: *mut c_void,
    _in_aq: AudioQueueRef,
    in_buffer: AudioQueueBufferRef,
) {
    if in_user_data.is_null() || in_buffer.is_null() {
        return;
    }
    // SAFETY: `in_user_data` 是 `CoreAudioOutputSink::open` 通过 `Arc::into_raw` 传入的 `BufferPool` 指针，
    // 仅在 `Drop` 中同步 `AudioQueueDispose(queue, 1)` 终止全部回调后才回收，因此回调期间始终有效且线程安全。
    let pool = unsafe { &*(in_user_data as *const BufferPool) };
    if let Ok(mut free) = pool.free.lock() {
        let addr = in_buffer as usize;
        if !free.contains(&addr) {
            free.push_back(addr);
        }
        pool.cvar.notify_one();
    }
}

/// 基于 `AudioQueue` 的低延迟立体声 S16LE 声卡输出后端（6 块环形缓冲）。
pub(super) struct CoreAudioOutputSink {
    queue: AudioQueueRef,
    pub(super) sample_rate: u32,
    pool: Arc<BufferPool>,
    callback_user_data: *const BufferPool,
    started: bool,
}

// SAFETY: `CoreAudioOutputSink` 独占 `AudioQueueRef` 控制权；回调线程仅通过 `Arc<BufferPool>` 内部互斥锁归还缓冲区，
// 且 `Drop` 先同步 `AudioQueueDispose(queue, 1)` 停止回调后再回收 `callback_user_data`。
unsafe impl Send for CoreAudioOutputSink {}

impl CoreAudioOutputSink {
    const BUFFER_COUNT: usize = 6;
    const BUFFER_CAPACITY: usize = 16 * 1024;
    const MAX_WAIT_FOR_SLOT: Duration = Duration::from_millis(30);

    pub(super) fn open(sample_rate: u32) -> Option<Self> {
        let format = s16le_stereo_asbd(sample_rate);
        let pool = Arc::new(BufferPool {
            free: Mutex::new(VecDeque::with_capacity(Self::BUFFER_COUNT)),
            cvar: Condvar::new(),
        });
        let callback_user_data = Arc::into_raw(Arc::clone(&pool));

        let mut queue: AudioQueueRef = ptr::null_mut();
        // SAFETY: `&format` 与 `&mut queue` 为有效栈指针，`callback_user_data` 持有独立 `Arc` 强引用，
        // 若创建失败会在下方立即通过 `Arc::from_raw` 回收。
        let status = unsafe {
            AudioQueueNewOutput(
                &format,
                audio_queue_output_callback,
                callback_user_data as *mut c_void,
                ptr::null(),
                ptr::null(),
                0,
                &mut queue,
            )
        };
        if status != 0 || queue.is_null() {
            debug!(status, sample_rate, "AudioQueueNewOutput 打开声卡输出失败");
            // SAFETY: `AudioQueueNewOutput` 失败未注册回调，此处唯一一次回收 `Arc::into_raw` 强引用。
            unsafe {
                let _ = Arc::from_raw(callback_user_data);
            }
            return None;
        }

        let mut allocated = Vec::with_capacity(Self::BUFFER_COUNT);
        for _ in 0..Self::BUFFER_COUNT {
            let mut buf: AudioQueueBufferRef = ptr::null_mut();
            // SAFETY: `queue` 非空有效，请求分配 `BUFFER_CAPACITY` 字节的 `AudioQueueBuffer`。
            let alloc_status =
                unsafe { AudioQueueAllocateBuffer(queue, Self::BUFFER_CAPACITY as u32, &mut buf) };
            if alloc_status != 0 || buf.is_null() {
                // SAFETY: `in_immediate = 1` 同步销毁队列及已分配缓冲并确保无回调在途，随后回收 `callback_user_data`。
                unsafe {
                    let _ = AudioQueueDispose(queue, 1);
                    let _ = Arc::from_raw(callback_user_data);
                }
                return None;
            }
            allocated.push(buf as usize);
        }

        if let Ok(mut free) = pool.free.lock() {
            free.extend(allocated);
        }

        Some(Self {
            queue,
            sample_rate,
            pool,
            callback_user_data,
            started: false,
        })
    }

    fn acquire_buffer(&self) -> Option<AudioQueueBufferRef> {
        let deadline = Instant::now() + Self::MAX_WAIT_FOR_SLOT;
        let mut free = self.pool.free.lock().ok()?;
        while free.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next_guard, _) = self.pool.cvar.wait_timeout(free, deadline - now).ok()?;
            free = next_guard;
        }
        free.pop_front().map(|addr| addr as AudioQueueBufferRef)
    }

    pub(super) fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        for chunk in pcm_s16le.chunks(Self::BUFFER_CAPACITY) {
            let Some(buf) = self.acquire_buffer() else {
                // 所有环形缓冲均在播放中且超时，丢弃本块避免累积高延迟。
                return true;
            };
            // SAFETY: `buf` 从本队列空闲池独占取出且未入队，其 `m_audio_data` 容量为 `BUFFER_CAPACITY >= chunk.len()`；
            // 拷贝并入队后所有权交还 `AudioQueue`，若入队失败则立即放回空闲池。
            unsafe {
                ptr::copy_nonoverlapping(chunk.as_ptr(), (*buf).m_audio_data.cast(), chunk.len());
                (*buf).m_audio_data_byte_size = chunk.len() as u32;
                let enq = AudioQueueEnqueueBuffer(self.queue, buf, 0, ptr::null());
                if enq != 0 {
                    if let Ok(mut free) = self.pool.free.lock() {
                        free.push_back(buf as usize);
                    }
                    return false;
                }
                if !self.started {
                    let start = AudioQueueStart(self.queue, ptr::null());
                    if start != 0 {
                        return false;
                    }
                    self.started = true;
                }
            }
        }
        true
    }

    pub(super) fn flush_immediate(&mut self) {
        // SAFETY: `self.queue` 非空且由 `self` 独占管理。
        unsafe {
            let _ = AudioQueueReset(self.queue);
        }
    }
}

impl Drop for CoreAudioOutputSink {
    fn drop(&mut self) {
        // SAFETY: 先同步停止并销毁 `AudioQueue`（`in_immediate = 1` 保证返回后不再触发任何输出回调），
        // 随后唯一一次通过 `Arc::from_raw` 回收 `callback_user_data` 强引用。
        unsafe {
            let _ = AudioQueueStop(self.queue, 1);
            // `in_immediate = 1` 同步销毁队列并保证之后不再触发任何回调。
            let _ = AudioQueueDispose(self.queue, 1);
            let _ = Arc::from_raw(self.callback_user_data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_adts_header_and_rejects_empty_payload() {
        let frame = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x7F, 0xFC, 0x21, 0x10];
        assert_eq!(strip_adts_header(7, &frame), Some(&[0x21, 0x10][..]));
        assert_eq!(strip_adts_header(9, &frame), None);
        assert_eq!(strip_adts_header(12, &frame), None);
    }

    #[test]
    fn coreaudio_aac_decoder_initializes_and_decodes_when_ffmpeg_available() {
        let mut dec = CoreAudioAacDecoder::new().expect("CoreAudio AAC 解码器应可在 macOS 初始化");

        let Ok(output) = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.1",
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-f",
                "adts",
                "pipe:1",
            ])
            .output()
        else {
            return;
        };
        if !output.status.success() || output.stdout.is_empty() {
            return;
        }

        let mut pcm = Vec::new();
        let rate = dec.decode_adts_packet(&output.stdout, &mut pcm);
        assert_eq!(rate, Some(48_000));
        assert!(!pcm.is_empty(), "应解码出非空立体声 S16LE PCM 数据");
        assert_eq!(pcm.len() % 4, 0, "立体声 S16LE 应按 4 字节对齐");
    }

    #[test]
    fn coreaudio_output_sink_lifecycle_is_safe() {
        // 无音频设备环境允许 `open` 返回 `None`；若打开成功则验证 `flush_immediate` 与 `Drop` 不崩溃。
        if let Some(mut sink) = CoreAudioOutputSink::open(48_000) {
            assert_eq!(sink.sample_rate, 48_000);
            sink.flush_immediate();
            drop(sink);
        }
    }
}
