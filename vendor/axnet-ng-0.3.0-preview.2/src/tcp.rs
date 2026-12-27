use alloc::{vec, vec::Vec};
use core::{
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicU16, Ordering},
    task::Context,
};

use axerrno::{AxError, AxResult, ax_bail, ax_err_type};
use axio::prelude::*;
use axpoll::{IoEvents, PollSet, Pollable};
use axsync::Mutex;
use smoltcp::{
    iface::SocketHandle,
    socket::tcp as smol,
    time::Duration,
    wire::{IpEndpoint, IpListenEndpoint, IpProtocol},
};

use crate::{
    LISTEN_TABLE, RecvFlags, RecvOptions, SOCKET_SET, SendOptions, Shutdown, Socket, SocketAddrEx,
    SocketOps,
    consts::{TCP_RX_BUF_LEN, TCP_TX_BUF_LEN},
    general::GeneralOptions,
    get_service,
    listen_table::Pending,
    local_tcp::{Endpoint, MSS},
    options::{Configurable, GetSocketOption, SetSocketOption},
    poll_interfaces,
    state::*,
};

pub(crate) type TcpBuffers = (smol::SocketBuffer<'static>, smol::SocketBuffer<'static>);

// Retain up to 8 send/receive pairs so parallel/short-lived connections avoid
// repeatedly allocating and zeroing 2 MiB socket buffers.
static SPARE_BUFFERS: Mutex<[Option<TcpBuffers>; 8]> = Mutex::new([const { None }; 8]);

pub(crate) fn new_tcp_socket() -> smol::Socket<'static> {
    let cached = SPARE_BUFFERS.lock().iter_mut().find_map(Option::take);
    let (rx, tx) = cached.unwrap_or_else(|| {
        (
            smol::SocketBuffer::new(vec![0; TCP_RX_BUF_LEN]),
            smol::SocketBuffer::new(vec![0; TCP_TX_BUF_LEN]),
        )
    });
    smol::Socket::new(rx, tx)
}

pub(crate) fn remove_tcp_socket(handle: SocketHandle) {
    let socket = SOCKET_SET.inner.lock().remove(handle);
    let smoltcp::socket::Socket::Tcp(socket) = socket else {
        unreachable!("TCP handle referred to a different socket type");
    };
    recycle_buffers(socket.into_empty_buffers());
    debug!("socket {}: destroyed", handle);
}

pub(crate) fn recycle_buffers(buffers: TcpBuffers) {
    if buffers.0.capacity() == 0 || buffers.1.capacity() == 0 {
        return;
    }
    let mut spares = SPARE_BUFFERS.lock();
    if let Some(slot) = spares.iter_mut().find(|slot| slot.is_none()) {
        *slot = Some(buffers);
    }
}

// Direct connections retain only an idle socket for bind/option bookkeeping.
// Its former data buffers now belong to the two directions of the local pair.
fn metadata_socket(bound: IpListenEndpoint) -> smol::Socket<'static> {
    let mut socket = smol::Socket::new(
        smol::SocketBuffer::new(Vec::new()),
        smol::SocketBuffer::new(Vec::new()),
    );
    socket.set_bound_endpoint(bound);
    socket
}

/// A TCP socket that provides POSIX-like APIs.
pub struct TcpSocket {
    state: StateLock,
    handle: Option<SocketHandle>,
    local: spin::Once<Endpoint>,

    general: GeneralOptions,
    rx_closed: AtomicBool,
    // Immutable after listen() publishes State::Listening. Only the port
    // is cached. The pending queue must still be checked on every probe.
    listen_port: AtomicU16,
    // Accepted loopback endpoints have no smoltcp option storage.
    accepted_nodelay: AtomicBool,
    was_connected: AtomicBool,
    poll_rx_closed: PollSet,
}

unsafe impl Sync for TcpSocket {}

impl TcpSocket {
    /// Creates a new TCP socket.
    pub fn new() -> Self {
        Self {
            state: StateLock::new(State::Idle),
            handle: Some(SOCKET_SET.add(new_tcp_socket())),

            local: spin::Once::new(),
            general: GeneralOptions::new(),
            rx_closed: AtomicBool::new(false),
            listen_port: AtomicU16::new(0),
            accepted_nodelay: AtomicBool::new(false),
            was_connected: AtomicBool::new(false),
            poll_rx_closed: PollSet::new(),
        }
    }

    /// Start listening with a bounded accept queue for direct connections.
    pub fn listen_with_backlog(&self, backlog: usize) -> AxResult {
        if let Ok(guard) = self.state.lock(State::Idle) {
            guard.transit(State::Listening, || {
                let bound_endpoint = self.with_smol_socket(|socket| socket.get_bound_endpoint());
                LISTEN_TABLE.listen(bound_endpoint, backlog)?;
                // StateGuard::transit publishes this with a release store.
                self.listen_port.store(bound_endpoint.port, Ordering::Relaxed);
                debug!("listening on {}", bound_endpoint);
                Ok(())
            })?;
        } else {
            // ignore simultaneous `listen`s.
        }
        Ok(())
    }

    pub(crate) fn try_staged_io(&self, va: usize, len: usize, write: bool) -> Option<AxResult<usize>> {
        self.local.get()?.try_staged_io(va, len, write, self.general.nonblocking())
    }

    pub(crate) fn try_begin_rx_burst(&self) -> Option<crate::local_tcp::LocalTcpRxBurst<'_>> {
        self.local.get()?.try_begin_rx_burst()
    }

    pub(crate) fn try_begin_tx_burst(&self) -> Option<crate::local_tcp::LocalTcpTxBurst<'_>> {
        self.local.get()?.try_begin_tx_burst()
    }

    pub(crate) fn finish_read(&self) {
        self.local.get().unwrap().finish_read();
    }

    pub(crate) fn try_send_local(
        &self,
        len: usize,
        nonblock: bool,
        copy: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<AxResult<usize>> {
        self.local.get()?.try_send(len, nonblock || self.general.nonblocking(), copy)
    }

    pub(crate) fn try_recv_local(
        &self,
        len: usize,
        flags: RecvFlags,
        may_park: bool,
        copy: impl FnOnce(&[u8], SocketAddr) -> bool,
    ) -> Option<crate::LoopbackRead> {
        self.local.get()?.try_recv(
            len,
            flags.contains(RecvFlags::PEEK),
            || flags.contains(RecvFlags::DONTWAIT) || self.general.nonblocking(),
            || may_park && self.general.can_park_blocking(len),
            copy,
        )
    }

    /// Whether this socket uses a direct IPv4 loopback stream.
    pub fn is_local(&self) -> bool {
        self.local.get().is_some()
    }

    // Check raw listeners, move the buffers and publish the server endpoint
    // under one socket-set lock. Failure leaves the normal handshake intact.
    fn connect_local(&self, source: IpListenEndpoint, dst: IpEndpoint) -> bool {
        if dst.addr != Ipv4Addr::LOCALHOST.into()
            || source.addr != Some(dst.addr)
            || dst.port == 0
            || dst.port == source.port
        {
            return false;
        }
        let mut sockets = SOCKET_SET.inner.lock();
        if sockets.iter().any(|(_, socket)| matches!(socket, smoltcp::socket::Socket::Raw(_))) {
            return false;
        }
        let handle = self.handle.expect("local tcp socket cannot connect");
        let socket = sockets.get_mut::<smol::Socket>(handle);
        if socket.state() != smol::State::Closed {
            return false;
        }
        LISTEN_TABLE.connect_local(dst, || {
            let mut idle = metadata_socket(source);
            idle.set_nagle_enabled(socket.nagle_enabled());
            idle.set_keep_alive(socket.keep_alive());
            let buffers = core::mem::replace(socket, idle).into_empty_buffers();
            let (client, server) = Endpoint::pair(IpEndpoint::new(dst.addr, source.port), dst, buffers);
            self.local.call_once(|| client);
            server
        })
    }

    /// Creates a new TCP socket that is already connected.
    fn new_connected(handle: SocketHandle) -> Self {
        let result = Self {
            state: StateLock::new(State::Connected),
            handle: Some(handle),

            local: spin::Once::new(),
            general: GeneralOptions::new(),
            rx_closed: AtomicBool::new(false),
            listen_port: AtomicU16::new(0),
            accepted_nodelay: AtomicBool::new(false),
            was_connected: AtomicBool::new(true),
            poll_rx_closed: PollSet::new(),
        };
        result.with_smol_socket(|socket| {
            result
                .general
                .set_device_mask(get_service().device_mask_for(&socket.get_bound_endpoint()));
        });
        result
    }

    /// Creates a connected loopback TCP socket without allocating a smoltcp metadata slot.
    fn new_local(local: Endpoint, no_delay: bool) -> Self {
        let result = Self {
            state: StateLock::new(State::Connected),
            handle: None,

            local: spin::Once::new(),
            general: GeneralOptions::new(),
            rx_closed: AtomicBool::new(false),
            listen_port: AtomicU16::new(0),
            accepted_nodelay: AtomicBool::new(no_delay),
            was_connected: AtomicBool::new(true),
            poll_rx_closed: PollSet::new(),
        };
        result.local.call_once(|| local);
        result
    }
}

impl Default for TcpSocket {
    fn default() -> Self {
        Self::new()
    }
}

/// Private methods
impl TcpSocket {
    fn state(&self) -> State {
        self.state.get()
    }

    #[inline]
    fn is_listening(&self) -> bool {
        self.state() == State::Listening
    }

    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        let handle = self.handle.expect("local tcp socket has no smoltcp handle");
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(handle, f)
    }

    /// Return transport measurements, including the wrapper's passive listener state.
    pub fn connection_info(&self) -> smol::ConnectionInfo {
        if let Some(local) = self.local.get() {
            if let Some(handle) = self.handle {
                let mut info = SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(handle, |socket| {
                    socket.connection_info()
                });
                info.state = local.state();
                info.mss = MSS;
                return info;
            }
            let mut info = smol::Socket::new(
                smol::SocketBuffer::new(Vec::new()),
                smol::SocketBuffer::new(Vec::new()),
            )
            .connection_info();
            info.state = local.state();
            info.mss = MSS;
            return info;
        }
        let mut info = self.with_smol_socket(|socket| socket.connection_info());
        if self.is_listening() {
            info.state = smol::State::Listen;
        }
        info
    }

    fn bound_endpoint(&self) -> AxResult<IpListenEndpoint> {
        let endpoint = self.with_smol_socket(|socket| socket.get_bound_endpoint());
        if endpoint.port == 0 {
            ax_bail!(InvalidInput, "not bound");
        }
        Ok(endpoint)
    }

    fn poll_connect(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let writable = self.with_smol_socket(|socket| match socket.state() {
            smol::State::SynSent => false, // wait for connection
            smol::State::Established | smol::State::CloseWait => {
                self.was_connected.store(true, Ordering::Release);
                self.state.set(State::Connected); // connected
                debug!(
                    "TCP socket {:?}: connected to {:?}",
                    self.handle,
                    socket.remote_endpoint(),
                );
                true
            }
            _ => {
                self.state.set(State::Closed); // connection failed
                true
            }
        });
        events.set(IoEvents::OUT, writable);
        events
    }

    fn poll_stream(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        self.with_smol_socket(|socket| {
            events.set(
                IoEvents::IN,
                !self.rx_closed.load(Ordering::Acquire)
                    && (!socket.may_recv() || socket.can_recv()),
            );
            events.set(IoEvents::OUT, !socket.may_send() || socket.can_send());
        });
        events
    }

    fn poll_listener(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        events.set(
            IoEvents::IN,
            self.bound_endpoint().is_ok_and(|addr| LISTEN_TABLE.can_accept(addr.port).unwrap_or(false)),
        );
        events
    }
}

impl Configurable for TcpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> AxResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }

        match option {
            O::NoDelay(no_delay) => {
                **no_delay = if self.handle.is_none() {
                    self.accepted_nodelay.load(Ordering::Relaxed)
                } else {
                    self.with_smol_socket(|socket| !socket.nagle_enabled())
                };
            }
            O::KeepAlive(keep_alive) => {
                **keep_alive = if self.is_local() {
                    false
                } else {
                    self.with_smol_socket(|socket| socket.keep_alive().is_some())
                };
            }
            O::MaxSegment(max_segment) => {
                **max_segment = if self.is_local() {
                    MSS
                } else {
                    self.with_smol_socket(|socket| socket.max_segment_size())
                };
            }
            O::SendBuffer(size) => {
                **size = TCP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = TCP_RX_BUF_LEN;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> AxResult<bool> {
        use SetSocketOption as O;

        if self.general.set_option_inner(option)? {
            return Ok(true);
        }

        match option {
            O::NoDelay(no_delay) => {
                if self.handle.is_none() {
                    self.accepted_nodelay.store(*no_delay, Ordering::Relaxed);
                } else {
                    self.with_smol_socket(|socket| {
                        socket.set_nagle_enabled(!no_delay);
                    });
                }
            }
            O::KeepAlive(keep_alive) => {
                if !self.is_local() {
                    self.with_smol_socket(|socket| {
                        socket.set_keep_alive(keep_alive.then(|| Duration::from_secs(75)));
                    });
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for TcpSocket {
    fn bind(&self, local_addr: SocketAddrEx) -> AxResult {
        let mut local_addr = local_addr.into_ip()?;
        self.state
            .lock(State::Idle)
            .map_err(|_| ax_err_type!(InvalidInput, "already bound"))?
            .transit(State::Idle, || {
                // TODO: check addr is available
                if local_addr.port() == 0 {
                    local_addr.set_port(get_ephemeral_port()?);
                }
                if !self.general.reuse_address() {
                    SOCKET_SET.bind_check(IpProtocol::Tcp, local_addr.ip().into(), local_addr.port())?;
                }

                self.with_smol_socket(|socket| {
                    if socket.get_bound_endpoint().port != 0 {
                        return Err(AxError::InvalidInput);
                    }
                    let endpoint = IpListenEndpoint {
                        addr: if local_addr.ip().is_unspecified() {
                            None
                        } else {
                            Some(local_addr.ip().into())
                        },
                        port: local_addr.port(),
                    };
                    socket.set_bound_endpoint(endpoint);
                    self.general
                        .set_device_mask(get_service().device_mask_for(&endpoint));
                    Ok(())
                })?;
                debug!("TCP socket {:?}: binding to {}", self.handle, local_addr);
                Ok(())
            })
    }

    fn connect(&self, remote_addr: SocketAddrEx) -> AxResult {
        let remote_addr = remote_addr.into_ip()?;
        self.state
            .lock(State::Idle)
            .map_err(|state| {
                if state == State::Connecting {
                    AxError::InProgress
                } else {
                    // TODO(mivik): error code
                    ax_err_type!(AlreadyConnected)
                }
            })?
            .transit(State::Connecting, || {
                // TODO: check remote addr unreachable
                // let (bound_endpoint, remote_endpoint) = self.get_endpoint_pair(remote_addr)?;
                let remote_endpoint = IpEndpoint::from(remote_addr);
                let mut bound_endpoint =
                    self.with_smol_socket(|socket| socket.get_bound_endpoint());
                // Device selection uses only the address. Release the service
                // before taking the port allocator or socket-set locks.
                let device_mask =
                    get_service().connect_device(&mut bound_endpoint, &remote_endpoint.addr);
                if bound_endpoint.port == 0 {
                    bound_endpoint.port = get_ephemeral_port()?;
                }
                info!(
                    "TCP connection from {} to {}",
                    bound_endpoint, remote_endpoint
                );

                self.general.set_device_mask(device_mask);
                if self.connect_local(bound_endpoint, remote_endpoint) {
                    return Ok(());
                }

                self.with_smol_socket(|socket| {
                    socket.set_bound_endpoint(bound_endpoint);
                    socket
                        .connect(
                            get_service().iface.context(),
                            remote_endpoint,
                            bound_endpoint,
                        )
                        .map_err(|e| match e {
                            smol::ConnectError::InvalidState => {
                                ax_err_type!(AlreadyConnected)
                            }
                            smol::ConnectError::Unaddressable => {
                                ax_err_type!(ConnectionRefused, "unaddressable")
                            }
                        })?;
                    Ok(())
                })
            })?;

        if self.is_local() {
            self.was_connected.store(true, Ordering::Release);
            self.state.set(State::Connected);
            return Ok(());
        }

        // A blocking loopback connect can race a just-forked listener.
        // A remote peer cannot make progress by scheduling a local task.
        if remote_addr.ip().is_loopback()
            && !self.general.nonblocking()
            && LISTEN_TABLE.can_listen(remote_addr.port())
        {
            axtask::yield_now();
        }

        // Here our state must be `CONNECTING`, and only one thread can run here.
        self.general.send_poller(self, || {
            poll_interfaces();
            let events = self.poll_connect();
            if !events.contains(IoEvents::OUT) {
                Err(AxError::WouldBlock)
            } else if self.state() == State::Connected {
                Ok(())
            } else {
                Err(ax_err_type!(ConnectionRefused, "connection refused"))
            }
        })
    }

    fn listen(&self) -> AxResult {
        self.listen_with_backlog(crate::consts::LISTEN_QUEUE_SIZE)
    }

    fn accept(&self) -> AxResult<Socket> {
        if !self.is_listening() {
            ax_bail!(InvalidInput, "not listening");
        }

        let bound_port = self.listen_port.load(Ordering::Relaxed);
        if bound_port == 0 {
            ax_bail!(InvalidInput, "not bound");
        }
        // A previous direct client may already be runnable. Give it one
        // turn before polling the NIC and registering a blocking accept.
        if axtask::SINGLE_CPU && !self.general.nonblocking()
            && self.general.recv_timeout().is_none() && LISTEN_TABLE.take_local_turn(bound_port)
        {
            axtask::yield_now();
        }
        let listener = self.handle.expect("listening TCP socket has no handle");
        let (pending, no_delay) = self.general.recv_poller(self, || {
            crate::try_io(|| LISTEN_TABLE.accept(bound_port, listener))
        })?;
        let socket = match pending {
            Pending::Remote(handle) => TcpSocket::new_connected(handle),
            Pending::Local(local) => TcpSocket::new_local(local, no_delay),
        };
        Ok(Socket::Tcp(socket))
    }

    fn send(&self, mut src: impl Read + IoBuf, options: SendOptions) -> AxResult<usize> {
        if let Some(local) = self.local.get() {
            let mut sent = 0;
            let result = if options.flags.contains(crate::SendFlags::DONTWAIT) {
                local.send(&mut src, &mut sent)
            } else {
                self.general.send_poller(self, || local.send(&mut src, &mut sent))
            };
            if sent == 0 {
                result?;
            }
            return Ok(sent);
        }
        let short = src.remaining() <= crate::consts::STANDARD_MTU;
        let mut local = false;
        let mut sent = 0;
        let result = self.general.send_poller(self, || {
            let mut polled_through = sent;
            let mut should_poll = true;
            let result = crate::try_io(|| {
                // try_io polls the stack before retrying. Only bytes queued
                // by the last attempt still need an explicit dispatch.
                polled_through = sent;
                self.with_smol_socket(|socket| {
                    if !socket.may_send() {
                        return Err(AxError::NotConnected);
                    }
                    if short {
                        local = socket.remote_endpoint()
                            .is_some_and(|peer| core::net::IpAddr::from(peer.addr).is_loopback());
                    }
                    while src.remaining() > 0 && socket.can_send() {
                        let requested = src.remaining();
                        let offset = if requested >= 16 * 1024 { src.read_offset_mod8() } else { None };
                        let fill = |buffer: &mut [u8]| {
                            let result = src.read(buffer);
                            (result.unwrap_or(0), result)
                        };
                        let n = match offset {
                            Some(offset) => socket.send_local_bulk(requested, offset, fill),
                            None => socket.send(fill),
                        }.map_err(|_| AxError::NotConnected)??;
                        if n == 0 {
                            should_poll = socket.should_poll_tx();
                            return Ok(());
                        }
                        sent += n;
                    }
                    should_poll = socket.should_poll_tx();
                    if src.remaining() == 0 {
                        Ok(())
                    } else {
                        Err(AxError::WouldBlock)
                    }
                })
            });
            if sent != polled_through && should_poll {
                // Deliver the queued prefix even if this write will block or return short.
                poll_interfaces();
            }
            result
        });
        // A signal, timeout, or user-memory fault after partial progress must
        // report the queued prefix so that a retry cannot duplicate bytes.
        if sent == 0 {
            result?;
        }
        if sent != 0 && local {
            self.general.note_local_send();
        }
        Ok(sent)
    }

    fn recv(&self, mut dst: impl Write + IoBufMut, options: RecvOptions<'_>) -> AxResult<usize> {
        if let Some(local) = self.local.get() {
            let peek = options.flags.contains(RecvFlags::PEEK);
            let nonblock = options.flags.contains(RecvFlags::DONTWAIT);
            let result = if nonblock {
                local.recv(&mut dst, peek)
            } else if self.general.can_handoff(dst.remaining_mut()) {
                local.recv_short(&mut dst, peek)
            } else {
                Err(AxError::WouldBlock)
            };
            let n = match result {
                Err(AxError::WouldBlock) if !nonblock => local.recv_blocking(&mut dst, peek, |f| {
                    self.general.recv_poller(self, f)
                })?,
                result => result?,
            };
            if let Some(from) = options.from {
                *from = SocketAddrEx::Ip(local.peer.into());
            }
            return Ok(n);
        }
        if self.rx_closed.load(Ordering::Acquire) {
            return Err(AxError::NotConnected);
        }
        let mut flush_window = false;
        let result = self.general.recv_ip(self, dst.remaining_mut(), || {
            self.with_smol_socket(|socket| {
                if socket.recv_queue() > 0 {
                    socket.prepare_local_read(dst.remaining_mut(), || dst.write_offset_mod8());
                    let res = if options.flags.contains(RecvFlags::PEEK) {
                        dst.write(
                            socket
                                .peek(dst.remaining_mut())
                                .map_err(|_| ax_err_type!(NotConnected, "not connected?"))?,
                        )
                    } else {
                        socket
                            .recv_readonly(|buf| {
                                let result = dst.write(buf);
                                let len = result.unwrap_or(0);
                                (len, result)
                            })
                            .map_err(|_| ax_err_type!(NotConnected, "not connected?"))?
                    };
                    if res.as_ref().is_ok_and(|&n| n > 0) && socket.window_to_update() {
                        flush_window = true;
                    }
                    res
                } else if !socket.is_active() {
                    if self.was_connected.load(Ordering::Acquire) {
                        Ok(0)
                    } else {
                        Err(AxError::NotConnected)
                    }
                } else if !socket.may_recv() {
                    Ok(0)
                } else {
                    Err(AxError::WouldBlock)
                }
            })
        });
        if flush_window {
            poll_interfaces();
        }
        result
    }

    fn local_addr(&self) -> AxResult<SocketAddrEx> {
        if let Some(local) = self.local.get() {
            return Ok(SocketAddrEx::Ip(local.local.into()));
        }
        self.with_smol_socket(|socket| {
            let endpoint = socket.get_bound_endpoint();
            Ok(SocketAddrEx::Ip(SocketAddr::new(
                endpoint
                    .addr
                    .map_or_else(|| Ipv4Addr::UNSPECIFIED.into(), Into::into),
                endpoint.port,
            )))
        })
    }

    fn peer_addr(&self) -> AxResult<SocketAddrEx> {
        if let Some(local) = self.local.get() {
            return Ok(SocketAddrEx::Ip(local.peer.into()));
        }
        self.with_smol_socket(|socket| {
            Ok(SocketAddrEx::Ip(
                socket
                    .remote_endpoint()
                    .ok_or(AxError::NotConnected)?
                    .into(),
            ))
        })
    }

    fn shutdown(&self, how: Shutdown) -> AxResult {
        if let Some(local) = self.local.get() {
            local.shutdown(how);
            return Ok(());
        }
        // TODO(mivik): shutdown
        if how.has_read() {
            self.rx_closed.store(true, Ordering::Release);
            self.poll_rx_closed.wake();
        }

        // stream
        if let Ok(guard) = self.state.lock(State::Connected) {
            guard.transit(State::Closed, || {
                if how.has_write() {
                    self.with_smol_socket(|socket| {
                        debug!("TCP socket {:?}: shutting down", self.handle);
                        socket.close();
                    });
                }
                poll_interfaces();
                Ok(())
            })?;
        }

        // listener
        if let Ok(guard) = self.state.lock(State::Listening) {
            guard.transit(State::Closed, || {
                LISTEN_TABLE.unlisten(self.bound_endpoint()?.port);
                poll_interfaces();
                Ok(())
            })?;
        }

        // ignore for other states
        Ok(())
    }
}

impl TcpSocket {
    pub(crate) fn try_select(&self, read: bool, write: bool) -> Option<(bool, bool)> {
        if let Some(local) = self.local.get() {
            return local.try_select(read, write);
        }
        if !self.is_listening() { return None; }
        // is_listening() acquired the publication above. Do not take the
        // global socket-set lock merely to recover the listener's port.
        let port = self.listen_port.load(Ordering::Relaxed);
        if port == 0 { return None; }
        LISTEN_TABLE.idle_listener(port)?;
        Some((false, false))
    }

    pub(crate) fn readiness(&self) -> IoEvents {
        if let Some(local) = self.local.get() {
            return local.readiness();
        }
        let mut events = match self.state() {
            State::Connecting => self.poll_connect(),
            State::Connected | State::Idle | State::Closed => self.poll_stream(),
            State::Listening => self.poll_listener(),
            State::Busy => IoEvents::empty(),
        };
        events.set(IoEvents::RDHUP, self.rx_closed.load(Ordering::Acquire));
        events
    }
    pub(crate) fn register_in_batch(
        &self,
        context: &mut Context<'_>,
        events: IoEvents,
        registered_mask: &mut u64,
    ) {
        if let Some(local) = self.local.get() {
            local.register(context.waker(), events);
            return;
        }
        if events.intersects(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP) {
            let waiting_for_syn = self.is_listening()
                && self.bound_endpoint().is_ok_and(|endpoint| {
                    LISTEN_TABLE.register_if_empty(endpoint.port, context.waker())
                });
            let mask = self.general.device_mask();
            let include_loopback = !waiting_for_syn;
            let key = (mask as u64) | if include_loopback { 1u64 << 32 } else { 0 };
            if (*registered_mask & key) != key {
                get_service().register_waker(mask, context.waker(), include_loopback);
                *registered_mask |= key;
            }
        }
        if events.contains(IoEvents::RDHUP) {
            self.poll_rx_closed.register(context.waker());
        }
    }
}

impl Pollable for TcpSocket {
    fn poll(&self) -> IoEvents {
        if !self.is_local() {
            poll_interfaces();
        }
        self.readiness()
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        if let Some(local) = self.local.get() {
            local.register(context.waker(), events);
            return;
        }
        if events.intersects(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP) {
            let waiting_for_syn = self.is_listening()
                && self.bound_endpoint().is_ok_and(|endpoint| {
                    LISTEN_TABLE.register_if_empty(endpoint.port, context.waker())
                });
            get_service().register_waker(self.general.device_mask(), context.waker(), !waiting_for_syn);
        }
        if events.contains(IoEvents::RDHUP) {
            self.poll_rx_closed.register(context.waker());
        }
    }
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        if self.is_local() {
            // Dropping the endpoint below publishes FIN and releases the pair
            // once the peer has also closed or left the accept queue.
            if let Some(handle) = self.handle {
                remove_tcp_socket(handle);
            }
            return;
        }
        let was_active = matches!(self.state(), State::Connected | State::Listening);
        if let Err(err) = self.shutdown(Shutdown::Both) {
            warn!("TCP socket {:?}: shutdown failed: {}", self.handle, err);
        }
        if let Some(handle) = self.handle {
            remove_tcp_socket(handle);
        }
        if !was_active {
            // Shutdown already ran poll_interfaces() for Connected/Listening sockets.
            poll_interfaces();
        }
    }
}

fn get_ephemeral_port() -> AxResult<u16> {
    const PORT_START: u16 = 0xc000;
    const PORT_END: u16 = 0xffff;
    static CURR: Mutex<u16> = Mutex::new(PORT_START);

    let mut curr = CURR.lock();
    let mut tries = 0;
    // TODO: more robust
    while tries <= PORT_END - PORT_START {
        let port = *curr;
        if *curr == PORT_END {
            *curr = PORT_START;
        } else {
            *curr += 1;
        }
        if LISTEN_TABLE.can_listen(port) {
            return Ok(port);
        }
        tries += 1;
    }
    ax_bail!(AddrInUse, "no available ports");
}
