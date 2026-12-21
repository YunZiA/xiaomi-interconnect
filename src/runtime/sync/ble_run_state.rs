//! BLE 启停代际：旧线程退出时只能结束自己所属的运行代次。

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(crate) struct BleRunState(AtomicU64);

impl BleRunState {
    /// 奇数为正在运行的代次，偶数为停止状态；启停均变更代次。
    pub(super) fn start(&self) -> Option<u64> {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            if current & 1 != 0 {
                return None;
            }
            let next = current.wrapping_add(1);
            match self
                .0
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(next),
                Err(actual) => current = actual,
            }
        }
    }

    pub(in crate::runtime) fn stop(&self) {
        let _ = self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            (v & 1 != 0).then(|| v.wrapping_add(1))
        });
    }

    pub(super) fn finish(&self, generation: u64) {
        let _ = self.0.compare_exchange(
            generation,
            generation.wrapping_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(super) fn is_running(&self) -> bool {
        self.0.load(Ordering::Acquire) & 1 != 0
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.0.load(Ordering::Acquire) == generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_exit_does_not_stop_new_generation() {
        let state = BleRunState::default();
        let old = state.start().unwrap();
        assert!(state.start().is_none());
        state.stop();
        let new = state.start().unwrap();
        assert_ne!(old, new);
        state.finish(old);
        assert!(state.is_running());
        assert!(state.is_current(new));
        assert!(!state.is_current(old));
        state.finish(new);
        assert!(!state.is_running());
    }
}
