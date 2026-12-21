//! Windows WinMM 原生低延迟 PCM 输出。

use tracing::debug;

#[cfg(target_os = "windows")]
#[repr(C)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
extern "system" {
    fn waveOutOpen(
        phwo: *mut isize,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: isize) -> u32;
    fn waveOutClose(hwo: isize) -> u32;
}

#[cfg(target_os = "windows")]
struct WaveSlot {
    hdr: Box<WaveHdr>,
    data: Box<[u8]>,
}

#[cfg(target_os = "windows")]
pub(super) struct WinMmWaveOutSink {
    hwo: isize,
    pub(super) sample_rate: u32,
    slots: Vec<WaveSlot>,
    next_slot: usize,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WinMmWaveOutSink {}

#[cfg(target_os = "windows")]
impl WinMmWaveOutSink {
    const SLOT_COUNT: usize = 10;
    const SLOT_CAPACITY: usize = 16 * 1024;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;

    pub(super) fn open(sample_rate: u32) -> Option<Self> {
        let wfx = WaveFormatEx {
            w_format_tag: 1, // WAVE_FORMAT_PCM
            n_channels: 2,
            n_samples_per_sec: sample_rate,
            n_avg_bytes_per_sec: sample_rate * 4,
            n_block_align: 4,
            w_bits_per_sample: 16,
            cb_size: 0,
        };
        let mut hwo: isize = 0;
        // WAVE_MAPPER = u32::MAX, CALLBACK_NULL = 0
        let rc = unsafe { waveOutOpen(&mut hwo, u32::MAX, &wfx, 0, 0, 0) };
        if rc != 0 || hwo == 0 {
            debug!(rc, "waveOutOpen failed");
            return None;
        }
        let mut slots = Vec::with_capacity(Self::SLOT_COUNT);
        for _ in 0..Self::SLOT_COUNT {
            let mut data = vec![0u8; Self::SLOT_CAPACITY].into_boxed_slice();
            let hdr = Box::new(WaveHdr {
                lp_data: data.as_mut_ptr(),
                dw_buffer_length: Self::SLOT_CAPACITY as u32,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: Self::WHDR_DONE,
                dw_loops: 0,
                lp_next: std::ptr::null_mut(),
                reserved: 0,
            });
            slots.push(WaveSlot { hdr, data });
        }
        Some(Self {
            hwo,
            sample_rate,
            slots,
            next_slot: 0,
        })
    }

    pub(super) fn write(&mut self, pcm_s16le: &[u8]) -> bool {
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        for chunk in pcm_s16le.chunks(Self::SLOT_CAPACITY) {
            let idx = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.slots.len();
            let slot = &mut self.slots[idx];

            // 若槽位仍在声卡队列中播放，最多短等 25ms；若仍未完成则跳过本块以防堆积延迟
            let mut spins = 0;
            while (unsafe { std::ptr::read_volatile(&slot.hdr.dw_flags) } & Self::WHDR_DONE) == 0 {
                if spins >= 25 {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
                spins += 1;
            }

            unsafe {
                if (slot.hdr.dw_flags & Self::WHDR_PREPARED) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                }
                slot.data[..chunk.len()].copy_from_slice(chunk);
                slot.hdr.lp_data = slot.data.as_mut_ptr();
                slot.hdr.dw_buffer_length = chunk.len() as u32;
                slot.hdr.dw_flags = 0;
                if waveOutPrepareHeader(self.hwo, &mut *slot.hdr, hdr_size) != 0 {
                    slot.hdr.dw_flags = Self::WHDR_DONE;
                    return false;
                }
                if waveOutWrite(self.hwo, &mut *slot.hdr, hdr_size) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                    slot.hdr.dw_flags = Self::WHDR_DONE;
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn reset(&mut self) {
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        unsafe {
            let _ = waveOutReset(self.hwo);
            for slot in &mut self.slots {
                if (slot.hdr.dw_flags & Self::WHDR_PREPARED) != 0 {
                    let _ = waveOutUnprepareHeader(self.hwo, &mut *slot.hdr, hdr_size);
                }
                slot.hdr.dw_flags = Self::WHDR_DONE;
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinMmWaveOutSink {
    fn drop(&mut self) {
        self.reset();
        unsafe {
            let _ = waveOutClose(self.hwo);
        }
    }
}
