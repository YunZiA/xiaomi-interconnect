//! BlueZ ATT 远端和本地接口。仅在驱动内部传递平台句柄。

pub(in super::super::super) mod local;
pub(in super::super::super) mod remote;

use super::*;
use std::os::fd::{FromRawFd, OwnedFd};
use tokio::net::UnixDatagram;

#[derive(Debug, Clone, Copy, Default)]
pub(in super::super::super) enum WriteOp {
    Request,
    #[default]
    Command,
    Reliable,
}

impl WriteOp {
    fn wire_name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Command => "command",
            Self::Reliable => "reliable",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        match value {
            "request" => Some(Self::Request),
            "command" => Some(Self::Command),
            "reliable" => Some(Self::Reliable),
            _ => None,
        }
    }
}

pub(in super::super::super) struct CharacteristicWriter {
    address: Address,
    mtu: usize,
    socket: UnixDatagram,
}

impl CharacteristicWriter {
    pub fn device_address(&self) -> Address {
        self.address
    }
    pub fn mtu(&self) -> usize {
        self.mtu
    }
    pub async fn closed(&self) -> std::io::Result<()> {
        self.socket.readable().await
    }
    pub async fn send(&self, frame: &[u8]) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        if frame.len() > self.mtu {
            return Err(Error::new(ErrorKind::InvalidInput, "通知超出协商容量"));
        }
        if self.socket.send(frame).await? != frame.len() {
            return Err(Error::new(ErrorKind::WriteZero, "通知只写入部分数据"));
        }
        Ok(())
    }
}

fn notification_socket(
    address: Address,
    mtu: u16,
) -> Result<(zbus::zvariant::OwnedFd, CharacteristicWriter)> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` 为 2 元素有效可写栈数组；`libc::socketpair` 成功时原子创建两个已设置 CLOEXEC 的独立文件描述符。
    let result = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: `socketpair` 已返回 0，`fds[0]` 与 `fds[1]` 均为本次独占拥有的有效文件描述符，立即交由 `OwnedFd` RAII 管理。
    let (bluez, local) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let socket = UnixDatagram::from_std(std::os::unix::net::UnixDatagram::from(local))?;
    // 与 bluer 0.17.4 的 MTU 兼容余量保持一致，不再次扣除 ATT 开销。
    let mtu = usize::from(mtu).saturating_sub(5);
    anyhow::ensure!(mtu > 0, "无效 ATT MTU");
    Ok((
        bluez.into(),
        CharacteristicWriter {
            address,
            mtu,
            socket,
        },
    ))
}
