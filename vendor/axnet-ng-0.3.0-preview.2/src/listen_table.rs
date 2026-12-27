use alloc::{boxed::Box, collections::VecDeque, sync::Arc};
use core::{ops::DerefMut, task::Waker};

use axerrno::{AxError, AxResult};
use axpoll::PollSet;
use axsync::Mutex;
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::tcp::{self, State},
    wire::{IpEndpoint, IpListenEndpoint},
};

use crate::{
    SOCKET_SET,
    consts::LISTEN_QUEUE_SIZE,
    local_tcp::Endpoint,
    tcp::{new_tcp_socket, remove_tcp_socket},
};

const PORT_NUM: usize = 65536;

pub(crate) enum Pending {
    Remote(SocketHandle),
    Local(Endpoint),
}

impl Pending {
    fn ready(&self, sockets: &SocketSet<'_>) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Remote(handle) => !matches!(
                sockets.get::<tcp::Socket>(*handle).state(),
                State::Listen | State::SynReceived
            ),
        }
    }
}

struct ListenTableEntryInner {
    listen_endpoint: IpListenEndpoint,
    syn_queue: VecDeque<Pending>,
    backlog: usize,
    incoming: PollSet,
    last_local: bool,
}

impl ListenTableEntryInner {
    pub fn new(listen_endpoint: IpListenEndpoint, backlog: usize) -> Self {
        Self {
            listen_endpoint,
            syn_queue: VecDeque::with_capacity(backlog),
            backlog,
            incoming: PollSet::new(),
            last_local: false,
        }
    }
}

impl Drop for ListenTableEntryInner {
    fn drop(&mut self) {
        for pending in &self.syn_queue {
            if let Pending::Remote(handle) = pending {
                remove_tcp_socket(*handle);
            }
        }
    }
}

type ListenTableEntry = Arc<Mutex<Option<Box<ListenTableEntryInner>>>>;

pub struct ListenTable {
    tcp: Box<[ListenTableEntry]>,
}

impl ListenTable {
    pub fn new() -> Self {
        let tcp = unsafe {
            let mut buf = Box::new_uninit_slice(PORT_NUM);
            for i in 0..PORT_NUM {
                buf[i].write(Arc::default());
            }
            buf.assume_init()
        };
        Self { tcp }
    }

    pub fn can_listen(&self, port: u16) -> bool {
        self.tcp[port as usize].lock().is_none()
    }

    pub fn listen(&self, listen_endpoint: IpListenEndpoint, backlog: usize) -> AxResult {
        let port = listen_endpoint.port;
        assert_ne!(port, 0);
        let mut entry = self.tcp[port as usize].lock();
        if entry.is_none() {
            *entry = Some(Box::new(ListenTableEntryInner::new(
                listen_endpoint,
                backlog.clamp(1, LISTEN_QUEUE_SIZE),
            )));
            Ok(())
        } else {
            warn!("socket already listening on port {port}");
            Err(AxError::AddrInUse)
        }
    }

    pub fn unlisten(&self, port: u16) {
        debug!("TCP socket unlisten on {}", port);
        // Queued sockets are removed from the socket set as the entry drops.
        let entry = self.tcp[port as usize].lock().take();
        if let Some(entry) = entry {
            entry.incoming.wake();
        }
    }

    fn listen_entry(&self, port: u16) -> Arc<Mutex<Option<Box<ListenTableEntryInner>>>> {
        self.tcp[port as usize].clone()
    }

    // A local sender drains loopback ingress synchronously. An empty listener
    // needs a notification only when a SYN is queued for its own port.
    pub fn register_if_empty(&self, port: u16, waker: &Waker) -> bool {
        let guard = self.tcp[port as usize].lock();
        let Some(entry) = guard.as_ref() else { return false };
        // A direct connection can arrive while a remote SYN is pending.
        entry.incoming.register(waker);
        entry.syn_queue.is_empty()
    }

    // The caller holds SOCKET_SET. Keep this lock order in accept and
    // can_accept too, since ingress queues remote sockets under that lock.
    pub fn connect_local(
        &self,
        dst: IpEndpoint,
        make_server: impl FnOnce() -> Endpoint,
    ) -> bool {
        let mut table = self.tcp[dst.port as usize].lock();
        let Some(entry) = table.as_mut() else { return false };
        if entry.listen_endpoint.addr.is_some_and(|addr| addr != dst.addr)
            || entry.syn_queue.len() >= entry.backlog
        {
            return false;
        }
        entry.syn_queue.push_back(Pending::Local(make_server()));
        entry.incoming.wake();
        true
    }

    // No remote TCP state needs inspecting for an empty backlog.
    pub(crate) fn idle_listener(&self, port: u16) -> Option<()> {
        self.tcp[port as usize].try_lock()?.as_ref()?.syn_queue.is_empty().then_some(())
    }

    pub fn can_accept(&self, port: u16) -> AxResult<bool> {
        let sockets = SOCKET_SET.inner.lock();
        let table = self.tcp[port as usize].lock();
        let entry = table.as_ref().ok_or(AxError::InvalidInput)?;
        Ok(entry.syn_queue.iter().any(|pending| pending.ready(&sockets)))
    }

    /// Consume one hint only on an empty backlog. Never bypass a queued
    /// SYN, hold the listener across a yield or replace the real wait.
    pub(crate) fn take_local_turn(&self, port: u16) -> bool {
        let Some(mut table) = self.tcp[port as usize].try_lock() else { return false };
        table.as_mut().is_some_and(|entry| {
            entry.syn_queue.is_empty() && core::mem::take(&mut entry.last_local)
        })
    }

    pub fn accept(&self, port: u16, listener: SocketHandle) -> AxResult<(Pending, bool)> {
        let sockets = SOCKET_SET.inner.lock();
        let mut table = self.tcp[port as usize].lock();
        let entry = table.as_mut().ok_or(AxError::InvalidInput)?;
        let queue = &mut entry.syn_queue;
        let idx = queue
            .iter()
            .position(|pending| pending.ready(&sockets))
            .ok_or(AxError::WouldBlock)?;
        let pending = queue.remove(idx).unwrap();
        entry.last_local = matches!(&pending, Pending::Local(_));
        drop(table);
        let no_delay = if let Pending::Remote(handle) = &pending {
            if sockets.get::<tcp::Socket>(*handle).state() == State::Closed {
                drop(sockets);
                remove_tcp_socket(*handle);
                return Err(AxError::ConnectionReset);
            }
            false
        } else {
            // Direct endpoints have no smoltcp option storage. Snapshot the
            // current listener option before releasing this socket-set lock.
            !sockets.get::<tcp::Socket>(listener).nagle_enabled()
        };
        Ok((pending, no_delay))
    }

    pub fn incoming_tcp_packet(
        &self,
        src: IpEndpoint,
        dst: IpEndpoint,
        sockets: &mut SocketSet<'_>,
    ) {
        if let Some(entry) = self.listen_entry(dst.port).lock().deref_mut() {
            // TODO(mivik): accept address check
            if entry.syn_queue.len() >= LISTEN_QUEUE_SIZE {
                // SYN queue is full, drop the packet
                warn!("SYN queue overflow!");
                return;
            }

            let mut socket = new_tcp_socket();
            if let Err(err) = socket.listen(IpListenEndpoint {
                addr: None,
                port: dst.port,
            }) {
                warn!("Failed to listen on {}: {:?}", entry.listen_endpoint, err);
                return;
            }
            let handle = sockets.add(socket);
            debug!(
                "TCP socket {}: prepare for connection {} -> {}",
                handle, src, entry.listen_endpoint
            );
            entry.syn_queue.push_back(Pending::Remote(handle));
            if entry.syn_queue.len() == 1 {
                entry.incoming.wake();
            }
        }
    }
}
