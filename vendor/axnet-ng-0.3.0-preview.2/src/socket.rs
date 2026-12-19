use alloc::{boxed::Box, vec::Vec};
use core::{
    any::Any,
    fmt::{self, Debug},
    net::SocketAddr,
    task::Context,
};

#[cfg(feature = "vsock")]
use axdriver::prelude::VsockAddr;
use axerrno::{AxError, AxResult, LinuxError};
use axio::prelude::*;
use axpoll::{IoEvents, Pollable};
use bitflags::bitflags;
use enum_dispatch::enum_dispatch;

#[cfg(feature = "vsock")]
use crate::vsock::VsockSocket;
use crate::{
    options::{Configurable, GetSocketOption, SetSocketOption},
    tcp::TcpSocket,
    udp::UdpSocket,
    unix::{UnixSocket, UnixSocketAddr},
};

/// Extended socket address supporting IP, Unix, and vsock address families.
#[derive(Clone, Debug)]
pub enum SocketAddrEx {
    /// An IP (v4/v6) socket address.
    Ip(SocketAddr),
    /// A Unix domain socket address.
    Unix(UnixSocketAddr),
    /// A vsock socket address.
    #[cfg(feature = "vsock")]
    Vsock(VsockAddr),
}

impl SocketAddrEx {
    /// Convert into an IP socket address, or return an error if not IP.
    pub fn into_ip(self) -> AxResult<SocketAddr> {
        match self {
            SocketAddrEx::Ip(addr) => Ok(addr),
            SocketAddrEx::Unix(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
            #[cfg(feature = "vsock")]
            SocketAddrEx::Vsock(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
        }
    }

    /// Convert into a Unix socket address, or return an error if not Unix.
    pub fn into_unix(self) -> AxResult<UnixSocketAddr> {
        match self {
            SocketAddrEx::Unix(addr) => Ok(addr),
            SocketAddrEx::Ip(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
            #[cfg(feature = "vsock")]
            SocketAddrEx::Vsock(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
        }
    }

    /// Convert into a vsock address, or return an error if not vsock.
    #[cfg(feature = "vsock")]
    pub fn into_vsock(self) -> AxResult<VsockAddr> {
        match self {
            SocketAddrEx::Ip(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
            SocketAddrEx::Unix(_) => Err(AxError::from(LinuxError::EAFNOSUPPORT)),
            SocketAddrEx::Vsock(addr) => Ok(addr),
        }
    }
}

bitflags! {
    /// Flags for sending data to a socket.
    ///
    /// See [`SocketOps::send`].
    #[derive(Default, Debug, Clone, Copy)]
    pub struct SendFlags: u32 {
        /// Do not wait for space on this operation.
        const DONTWAIT = 0x01;
    }
}

bitflags! {
    /// Flags for receiving data from a socket.
    ///
    /// See [`SocketOps::recv`].
    #[derive(Default, Debug, Clone, Copy)]
    pub struct RecvFlags: u32 {
        /// Receive data without removing it from the queue.
        const PEEK = 0x01;
        /// For datagram-like sockets, requires [`SocketOps::recv`] to return
        /// the real size of the datagram, even when it is larger than the
        /// buffer.
        const TRUNCATE = 0x02;
        /// Do not wait for data on this operation.
        const DONTWAIT = 0x04;
    }
}

/// Type alias for ancillary control message data.
pub type CMsgData = Box<dyn Any + Send + Sync>;

/// Options for sending data to a socket.
///
/// See [`SocketOps::send`].
#[derive(Default, Debug)]
pub struct SendOptions {
    /// Destination address for the message.
    pub to: Option<SocketAddrEx>,
    /// Send flags.
    pub flags: SendFlags,
    /// Ancillary control messages.
    pub cmsg: Vec<CMsgData>,
}

/// Options for receiving data from a socket.
///
/// See [`SocketOps::recv`].
#[derive(Default)]
pub struct RecvOptions<'a> {
    /// If set, the sender's address is written here.
    pub from: Option<&'a mut SocketAddrEx>,
    /// Receive flags.
    pub flags: RecvFlags,
    /// If set, ancillary control messages are appended here.
    pub cmsg: Option<&'a mut Vec<CMsgData>>,
}
impl Debug for RecvOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecvOptions")
            .field("from", &self.from)
            .field("flags", &self.flags)
            .finish()
    }
}

/// Kind of shutdown operation to perform on a socket.
#[derive(Debug, Clone, Copy)]
pub enum Shutdown {
    /// Shut down the read half.
    Read,
    /// Shut down the write half.
    Write,
    /// Shut down both halves.
    Both,
}
impl Shutdown {
    /// Returns `true` if the read half should be shut down.
    pub fn has_read(&self) -> bool {
        matches!(self, Shutdown::Read | Shutdown::Both)
    }

    /// Returns `true` if the write half should be shut down.
    pub fn has_write(&self) -> bool {
        matches!(self, Shutdown::Write | Shutdown::Both)
    }
}

/// Operations that can be performed on a socket.
#[enum_dispatch]
pub trait SocketOps: Configurable {
    /// Binds an unbound socket to the given address and port.
    fn bind(&self, local_addr: SocketAddrEx) -> AxResult;
    /// Connects the socket to a remote address.
    fn connect(&self, remote_addr: SocketAddrEx) -> AxResult;

    /// Starts listening on the bound address and port.
    fn listen(&self) -> AxResult {
        Err(AxError::OperationNotSupported)
    }
    /// Accepts a connection on a listening socket, returning a new socket.
    fn accept(&self) -> AxResult<Socket> {
        Err(AxError::OperationNotSupported)
    }

    /// Send data to the socket, optionally to a specific address.
    fn send(&self, src: impl Read + IoBuf, options: SendOptions) -> AxResult<usize>;
    /// Receive data from the socket.
    fn recv(&self, dst: impl Write + IoBufMut, options: RecvOptions<'_>) -> AxResult<usize>;

    /// Get the local endpoint of the socket.
    fn local_addr(&self) -> AxResult<SocketAddrEx>;
    /// Get the remote endpoint of the socket.
    fn peer_addr(&self) -> AxResult<SocketAddrEx>;

    /// Shutdown the socket, closing the connection.
    fn shutdown(&self, how: Shutdown) -> AxResult;
}

/// Network socket abstraction.
#[enum_dispatch(Configurable, SocketOps)]
pub enum Socket {
    /// UDP socket.
    Udp(UdpSocket),
    /// TCP socket.
    Tcp(TcpSocket),
    /// Unix domain socket.
    Unix(UnixSocket),
    /// Virtio socket.
    #[cfg(feature = "vsock")]
    Vsock(VsockSocket),
}

impl Socket {
    /// Read current socket readiness without polling the network interfaces.
    pub fn readiness(&self) -> IoEvents {
        match self {
            Self::Tcp(tcp) => tcp.readiness(),
            Self::Udp(udp) => udp.readiness(),
            _ => self.poll(),
        }
    }

    /// Enroll the sole short reader if loopback delivery is sufficient to
    /// wake it. Wildcard UDP listeners keep their device-aware wait path.
    ///
    /// # Safety
    /// The caller must hold the UP IRQ/preemption guard from registration
    /// through UserWait entry, pin this socket and finish the wait on resume.
    pub unsafe fn reserve_loopback_read(&self, len: usize) -> bool {
        if !axtask::USER_WAIT_SUPPORTED {
            return false;
        }
        match self {
            Self::Tcp(tcp) => tcp.reserve_read(len),
            Self::Udp(udp) => udp.reserve_read(len),
            _ => false,
        }
    }

    /// Release the registration held by the current user wait, including
    /// after a signal or an interrupted transition to the blocked state.
    pub fn finish_loopback_read(&self) {
        match self {
            Self::Tcp(tcp) => tcp.finish_read(),
            Self::Udp(udp) => udp.finish_read(),
            _ => unreachable!(),
        }
    }

    /// Try one bounded send without waiting for locks or polling devices.
    /// A miss has not published any bytes to the peer.
    pub fn try_send_loopback(
        &self,
        data: &[u8],
        dest: Option<core::net::SocketAddrV4>,
        nonblock: bool,
    ) -> Option<AxResult<usize>> {
        if !axtask::SINGLE_CPU || !(1..=crate::general::SHORT_MESSAGE).contains(&data.len()) {
            return None;
        }
        match self {
            Self::Tcp(tcp) if dest.is_none() => tcp.try_send_local(data, nonblock),
            Self::Udp(udp) => udp.try_send_local(data, dest),
            _ => None,
        }
    }

    /// Try to copy a ready loopback message without waiting. The callback
    /// must only access resident memory. A failed copy leaves the queue intact.
    pub fn try_recv_loopback(
        &self,
        len: usize,
        flags: RecvFlags,
        copy: impl FnOnce(&[u8], SocketAddr) -> bool,
    ) -> Option<AxResult<usize>> {
        if !axtask::SINGLE_CPU || !(1..=crate::general::SHORT_MESSAGE).contains(&len) {
            return None;
        }
        match self {
            Self::Tcp(tcp) => tcp.try_recv_local(len, flags, copy),
            Self::Udp(udp) => udp.try_recv_local(len, flags, copy),
            _ => None,
        }
    }

    /// Poll the IP stack once across all TCP/UDP descriptors in one readiness scan.
    pub fn poll_in_batch(&self, network_polled: &mut bool) -> IoEvents {
        if matches!(self, Self::Tcp(tcp) if tcp.is_local()) {
            return self.readiness();
        }
        if !matches!(self, Self::Tcp(_) | Self::Udp(_)) {
            return self.poll();
        }
        if !*network_polled {
            crate::poll_interfaces();
            *network_polled = true;
        }
        self.readiness()
    }

    /// Register a waker while deduplicating network service/device registration
    /// across multiple TCP/UDP descriptors in one select/poll call.
    pub fn register_in_batch(
        &self,
        context: &mut Context<'_>,
        events: IoEvents,
        registered_mask: &mut u64,
    ) {
        match self {
            Self::Tcp(tcp) => tcp.register_in_batch(context, events, registered_mask),
            Self::Udp(udp) => udp.register_in_batch(context, events, registered_mask),
            _ => self.register(context, events),
        }
    }
}

impl Pollable for Socket {
    fn poll(&self) -> IoEvents {
        match self {
            Socket::Tcp(tcp) => tcp.poll(),
            Socket::Udp(udp) => udp.poll(),
            Socket::Unix(unix) => unix.poll(),
            #[cfg(feature = "vsock")]
            Socket::Vsock(vsock) => vsock.poll(),
        }
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        match self {
            Socket::Tcp(tcp) => tcp.register(context, events),
            Socket::Udp(udp) => udp.register(context, events),
            Socket::Unix(unix) => unix.register(context, events),
            #[cfg(feature = "vsock")]
            Socket::Vsock(vsock) => vsock.register(context, events),
        }
    }
}
