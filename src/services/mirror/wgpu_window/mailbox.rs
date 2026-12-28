//! 解码线程与窗口渲染线程间的最新帧信箱。

use super::DecodedYuvFrame;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
#[cfg(not(target_os = "linux"))]
use std::time::Duration;

/// 解码工作线程与 `wgpu` 渲染线程共享的最新帧投递信箱。
///
/// 在 Linux 上内置非阻塞 `eventfd`，与 X11 连接文件描述符一同交由 `poll(2)` 监听，
/// 使新解码帧就绪或收到输入事件时可在微秒级立即唤醒渲染线程，消除 `4~5ms` 轮询休眠抖动；
/// 其他平台通过 `Condvar` 实现亚毫秒级事件唤醒。
pub(super) struct LatestFrameMailbox {
    seq: AtomicU64,
    frame: Mutex<Option<DecodedYuvFrame>>,
    wake_cvar: Condvar,
    #[cfg(target_os = "linux")]
    wake_fd: libc::c_int,
}

impl Default for LatestFrameMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestFrameMailbox {
    pub(super) fn new() -> Self {
        #[cfg(target_os = "linux")]
        // SAFETY: 以 `EFD_NONBLOCK | EFD_CLOEXEC` 创建独立 eventfd，失败时返回 `-1` 并由调用方跳过唤醒。
        let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        Self {
            seq: AtomicU64::new(0),
            frame: Mutex::new(None),
            wake_cvar: Condvar::new(),
            #[cfg(target_os = "linux")]
            wake_fd,
        }
    }

    #[inline]
    pub(super) fn notify_waiters(&self) {
        self.wake_cvar.notify_all();
        #[cfg(target_os = "linux")]
        if self.wake_fd >= 0 {
            let val: u64 = 1;
            // SAFETY: `self.wake_fd` 为本结构体持有的有效非阻塞 eventfd，`&val` 指向 8 字节计数增量。
            unsafe {
                let _ = libc::write(
                    self.wake_fd,
                    &val as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                );
            }
        }
    }

    pub(super) fn publish(&self, frame: DecodedYuvFrame) {
        if let Ok(mut slot) = self.frame.lock() {
            *slot = Some(frame);
            self.seq.fetch_add(1, Ordering::Release);
        }
        self.notify_waiters();
    }

    #[inline]
    pub(super) fn has_newer(&self, last_seq: u64) -> bool {
        self.seq.load(Ordering::Acquire) != last_seq
    }

    pub(super) fn take_if_newer(&self, last_seq: &mut u64) -> Option<DecodedYuvFrame> {
        let cur = self.seq.load(Ordering::Acquire);
        if cur == *last_seq {
            return None;
        }
        if let Ok(mut slot) = self.frame.lock() {
            if let Some(frame) = slot.take() {
                *last_seq = self.seq.load(Ordering::Acquire).max(cur);
                return Some(frame);
            }
        }
        None
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn wait_for_newer(&self, last_seq: u64, timeout: Duration) {
        if self.has_newer(last_seq) {
            return;
        }
        if let Ok(guard) = self.frame.lock() {
            if !self.has_newer(last_seq) && guard.is_none() {
                let _ = self.wake_cvar.wait_timeout(guard, timeout);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn wake_fd(&self) -> libc::c_int {
        self.wake_fd
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn drain_wake_fd(&self) {
        if self.wake_fd >= 0 {
            let mut sink: u64 = 0;
            // SAFETY: `self.wake_fd` 为有效非阻塞 eventfd，`&mut sink` 为 8 字节可写栈变量。
            unsafe {
                while libc::read(
                    self.wake_fd,
                    &mut sink as *mut u64 as *mut libc::c_void,
                    std::mem::size_of::<u64>(),
                ) == std::mem::size_of::<u64>() as isize
                {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LatestFrameMailbox {
    fn drop(&mut self) {
        if self.wake_fd >= 0 {
            // SAFETY: `self.wake_fd` 由本结构体独占拥有，在 `Drop` 中仅关闭一次。
            unsafe {
                let _ = libc::close(self.wake_fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> DecodedYuvFrame {
        DecodedYuvFrame {
            width: 2,
            height: 2,
            y_plane: vec![value; 4],
            u_plane: vec![128],
            v_plane: vec![128],
        }
    }

    #[test]
    fn mailbox_drops_superseded_frames_and_delivers_latest_once() {
        let mailbox = LatestFrameMailbox::new();
        let mut sequence = 0;
        mailbox.publish(frame(1));
        mailbox.publish(frame(2));
        assert!(mailbox.has_newer(sequence));
        assert_eq!(
            mailbox.take_if_newer(&mut sequence).unwrap().y_plane,
            vec![2; 4]
        );
        assert!(!mailbox.has_newer(sequence));
        assert!(mailbox.take_if_newer(&mut sequence).is_none());
        mailbox.publish(frame(3));
        assert_eq!(
            mailbox.take_if_newer(&mut sequence).unwrap().y_plane,
            vec![3; 4]
        );
    }
}
