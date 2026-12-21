//! Linux PulseAudio / PipeWire 原生低延迟 PCM 输出。

use tracing::debug;

#[cfg(target_os = "linux")]
#[repr(C)]
struct PaSampleSpec {
    format: libc::c_int,
    rate: u32,
    channels: u8,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

#[cfg(target_os = "linux")]
pub(super) struct PulseSimpleSink {
    _lib: *mut libc::c_void,
    handle: *mut libc::c_void,
    pub(super) sample_rate: u32,
    pa_simple_write: unsafe extern "C" fn(
        *mut libc::c_void,
        *const libc::c_void,
        usize,
        *mut libc::c_int,
    ) -> libc::c_int,
    pa_simple_flush:
        Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_int) -> libc::c_int>,
    pa_simple_free: unsafe extern "C" fn(*mut libc::c_void),
}

#[cfg(target_os = "linux")]
unsafe impl Send for PulseSimpleSink {}

#[cfg(target_os = "linux")]
impl PulseSimpleSink {
    pub(super) fn open(sample_rate: u32) -> Option<Self> {
        unsafe {
            let candidates = [
                b"libpulse-simple.so.0\0".as_slice(),
                b"libpulse-simple.so\0".as_slice(),
            ];
            let mut lib = std::ptr::null_mut();
            for cand in candidates {
                let h = libc::dlopen(cand.as_ptr() as *const _, libc::RTLD_LAZY);
                if !h.is_null() {
                    lib = h;
                    break;
                }
            }
            if lib.is_null() {
                return None;
            }

            type PaSimpleNewFn = unsafe extern "C" fn(
                *const libc::c_char,
                *const libc::c_char,
                libc::c_int,
                *const libc::c_char,
                *const libc::c_char,
                *const PaSampleSpec,
                *const libc::c_void,
                *const PaBufferAttr,
                *mut libc::c_int,
            ) -> *mut libc::c_void;
            type PaSimpleWriteFn = unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_void,
                usize,
                *mut libc::c_int,
            ) -> libc::c_int;
            type PaSimpleFlushFn =
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_int) -> libc::c_int;
            type PaSimpleFreeFn = unsafe extern "C" fn(*mut libc::c_void);

            let new_sym = libc::dlsym(lib, b"pa_simple_new\0".as_ptr() as _);
            let write_sym = libc::dlsym(lib, b"pa_simple_write\0".as_ptr() as _);
            let flush_sym = libc::dlsym(lib, b"pa_simple_flush\0".as_ptr() as _);
            let free_sym = libc::dlsym(lib, b"pa_simple_free\0".as_ptr() as _);
            if new_sym.is_null() || write_sym.is_null() || free_sym.is_null() {
                return None;
            }

            let pa_simple_new: PaSimpleNewFn = std::mem::transmute(new_sym);
            let pa_simple_write: PaSimpleWriteFn = std::mem::transmute(write_sym);
            let pa_simple_flush: Option<PaSimpleFlushFn> = if flush_sym.is_null() {
                None
            } else {
                Some(std::mem::transmute(flush_sym))
            };
            let pa_simple_free: PaSimpleFreeFn = std::mem::transmute(free_sym);

            // PA_SAMPLE_S16LE = 3, PA_STREAM_PLAYBACK = 1
            let spec = PaSampleSpec {
                format: 3,
                rate: sample_rate,
                channels: 2,
            };
            let bytes_per_sec = sample_rate.saturating_mul(4);
            let attr = PaBufferAttr {
                maxlength: bytes_per_sec / 8, // 约 125ms 服务端硬上限
                tlength: bytes_per_sec / 40,  // 约 25ms 低延迟目标缓冲
                prebuf: bytes_per_sec / 100,  // 约 10ms 预缓冲即可起播
                minreq: u32::MAX,
                fragsize: u32::MAX,
            };
            let mut err: libc::c_int = 0;
            let handle = pa_simple_new(
                std::ptr::null(),
                b"Xiaomi Interconnect\0".as_ptr() as _,
                1,
                std::ptr::null(),
                b"Screen Mirror Audio\0".as_ptr() as _,
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            );
            if handle.is_null() {
                debug!(err, "pa_simple_new failed");
                return None;
            }

            Some(Self {
                _lib: lib,
                handle,
                sample_rate,
                pa_simple_write,
                pa_simple_flush,
                pa_simple_free,
            })
        }
    }

    pub(super) fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        unsafe {
            let mut err: libc::c_int = 0;
            let rc = (self.pa_simple_write)(
                self.handle,
                pcm_s16le.as_ptr() as *const _,
                pcm_s16le.len(),
                &mut err,
            );
            rc >= 0
        }
    }

    pub(super) fn flush(&mut self) {
        if let Some(flush_fn) = self.pa_simple_flush {
            unsafe {
                let mut err: libc::c_int = 0;
                let _ = flush_fn(self.handle, &mut err);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulseSimpleSink {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                (self.pa_simple_free)(self.handle);
            }
        }
    }
}
