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
    _lib: libloading::os::unix::Library,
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
// SAFETY: `PulseSimpleSink` 独占 `pa_simple` 连接句柄与动态库句柄，所有写入、刷新与释放均通过 `&mut self` 串行访问。
unsafe impl Send for PulseSimpleSink {}

#[cfg(target_os = "linux")]
impl PulseSimpleSink {
    pub(super) fn open(sample_rate: u32) -> Option<Self> {
        use libloading::os::unix::{Library, RTLD_LAZY};

        let candidates = ["libpulse-simple.so.0", "libpulse-simple.so"];
        let lib = candidates.into_iter().find_map(|cand| {
            // SAFETY: 仅按已知系统库名加载 `libpulse-simple`，不引入任意外部路径。
            unsafe { Library::open(Some(cand), RTLD_LAZY) }.ok()
        })?;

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

        // SAFETY: 所有符号均以 NUL 结尾的 PulseAudio Simple C ABI 名称与匹配签名通过 `Option<Fn>` 解析；
        // 结构体持有 `_lib` 保证函数指针在 `Self` 整个生命周期内有效。
        let (pa_simple_new, pa_simple_write, pa_simple_flush, pa_simple_free) = unsafe {
            let pa_simple_new = (*lib.get::<Option<PaSimpleNewFn>>(b"pa_simple_new\0").ok()?)?;
            let pa_simple_write =
                (*lib.get::<Option<PaSimpleWriteFn>>(b"pa_simple_write\0").ok()?)?;
            let pa_simple_flush = lib
                .get::<Option<PaSimpleFlushFn>>(b"pa_simple_flush\0")
                .ok()
                .and_then(|symbol| *symbol);
            let pa_simple_free = (*lib.get::<Option<PaSimpleFreeFn>>(b"pa_simple_free\0").ok()?)?;
            (
                pa_simple_new,
                pa_simple_write,
                pa_simple_flush,
                pa_simple_free,
            )
        };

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
        // SAFETY: `pa_simple_new` 已通过非空校验；字符串均为静态 NUL 结尾字面量，
        // `&spec`、`&attr` 与 `&mut err` 均为有效栈对象指针。
        let handle = unsafe {
            pa_simple_new(
                std::ptr::null(),
                b"Xiaomi Interconnect\0".as_ptr() as _,
                1,
                std::ptr::null(),
                b"Screen Mirror Audio\0".as_ptr() as _,
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            )
        };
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

    pub(super) fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        let mut err: libc::c_int = 0;
        // SAFETY: `self.handle` 在构造期非空且由 `self` 独占；`pcm_s16le` 切片指针与字节长度匹配，
        // `pa_simple_write` 仅同步读取缓冲区内容。
        let rc = unsafe {
            (self.pa_simple_write)(
                self.handle,
                pcm_s16le.as_ptr() as *const _,
                pcm_s16le.len(),
                &mut err,
            )
        };
        rc >= 0
    }

    pub(super) fn flush(&mut self) {
        if let Some(flush_fn) = self.pa_simple_flush {
            let mut err: libc::c_int = 0;
            // SAFETY: `self.handle` 非空且由 `self` 独占，`flush_fn` 为已校验的非空 `pa_simple_flush` 符号。
            unsafe {
                let _ = flush_fn(self.handle, &mut err);
            }
        }
    }

    fn free_handle(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` 仅在 `Drop` 时释放一次并立即置空，且此时 `_lib` 尚未卸载。
            unsafe {
                (self.pa_simple_free)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulseSimpleSink {
    fn drop(&mut self) {
        self.free_handle();
    }
}
