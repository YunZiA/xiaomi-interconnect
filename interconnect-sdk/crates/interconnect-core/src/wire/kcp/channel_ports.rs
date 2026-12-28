//! 已协商的一次性 KCP 数据端口的物理租约；不保存实例、身份或业务状态。

use crate::util::lock_policy::LatchMutex;
use std::sync::Arc;

const FIRST_PORT: u16 = 52118;
pub(super) const PORT_COUNT: u16 = 43;

struct AllocatedPorts {
    occupied: u64,
    next: u16,
}

static PORTS: LatchMutex<AllocatedPorts> = LatchMutex::new(AllocatedPorts {
    occupied: 0,
    next: 0,
});

pub(super) struct ChannelPortLease(u16);

impl ChannelPortLease {
    pub(super) fn try_acquire() -> Option<Arc<Self>> {
        PORTS.with(|ports| {
            for _ in 0..PORT_COUNT {
                let index = ports.next;
                ports.next = (ports.next + 1) % PORT_COUNT;
                let mask = 1u64 << index;
                if ports.occupied & mask == 0 {
                    ports.occupied |= mask;
                    return Some(Arc::new(Self(index)));
                }
            }
            None
        })
    }

    pub(super) fn port(&self) -> u16 {
        FIRST_PORT + self.0
    }
}

impl Drop for ChannelPortLease {
    fn drop(&mut self) {
        PORTS.with(|ports| {
            ports.occupied &= !(1u64 << self.0);
        });
    }
}
