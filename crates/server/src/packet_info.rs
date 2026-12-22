//! The address of this machine each datagram arrived at, for UDP listeners on
//! a wildcard address (`0.0.0.0`, `[::]`). An answer has to leave from that
//! address: left alone, the kernel picks the one of the route to the client,
//! and a connected client drops what comes from there.
//!
//! Linux only. On other systems the kernel picks the source.

#[cfg(target_os = "linux")]
pub(crate) use linux::{Local, enable, receive, send};
#[cfg(not(target_os = "linux"))]
pub(crate) use other::{Local, enable, receive, send};

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::mem;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::os::fd::{AsRawFd, RawFd};
    use std::ptr;

    use socket2::SockAddr;
    use tokio::io::Interest;
    use tokio::net::UdpSocket;

    /// Room for the control messages of one datagram, aligned for their
    /// headers. An `in6_pktinfo` takes 40 bytes of it.
    #[repr(C, align(8))]
    struct Control([u8; 128]);

    /// Where a datagram arrived.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) struct Local {
        ip: IpAddr,
        /// Interface of a link-local address, which means nothing without
        /// it. Zero for the others: the route decides.
        interface: u32,
    }

    /// Asks for the local address of every datagram `socket` receives, if it
    /// is bound to a wildcard address.
    pub(crate) fn enable(socket: &std::net::UdpSocket) -> io::Result<()> {
        let address = socket.local_addr()?;
        if !address.ip().is_unspecified() {
            return Ok(());
        }
        // An IPv6 socket reports the IPv4 clients of a dual-stack one with
        // the IPv6 message too, as mapped addresses.
        let (level, option) = if address.is_ipv4() {
            (libc::IPPROTO_IP, libc::IP_PKTINFO)
        } else {
            (libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO)
        };
        let on: libc::c_int = 1;
        // SAFETY: the descriptor is open while `socket` is borrowed, and the
        // pointer and length describe `on`.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                (&raw const on).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Next datagram: its length, its sender and, on a socket with
    /// [`enable`], the address it was sent to.
    pub(crate) async fn receive(
        socket: &UdpSocket,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<Local>)> {
        socket
            .async_io(Interest::READABLE, || {
                receive_now(socket.as_raw_fd(), buffer)
            })
            .await
    }

    fn receive_now(
        socket: RawFd,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<Local>)> {
        let mut control = Control([0; 128]);
        let mut data = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        let mut local = None;
        // SAFETY: `SockAddr::try_init` passes a buffer for any address and its
        // length. `message` points to it, to `data` and to `control`, which
        // all outlive the call, and the kernel writes within their lengths.
        // The `CMSG_*` macros stay inside the control bytes the kernel
        // filled, and the payloads are read unaligned with the type their
        // level and type stand for.
        let (read, sender) = unsafe {
            SockAddr::try_init(|name, name_length| {
                let mut message: libc::msghdr = mem::zeroed();
                message.msg_name = name.cast();
                message.msg_namelen = *name_length;
                message.msg_iov = &raw mut data;
                message.msg_iovlen = 1;
                message.msg_control = (&raw mut control).cast();
                message.msg_controllen = mem::size_of::<Control>() as _;
                let read = libc::recvmsg(socket, &raw mut message, 0);
                let read = usize::try_from(read).map_err(|_| io::Error::last_os_error())?;
                *name_length = message.msg_namelen;

                let mut header = libc::CMSG_FIRSTHDR(&raw const message);
                while !header.is_null() {
                    match ((*header).cmsg_level, (*header).cmsg_type) {
                        (libc::IPPROTO_IP, libc::IP_PKTINFO) => {
                            let info: libc::in_pktinfo =
                                ptr::read_unaligned(libc::CMSG_DATA(header).cast());
                            // For a broadcast, the address of this machine on
                            // that network.
                            let ip = Ipv4Addr::from(info.ipi_spec_dst.s_addr.to_ne_bytes());
                            local = source(IpAddr::V4(ip), 0);
                        }
                        (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) => {
                            let info: libc::in6_pktinfo =
                                ptr::read_unaligned(libc::CMSG_DATA(header).cast());
                            let ip = Ipv6Addr::from(info.ipi6_addr.s6_addr);
                            local = source(IpAddr::V6(ip), info.ipi6_ifindex as u32);
                        }
                        _ => {}
                    }
                    header = libc::CMSG_NXTHDR(&raw const message, header);
                }
                Ok(read)
            })?
        };
        let sender = sender
            .as_socket()
            .ok_or_else(|| io::Error::other("datagram without an IP sender"))?;
        Ok((read, sender, local))
    }

    /// `ip` as the source of an answer, or `None` for the addresses that
    /// cannot be one.
    fn source(ip: IpAddr, interface: u32) -> Option<Local> {
        let canonical = ip.to_canonical();
        if canonical.is_unspecified()
            || canonical.is_multicast()
            || canonical == IpAddr::V4(Ipv4Addr::BROADCAST)
        {
            return None;
        }
        let link_local = matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local());
        Some(Local {
            ip,
            interface: if link_local { interface } else { 0 },
        })
    }

    /// Sends `data` to `client` from `local`, or from the address the kernel
    /// picks without it.
    pub(crate) async fn send(
        socket: &UdpSocket,
        data: &[u8],
        client: SocketAddr,
        local: Option<Local>,
    ) -> io::Result<usize> {
        let Some(local) = local else {
            return socket.send_to(data, client).await;
        };
        let target = SockAddr::from(client);
        let sent = socket
            .async_io(Interest::WRITABLE, || {
                send_now(socket.as_raw_fd(), data, &target, local)
            })
            .await;
        match sent {
            // Not an address to send from: the broadcast address of a network
            // on a dual-stack socket, or one this machine no longer has.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::AddrNotAvailable
                        | io::ErrorKind::NetworkUnreachable
                ) =>
            {
                socket.send_to(data, client).await
            }
            sent => sent,
        }
    }

    fn send_now(socket: RawFd, data: &[u8], target: &SockAddr, local: Local) -> io::Result<usize> {
        match local.ip {
            IpAddr::V4(ip) => {
                let info = libc::in_pktinfo {
                    ipi_ifindex: 0,
                    ipi_spec_dst: libc::in_addr {
                        s_addr: u32::from_ne_bytes(ip.octets()),
                    },
                    ipi_addr: libc::in_addr { s_addr: 0 },
                };
                send_with(
                    socket,
                    data,
                    target,
                    libc::IPPROTO_IP,
                    libc::IP_PKTINFO,
                    info,
                )
            }
            IpAddr::V6(ip) => {
                let info = libc::in6_pktinfo {
                    ipi6_addr: libc::in6_addr {
                        s6_addr: ip.octets(),
                    },
                    ipi6_ifindex: local.interface as _,
                };
                send_with(
                    socket,
                    data,
                    target,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_PKTINFO,
                    info,
                )
            }
        }
    }

    /// Sends `data` with one control message that carries `payload`.
    fn send_with<T: Copy>(
        socket: RawFd,
        data: &[u8],
        target: &SockAddr,
        level: libc::c_int,
        kind: libc::c_int,
        payload: T,
    ) -> io::Result<usize> {
        let mut control = Control([0; 128]);
        let mut data = libc::iovec {
            iov_base: data.as_ptr().cast_mut().cast(),
            iov_len: data.len(),
        };
        let length = mem::size_of::<T>() as libc::c_uint;
        // SAFETY: `message` points to `target`, `data` and `control`, which
        // outlive the call and are only read by it. `T` is one of the two
        // `pktinfo` structures, so the message fits in `control`, which is
        // aligned for its header; the payload is written unaligned.
        let sent = unsafe {
            let mut message: libc::msghdr = mem::zeroed();
            message.msg_name = target.as_ptr().cast_mut().cast();
            message.msg_namelen = target.len();
            message.msg_iov = &raw mut data;
            message.msg_iovlen = 1;
            message.msg_control = (&raw mut control).cast();
            message.msg_controllen = libc::CMSG_SPACE(length) as _;
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = level;
            (*header).cmsg_type = kind;
            (*header).cmsg_len = libc::CMSG_LEN(length) as _;
            ptr::write_unaligned(libc::CMSG_DATA(header).cast(), payload);
            libc::sendmsg(socket, &raw const message, 0)
        };
        usize::try_from(sent).map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
mod other {
    use std::io;
    use std::net::SocketAddr;

    use tokio::net::UdpSocket;

    /// Never known.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) enum Local {}

    pub(crate) fn enable(_: &std::net::UdpSocket) -> io::Result<()> {
        Ok(())
    }

    pub(crate) async fn receive(
        socket: &UdpSocket,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<Local>)> {
        let (read, sender) = socket.recv_from(buffer).await?;
        Ok((read, sender, None))
    }

    pub(crate) async fn send(
        socket: &UdpSocket,
        data: &[u8],
        client: SocketAddr,
        _: Option<Local>,
    ) -> io::Result<usize> {
        socket.send_to(data, client).await
    }
}
