//! BlueZ 未回复建连请求时，按需读取控制器的连接表。既不绑定 HCI 通道，也不收发蓝牙报文。

use interconnect_core::driver_api::BleAddress;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

// Linux include/net/bluetooth/{hci_sock,hci,bluetooth}.h 的 HCIGETCONNLIST 和连接状态。
const BTPROTO_HCI: libc::c_int = 1;
const LE_LINK: u8 = 0x80;
const BT_CONNECTED: u16 = 1;
const BT_CONNECT: u16 = 5;
const CAPACITY: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Connection {
    handle: u16,
    // 内核 bdaddr_t 的字节序与驱动的 BleAddress 相反。
    address: [u8; 6],
    kind: u8,
    outgoing: u8,
    state: u16,
    link_mode: u32,
}

#[repr(C)]
struct ConnectionList {
    index: u16,
    count: u16,
    entries: [Connection; CAPACITY],
}

impl ConnectionList {
    fn initiating(&self, mut target: BleAddress) -> Option<bool> {
        let count = usize::from(self.count);
        // 达到缓冲区上限时，不能根据缺项推断建连已经结束。
        if count >= CAPACITY {
            return None;
        }
        target.0.reverse();
        let mut idle = true;
        for entry in &self.entries[..count] {
            if entry.kind != LE_LINK {
                continue;
            }
            if entry.address == target.0 && entry.state == BT_CONNECT {
                return Some(true);
            }
            if entry.state != BT_CONNECTED {
                idle = false;
            }
        }
        idle.then_some(false)
    }
}

/// 仅在能识别本适配器、完整读取列表时报告目标建连中或控制器空闲；其他情况保持未知。
pub(super) fn initiating(adapter: &str, address: BleAddress) -> Option<bool> {
    let index = adapter.strip_prefix("hci")?.parse().ok()?;
    let mut list = ConnectionList {
        index,
        count: CAPACITY as u16,
        entries: [Connection::default(); CAPACITY],
    };
    // SAFETY: `libc::socket` 仅创建只读查询用的 AF_BLUETOOTH HCI 原始套接字并设置 CLOEXEC；若失败返回负值将直接返回 `None`。
    let fd = unsafe { libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if fd < 0 {
        return None;
    }
    // SAFETY: 已确认 `fd >= 0` 且为本次刚创建的独立文件描述符，所有权立即转移给 `OwnedFd`，确保任意路径退出时自动关闭。
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let request = libc::_IOR::<libc::c_int>(b'H' as u32, 212);
    // SAFETY: `fd` 为已打开的有效 HCI 套接字，`list` 为与内核 C 结构体一致的 `#[repr(C)]` 栈变量且已按 `CAPACITY` 初始化。
    if unsafe { libc::ioctl(fd.as_raw_fd(), request, &mut list) } < 0 {
        return None;
    }
    list.initiating(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_idle_table_proves_the_previous_attempt_ended() {
        let target = BleAddress([2, 0, 0, 0, 0, 1]);
        let mut list = ConnectionList { index: 99, count: 2, entries: [Connection::default(); CAPACITY] };
        list.entries[0] = Connection { kind: LE_LINK, state: BT_CONNECTED, ..Default::default() };
        list.entries[1] = Connection {
            kind: LE_LINK, address: [1, 0, 0, 0, 0, 2], state: BT_CONNECT, ..Default::default()
        };
        assert_eq!(list.initiating(target), Some(true));
        assert_eq!(list.initiating(BleAddress([2, 0, 0, 0, 0, 3])), None);
        list.count = 1;
        assert_eq!(list.initiating(target), Some(false));
        list.count = CAPACITY as u16;
        assert_eq!(list.initiating(target), None);
    }
}
