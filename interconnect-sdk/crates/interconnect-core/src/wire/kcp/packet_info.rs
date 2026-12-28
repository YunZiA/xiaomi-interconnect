//! 通过绑定通配地址的 UDP 监听器接收时，保留对端联系的实际本机 IPv4 地址。
//!
//! - Linux 通过 `IP_PKTINFO` 辅助数据读取 `in_pktinfo.ipi_spec_dst`；
//! - macOS 通过 `IP_RECVDSTADDR` 辅助数据读取 `in_addr`。

use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;

#[cfg(target_os = "linux")]
const IPV4_DSTADDR_OPTION: libc::c_int = libc::IP_PKTINFO;
#[cfg(target_os = "macos")]
const IPV4_DSTADDR_OPTION: libc::c_int = libc::IP_RECVDSTADDR;

pub(super) fn enable(socket: &UdpSocket) -> io::Result<()> {
    let enabled: libc::c_int = 1;
    // SAFETY: 文件描述符借自有效 UDP 套接字，`enabled` 为已初始化的栈上 `c_int`，指针与长度匹配。
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            IPV4_DSTADDR_OPTION,
            (&enabled as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn recv(
    socket: &UdpSocket,
    buffer: &mut [u8],
) -> io::Result<(usize, SocketAddr, Ipv4Addr)> {
    // SAFETY: `libc::sockaddr_in` 为纯 C POD 结构体，全零初始化安全合法。
    let mut peer: libc::sockaddr_in = unsafe { zeroed() };
    // SAFETY: `libc::msghdr` 仅含标量与可空指针，全零初始化安全合法，后续字段均在 `recvmsg` 调用前赋值。
    let mut message: libc::msghdr = unsafe { zeroed() };
    let mut vector = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // usize 满足 cmsghdr 的对齐要求，并为辅助数据填充预留空间。
    let mut control = [0usize; 16];
    message.msg_name = (&mut peer as *mut libc::sockaddr_in).cast();
    message.msg_namelen = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    message.msg_iov = &mut vector;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    #[cfg(target_os = "linux")]
    {
        message.msg_controllen = size_of_val(&control);
    }
    #[cfg(target_os = "macos")]
    {
        message.msg_controllen = size_of_val(&control) as libc::socklen_t;
    }
    // SAFETY: `socket` 文件描述符有效，`message` 指向的 `peer`、`vector`、`buffer` 与 `control` 缓冲区均在调用期间存活且可写，长度与声明一致。
    let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    if message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
        || message.msg_namelen as usize != size_of::<libc::sockaddr_in>()
        || peer.sin_family as i32 != libc::AF_INET
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete KCP UDP address metadata",
        ));
    }
    // SAFETY: `recvmsg` 已初始化辅助数据区及其长度，`CMSG_FIRSTHDR`/`CMSG_NXTHDR` 仅遍历该有效缓冲区；读取具体结构体前已校验 `cmsg_len`，且使用 `read_unaligned` 避免对齐假设。
    let destination = unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        let mut destination = None;
        while !header.is_null() {
            #[cfg(target_os = "linux")]
            if (*header).cmsg_level == libc::IPPROTO_IP
                && (*header).cmsg_type == libc::IP_PKTINFO
                && (*header).cmsg_len
                    >= libc::CMSG_LEN(size_of::<libc::in_pktinfo>() as u32) as usize
            {
                let info =
                    std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::in_pktinfo>());
                destination = Some(Ipv4Addr::from(u32::from_be(info.ipi_spec_dst.s_addr)));
                break;
            }
            #[cfg(target_os = "macos")]
            if (*header).cmsg_level == libc::IPPROTO_IP
                && (*header).cmsg_type == libc::IP_RECVDSTADDR
                && (*header).cmsg_len >= libc::CMSG_LEN(size_of::<libc::in_addr>() as u32)
            {
                let addr =
                    std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::in_addr>());
                destination = Some(Ipv4Addr::from(u32::from_be(addr.s_addr)));
                break;
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
        destination
    };
    let destination = destination
        .filter(|ip| !ip.is_unspecified())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "KCP UDP destination address missing",
            )
        })?;
    let peer = SocketAddr::from((
        Ipv4Addr::from(u32::from_be(peer.sin_addr.s_addr)),
        u16::from_be(peer.sin_port),
    ));
    Ok((length as usize, peer, destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn wildcard_udp_recv_captures_loopback_destination_address() {
        let receiver = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        enable(&receiver).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));

        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sender_addr = sender.local_addr().unwrap();
        let payload = b"kcp-packet-info-probe";
        sender.send_to(payload, target).unwrap();

        let mut buffer = [0u8; 64];
        let (length, peer, destination) = recv(&receiver, &mut buffer).unwrap();
        assert_eq!(&buffer[..length], payload);
        assert_eq!(peer, sender_addr);
        assert_eq!(destination, Ipv4Addr::LOCALHOST);
    }
}
