use alloc::{sync::Arc, vec, vec::Vec};
use core::{
    cell::Cell,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    task::{Context, Waker},
};

use axerrno::{AxError, AxResult, ax_bail, ax_err_type};
use axio::prelude::*;
use axpoll::{IoEvents, PollSet, Pollable};
use axsync::Mutex;
use smoltcp::{
    iface::SocketHandle,
    phy::PacketMeta,
    socket::udp::{self as smol, UdpMetadata},
    storage::PacketMetadata,
    wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol},
};
use spin::RwLock;

use crate::{
    RecvFlags, RecvOptions, SOCKET_SET, SendOptions, Shutdown, SocketAddrEx, SocketOps,
    consts::{LOOPBACK_MTU, UDP_RX_BUF_LEN, UDP_TX_BUF_LEN},
    general::{GeneralOptions, ShortReader},
    get_service,
    options::{Configurable, GetSocketOption, SetSocketOption},
    poll_interfaces,
};

const UDP_RX_SLOTS: usize = 256;

pub(crate) fn new_udp_socket() -> smol::Socket<'static> {
    // Start with the default buffers. Grow only a saturated receive queue.
    smol::Socket::new(
        smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; UDP_RX_SLOTS], vec![0; UDP_RX_BUF_LEN]),
        smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN]),
    )
}

fn source_address_for(addr: &IpAddress) -> IpAddress {
    match *addr {
        IpAddress::Ipv4(v4) if v4.octets()[0] == 127 => IpAddress::Ipv4(Ipv4Addr::LOCALHOST),
        _ => get_service().get_source_address(addr),
    }
}

// Writers must retry demultiplexing after a dequeue or peer change.
// poll_io registers first and then retries, so a racing drain cannot be lost.
pub(crate) static LOCAL_SPACE: PollSet = PollSet::new();

// Space in a local peer queue is independent of NIC transmit readiness.
// Keep this per operation, since another thread may send to a different peer.
struct SendWait<'a> {
    socket: &'a UdpSocket,
    local_full: Cell<bool>,
}

impl Pollable for SendWait<'_> {
    fn poll(&self) -> IoEvents {
        self.socket.readiness()
    }

    fn register(&self, context: &mut Context<'_>, _: IoEvents) {
        if self.local_full.get() {
            LOCAL_SPACE.register(context.waker());
        } else {
            self.socket.general.register_waker(context.waker());
        }
    }
}

// Large local datagrams keep the first page inline. A producer can
// rewrite its header immediately without copying the rest of the packet.
struct PageSuffix {
    frames: crate::local_tcp::CowFrames,
    p2v: crate::local_tcp::PhysToVirtFn,
    len: usize,
    // One snapshot per shared payload. Its final frame belongs to the
    // receiver. Never install a partial source page in the destination.
    delivered: spin::Once<Option<crate::local_tcp::CowFrames>>,
}

impl PageSuffix {
    /// Snapshot only a previously delivered aligned suffix. A sibling can
    /// write or remap between delivery and pinning. Validate AFTER taking
    /// the immutable pins, including every byte of the partial last page.
    fn snapshot(&self, va: usize, tail: &[u8]) -> Option<crate::local_tcp::CowFrames> {
        let whole = self.len / 4096;
        let (stage, p2v) = crate::local_tcp::staged_tx_fns()?;
        let mut dst = crate::local_tcp::CowFrames::new(Vec::with_capacity(whole + 1));
        if stage(va, self.len, &mut dst.0) != self.len
            || dst.0.len() != whole + 1
            || dst.0[..whole] != self.frames.0[..whole]
        {
            return None;
        }

        // SAFETY: dst retains this immutable 4K frame until the comparison
        // finishes. Inspect only the received bytes, never the guard region.
        let actual = unsafe { core::slice::from_raw_parts(p2v(dst.0[whole]), tail.len()) };
        // SAFETY: every bit pattern is a valid usize. Both slices live in
        // pinned frames. Compare full words and the exact remaining bytes.
        let (a, words, b) = unsafe { actual.align_to::<usize>() };
        let (c, expected, d) = unsafe { tail.align_to::<usize>() };
        if a != c || b != d || words.len() != expected.len()
            || !words.iter().zip(expected).all(|(x, y)| x == y)
        {
            return None;
        }
        Some(dst)
    }
}

impl core::fmt::Debug for PageSuffix {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageSuffix").field("len", &self.len).finish()
    }
}

impl smol::LocalPayload for PageSuffix {
    fn segment(&self, offset: usize) -> &[u8] {
        assert!(offset < self.len);
        let pa = self.frames.0[offset / 4096];
        let skip = offset & 4095;
        let count = (self.len - offset).min(4096 - skip);
        // SAFETY: the COW owner holds this physical page immutable until
        // the packet is materialized, consumed or the receiver closes.
        unsafe { core::slice::from_raw_parts((self.p2v)(pa).add(skip), count) }
    }
}

fn stage_suffix(
    src: &impl IoBuf,
    last: Option<&smol::LocalPayloadRef>,
) -> Option<(usize, smol::LocalPayloadRef)> {
    if !axtask::SINGLE_CPU || src.remaining() < 5 * 4096 { return None; }
    let (va, len) = src.user_slice()?;
    if len != src.remaining() { return None; }
    let head = 4096 - (va & 4095);
    let tail = len - head;
    let start = va.checked_add(head)?;
    // A write, remap, or permission change invalidates the hint. Check
    // every sender page, including the one containing a partial tail.
    if let Some(last) = last
        && let Some(pages) = (last.as_ref() as &dyn core::any::Any).downcast_ref::<PageSuffix>()
        && pages.len == tail
        && pages.frames.matches_pages(start, tail.div_ceil(4096), false)
    {
        return Some((head, Arc::clone(last)));
    }
    let (stage, p2v) = crate::local_tcp::staged_tx_fns()?;
    let mut frames = crate::local_tcp::CowFrames::new(Vec::with_capacity(tail.div_ceil(4096)));
    if stage(start, tail, &mut frames.0) != tail {
        // Drop any partially pinned prefix and leave the cursor untouched.
        return None;
    }
    Some((head, Arc::new(PageSuffix { frames, p2v, len: tail, delivered: spin::Once::new() })))
}

fn write_parts(
    dst: &mut (impl Write + IoBufMut), head: &[u8], len: usize, loan: &smol::LocalPayloadRef,
) -> AxResult<usize> {
    let suffix = loan.as_ref();
    // Only a PageSuffix can supply immutable direct-map segments. The
    // inline prefix belongs to the ring and must always be copied.
    let staged = (suffix as &dyn core::any::Any).downcast_ref::<PageSuffix>();
    if let Some(pages) = staged {
        if dst.write(head)? != head.len() { return Err(AxError::BadAddress); }
        let whole = pages.len / 4096;
        // Check the actual destination after copying the inline head. A
        // repeated receive can already own precisely these read-only pages.
        if let Some((va, room)) = dst.direct_rx_target()
            && room >= pages.len
        {
            // Revalidate every destination frame and the writable private
            // VMA. Any COW fault, unmap or permission loss falls through.
            if let Some(Some(saved)) = pages.delivered.get()
                && saved.matches_pages(va, whole + 1, true)
            {
                dst.advance_direct_rx(pages.len);
                return Ok(len);
            }
            if pages.frames.matches_pages(va, whole, true) {
                let mapped = whole * 4096;
                dst.advance_direct_rx(mapped);
                if mapped < pages.len {
                    let tail = suffix.segment(mapped);
                    if dst.write(tail)? != tail.len() { return Err(AxError::BadAddress); }
                    // Amortize pinning over multiple queued packets. A
                    // failed capture cannot alter this successful receive.
                    if tail.len() >= 2048 && pages.delivered.get().is_none()
                        && Arc::strong_count(loan) >= 3
                    {
                        pages.delivered.call_once(|| pages.snapshot(va, tail));
                    }
                }
                return Ok(len);
            }
        }
    }
    let mut chunks: [&[u8]; 17] = [&[]; 17];
    chunks[0] = head;
    let mut count = 1;
    let mut off = 0;
    while off < len - head.len() {
        let part = suffix.segment(off);
        chunks[count] = part;
        count += 1;
        off += part.len();
    }
    let start = if staged.is_some() {
        // SAFETY: the checked PageSuffix owns each immutable COW frame
        // until this call returns. Do not include the inline head.
        if let Some(n) = unsafe { dst.write_staged_pages(&chunks[1..count]) } {
            return if n? == len - head.len() { Ok(len) } else { Err(AxError::BadAddress) };
        }
        1
    } else {
        if let Some(n) = dst.write_page_batch(&chunks[..count]) {
            return if n? == len { Ok(len) } else { Err(AxError::BadAddress) };
        }
        0
    };
    for part in &chunks[start..count] {
        if dst.write(part)? != part.len() { return Err(AxError::BadAddress); }
    }
    Ok(len)
}

struct LocalPeer {
    generation: u64,
    source: IpEndpoint,
    dest: IpEndpoint,
    handle: SocketHandle,
    blocked_size: Option<usize>,
    // At most one immutable payload across bursts. Only populate after
    // backpressure or two successive datagrams using the same COW suffix.
    // This is never a packet and cannot make the socket readable.
    burst_hint: Option<smol::LocalPayloadRef>,
}

impl LocalPeer {
    #[inline(always)]
    fn matches(&self, generation: u64, src: IpEndpoint, dst: IpEndpoint) -> bool {
        self.generation == generation && self.source == src && self.dest == dst
    }
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    handle: SocketHandle,
    local_addr: RwLock<Option<IpEndpoint>>,
    peer_addr: RwLock<Option<(IpEndpoint, IpAddress)>>,
    local_peer: spin::Mutex<Option<LocalPeer>>,

    general: GeneralOptions,
    reader: Arc<ShortReader>,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let socket = new_udp_socket();
        let handle = SOCKET_SET.add(socket);

        Self {
            handle,
            local_addr: RwLock::new(None),
            peer_addr: RwLock::new(None),
            local_peer: spin::Mutex::new(None),

            general: GeneralOptions::new(),
            reader: Arc::new(ShortReader::new()),
        }
    }

    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.handle, f)
    }

    // Keep the ordinary receive path allocation-free. On a drained, previously
    // saturated socket allocate outside SOCKET_SET, then recheck before swapping.
    fn with_rx_queue<R>(&self, read: impl FnOnce(&mut smol::Socket) -> R) -> R {
        let (result, grow) = self.with_smol_socket(|socket| {
            let result = read(socket);
            (result, socket.take_local_rx_growth())
        });
        if let Some((slots, bytes)) = grow {
            self.expand_empty_rx(slots, bytes);
        }
        result
    }

    #[cold]
    fn expand_empty_rx(&self, slots: usize, bytes: usize) {
        let mut metadata = Vec::new();
        let mut payload = Vec::new();
        if metadata.try_reserve_exact(slots).is_err() || payload.try_reserve_exact(bytes).is_err() {
            return;
        }
        metadata.resize(slots, PacketMetadata::EMPTY);
        payload.resize(bytes, 0);
        let mut buffer = smol::PacketBuffer::new(metadata, payload);
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.handle, |socket| {
            socket.swap_empty_local_rx(&mut buffer);
        });
    }

    // Called with an open, empty queue. The guard remains held while a
    // loopback-only waiter is installed. Wildcards can only retry once.
    fn reserve_empty(
        &self,
        socket: &mut smol::Socket,
        len: usize,
        peer: Option<IpEndpoint>,
    ) -> Option<crate::LoopbackRead> {
        // try_recv_local already rejected nonblocking calls under this lock.
        if !self.general.can_park_blocking(len) {
            return None;
        }
        let lo = IpAddress::Ipv4(Ipv4Addr::LOCALHOST);
        let bound = socket.endpoint().addr;
        if bound != Some(lo) {
            if peer.is_none_or(|p| p.addr != lo) {
                // The same one-turn hint used by recv(). Consume it before
                // scheduling so a miss cannot repeat this yield. Never
                // install a loopback-only waiter on a wildcard listener.
                if bound.is_none() && peer.is_none()
                    && self.local_peer.try_lock()?.as_ref().is_some_and(|p| {
                        p.dest.addr == lo && p.generation == SOCKET_SET.udp_generation()
                    })
                    && self.general.take_local_send()
                {
                    return Some(crate::LoopbackRead::Retry);
                }
                return None;
            }
        }
        if !self.reader.reserve() {
            return None;
        }
        socket.register_owned_recv_waker(Waker::from(self.reader.clone()));
        Some(crate::LoopbackRead::Park)
    }

    pub(crate) fn finish_read(&self) {
        self.reader.finish();
    }

    // Only reuse a peer selected by the ordinary unicast path. Any bind,
    // connect, removal or newly installed raw socket invalidates this hint.
    pub(crate) fn try_send_local(
        &self,
        len: usize,
        dest: Option<core::net::SocketAddrV4>,
        copy: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<AxResult<usize>> {
        let lo = IpAddress::Ipv4(Ipv4Addr::LOCALHOST);
        if dest.is_some_and(|addr| *addr.ip() != Ipv4Addr::LOCALHOST || addr.port() == 0) {
            return None;
        }
        let mut sockets = SOCKET_SET.inner.try_lock()?;
        let generation = SOCKET_SET.udp_generation();
        let sender = sockets.get::<smol::Socket>(self.handle);
        let dst = match dest {
            Some(addr) => IpEndpoint::from(SocketAddr::V4(addr)),
            None => sender.connected_peer().filter(|peer| peer.addr == lo && peer.port != 0)?,
        };
        if generation == u64::MAX || !sender.is_open() || sender.has_pending_send() {
            return None;
        }
        let src = IpEndpoint::new(lo, sender.endpoint().port);
        let handle = {
            let cached = self.local_peer.try_lock()?;
            let peer = cached.as_ref()?;
            if peer.blocked_size.is_some() || !peer.matches(generation, src, dst) {
                return None;
            }
            peer.handle
        };
        let receiver = sockets.get_mut::<smol::Socket>(handle);
        if !receiver.can_recv() && crate::device::LOOPBACK_POLL.has_waiters() {
            return None;
        }
        let meta = UdpMetadata {
            endpoint: src,
            local_address: Some(lo),
            meta: PacketMeta::default(),
        };
        // A fixup leaves the slot, including any wrap padding, unpublished.
        receiver.receive_local_with(len, meta, |buf| copy(buf).then_some(()).ok_or(()))?.ok()?;
        if len <= crate::consts::STANDARD_MTU {
            self.general.note_local_send();
        }
        Some(Ok(len))
    }

    pub(crate) fn try_recv_local(
        &self,
        len: usize,
        flags: RecvFlags,
        may_park: bool,
        copy: impl FnOnce(&[u8], SocketAddr) -> bool,
    ) -> Option<crate::LoopbackRead> {
        let lo = IpAddress::Ipv4(Ipv4Addr::LOCALHOST);
        let mut sockets = SOCKET_SET.inner.try_lock()?;
        let socket = sockets.get_mut::<smol::Socket>(self.handle);
        if !socket.is_open() {
            return None;
        }
        // connect and close update the filter under this same socket-set lock.
        let peer = socket.connected_peer();
        if !socket.can_recv() {
            if self.general.nonblocking() || flags.contains(RecvFlags::DONTWAIT) {
                let local = socket.endpoint().addr == Some(lo) || peer.is_some_and(|p| p.addr == lo);
                return local.then_some(crate::LoopbackRead::Done(Err(AxError::WouldBlock)));
            }
            if !may_park { return None; }
            return self.reserve_empty(socket, len, peer);
        }
        // Arbitrary wake callbacks must run outside the IRQ-off fast path.
        let peek = flags.contains(RecvFlags::PEEK);
        if !peek && LOCAL_SPACE.has_waiters() {
            return None;
        }
        socket.try_recv_contiguous(peek, |data, meta| {
            if meta.endpoint.addr != lo || peer.is_some_and(|p| p != meta.endpoint) {
                return None;
            }
            let n = len.min(data.len());
            if !copy(&data[..n], meta.endpoint.into()) {
                return None;
            }
            let copied = if flags.contains(RecvFlags::TRUNCATE) { data.len() } else { n };
            Some(crate::LoopbackRead::Done(Ok(copied)))
        })
    }

    /// Fast path for a whole datagram. Only borrow immutable frames that
    /// are still in the receiver FIFO, never create pins or new snapshots.
    pub(crate) fn try_udp_pages(
        &self, va: usize, len: usize, write: bool, copy_head: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<()> {
        if !(5 * 4096..=LOOPBACK_MTU - 28).contains(&len) {
            return None;
        }
        let head = 4096 - (va & 4095);
        let start = va.checked_add(head)?;
        let tail = len - head;
        let count = tail.div_ceil(4096);
        let lo = IpAddress::Ipv4(Ipv4Addr::LOCALHOST);
        let peer = *self.peer_addr.try_read()?;
        // connect() only publishes a peer after a successful bind. The
        // local binding is write-once, but shutdown can close the socket,
        // so still check the live endpoint under the socket-set lock.
        if peer.is_none() && (write || self.local_addr.try_read()?.is_none()) {
            return None;
        }
        let mut sockets = SOCKET_SET.inner.try_lock()?;
        let socket = sockets.get_mut::<smol::Socket>(self.handle);
        if !socket.is_open() { return None; }
        if !write {
            if LOCAL_SPACE.has_waiters() { return None; }
            return socket.try_read_local_parts(len, |buf, meta, payload| {
                if buf.len() != head || meta.endpoint.addr != lo
                    || peer.is_some_and(|(p, _)| p != meta.endpoint)
                {
                    return None;
                }
                let pages = (payload.as_ref() as &dyn core::any::Any).downcast_ref::<PageSuffix>()?;
                if pages.len != tail { return None; }
                // Partial pages can only match a receiver-owned snapshot.
                let frames = if tail.is_multiple_of(4096) {
                    &pages.frames
                } else {
                    pages.delivered.get()?.as_ref()?
                };
                (frames.matches_pages(start, count, true) && copy_head(buf)).then_some(())
            });
        }
        let (dst, addr) = peer?;
        let generation = SOCKET_SET.udp_generation();
        if dst.addr != lo || addr != lo || dst.port == 0 || generation == u64::MAX
            || socket.has_pending_send() || crate::device::LOOPBACK_POLL.has_waiters()
        {
            return None;
        }
        let src = IpEndpoint::new(lo, socket.endpoint().port);
        let handle = {
            let cached = self.local_peer.try_lock()?;
            let peer = cached.as_ref()?;
            if peer.blocked_size.is_some() || !peer.matches(generation, src, dst) {
                return None;
            }
            peer.handle
        };
        let receiver = sockets.get_mut::<smol::Socket>(handle);
        if !receiver.can_extend_local_parts() { return None; }
        let meta = UdpMetadata {
            endpoint: src, local_address: Some(lo), meta: PacketMeta::default(),
        };
        receiver.receive_local_parts(len, meta, |buf, last| {
            let payload = last.ok_or(())?;
            let pages = (payload.as_ref() as &dyn core::any::Any)
                .downcast_ref::<PageSuffix>().ok_or(())?;
            if pages.len != tail || !pages.frames.matches_pages(start, count, false)
                || !copy_head(&mut buf[..head])
            {
                return Err(());
            }
            Ok(Some((head, Arc::clone(payload))))
        })?.ok()
    }

    fn try_local_send(
        &self, src: &mut (impl Read + IoBuf), dest: IpEndpoint, source_addr: IpAddress,
    ) -> Option<AxResult<usize>> {
        // Only the configured loopback source addressed to itself, in one IPv4 datagram.
        let size = src.remaining();
        if source_addr != dest.addr || !matches!(dest.addr, IpAddress::Ipv4(_))
            || size > LOOPBACK_MTU - 28
        {
            return None;
        }
        let mut sockets = SOCKET_SET.inner.lock();
        let sender = sockets.get::<smol::Socket>(self.handle);
        if !sender.is_open() || sender.has_pending_send() {
            return None;
        }
        let source = IpEndpoint::new(source_addr, sender.endpoint().port);
        let generation = SOCKET_SET.udp_generation();
        let cached = if generation != u64::MAX {
            self.local_peer
                .lock()
                .as_ref()
                .filter(|peer| peer.matches(generation, source, dest))
                .map(|peer| (peer.handle, peer.blocked_size.is_some()))
        } else {
            None
        };
        let handle = if let Some((handle, _)) = cached {
            handle
        } else {
            let mut receiver = None;
            for (handle, socket) in sockets.iter() {
                match socket {
                    smoltcp::socket::Socket::Raw(_) => return None,
                    smoltcp::socket::Socket::Udp(s) if s.accepts_unicast(source, dest) => {
                        if receiver.replace(handle).is_some() {
                            return None;
                        }
                    }
                    _ => {}
                }
            }
            let handle = receiver?;
            if generation != u64::MAX {
                *self.local_peer.lock() = Some(LocalPeer {
                    generation, source, dest, handle, blocked_size: None, burst_hint: None,
                });
            }
            handle
        };
        let receiver = sockets.get_mut::<smol::Socket>(handle);
        let was_empty = !receiver.can_recv();
        let metadata = UdpMetadata {
            endpoint: source, local_address: Some(dest.addr), meta: PacketMeta::default(),
        };
        let mut retired = None;
        let copied = match receiver.receive_local_parts(size, metadata, |buf, last| {
            let eligible = size >= 5 * 4096 && cached.is_some();
            if eligible && last.is_none() {
                retired = self.local_peer.lock().as_mut().and_then(|p| p.burst_hint.take());
            }
            // Always check the complete current sender mapping, including
            // its partial final page. Never cache a raw pointer or the head.
            let parts = stage_suffix(src, last.or(retired.as_ref()));
            let head = parts.as_ref().map_or(size, |(head, _)| *head);
            if src.read(&mut buf[..head])? != head {
                return Err(AxError::InvalidInput);
            }
            if head != size { src.advance_user(size - head); }
            if eligible && let Some((_, payload)) = parts.as_ref()
                && (matches!(cached, Some((_, true))) || Arc::strong_count(payload) > 1)
                && let Some(peer) = self.local_peer.lock().as_mut()
                && peer.burst_hint.is_none()
            {
                peer.burst_hint = Some(Arc::clone(payload));
            }
            Ok(parts)
        }) {
            Some(res) => res,
            None => {
                receiver.note_local_rx_pressure(2 * UDP_RX_SLOTS, 2 * UDP_RX_BUF_LEN);
                // No bytes have been consumed. Do not route a later datagram
                // around this queue through the separate smoltcp TX ring.
                if let Some(peer) = self.local_peer.lock().as_mut() {
                    peer.blocked_size = Some(size);
                }
                return Some(Err(AxError::WouldBlock));
            }
        };
        if let Err(err) = copied {
            return Some(Err(err));
        }
        if let Some((_, true)) = cached {
            if let Some(peer) = self.local_peer.lock().as_mut() {
                peer.blocked_size = None;
            }
        }
        drop(sockets);
        if was_empty {
            crate::device::LOOPBACK_POLL.wake();
        }
        Some(Ok(size))
    }

    // Wildcard listeners can still receive external datagrams. Keep their
    // device registration, but direct sends wake just the target UDP socket.
    fn arm_reader(&self, loopback_only: bool) -> bool {
        let waker = Waker::from(self.reader.clone());
        if !loopback_only {
            get_service().register_waker(self.general.device_mask(), &waker, false);
            poll_interfaces();
        }
        self.with_smol_socket(|socket| {
            if !socket.is_open() || socket.can_recv() {
                return false;
            }
            socket.register_owned_recv_waker(waker);
            true
        })
    }

    fn remote_endpoint(&self) -> AxResult<(IpEndpoint, IpAddress)> {
        match self.peer_addr.try_read() {
            Some(addr) => addr.ok_or(AxError::NotConnected),
            None => Err(AxError::NotConnected),
        }
    }
}

impl Configurable for UdpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> AxResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    **ttl = socket.hop_limit().unwrap_or(64);
                });
            }
            O::SendBuffer(size) => {
                **size = UDP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = self.with_smol_socket(|socket| socket.payload_recv_capacity());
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
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    socket.set_hop_limit(Some(*ttl));
                });
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for UdpSocket {
    fn bind(&self, local_addr: SocketAddrEx) -> AxResult {
        let mut local_addr = local_addr.into_ip()?;
        let mut guard = self.local_addr.write();

        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port()?);
        }
        if guard.is_some() {
            ax_bail!(InvalidInput, "already bound");
        }

        let local_endpoint = IpEndpoint::from(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };

        if !self.general.reuse_address() {
            // Check if the address is already in use
            SOCKET_SET.bind_check(IpProtocol::Udp, local_endpoint.addr, local_endpoint.port)?;
        }

        self.with_smol_socket(|socket| {
            socket.bind(endpoint).map_err(|e| match e {
                smol::BindError::InvalidState => ax_err_type!(InvalidInput, "already bound"),
                smol::BindError::Unaddressable => ax_err_type!(ConnectionRefused, "unaddressable"),
            })?;
            SOCKET_SET.invalidate_udp_peers();
            Ok::<(), AxError>(())
        })?;
        self.general
            .set_device_mask(get_service().device_mask_for(&endpoint));

        *guard = Some(local_endpoint);
        drop(guard);
        LOCAL_SPACE.wake();
        info!("UDP socket {}: bound on {}", self.handle, endpoint);
        Ok(())
    }

    fn connect(&self, remote_addr: SocketAddrEx) -> AxResult {
        let remote_addr = remote_addr.into_ip()?;
        let mut guard = self.peer_addr.write();
        if self.local_addr.read().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }

        let remote_addr = IpEndpoint::from(remote_addr);
        let src = source_address_for(&remote_addr.addr);
        self.with_smol_socket(|socket| {
            SOCKET_SET.invalidate_udp_peers();
            socket.set_connected_peer(remote_addr);
        });
        *guard = Some((remote_addr, src));
        drop(guard);
        LOCAL_SPACE.wake();
        debug!("UDP socket {}: connected to {}", self.handle, remote_addr);
        Ok(())
    }

    fn send(&self, mut src: impl Read + IoBuf, options: SendOptions) -> AxResult<usize> {
        let (remote_addr, source_addr) = match options.to {
            Some(addr) => {
                let addr = IpEndpoint::from(addr.into_ip()?);
                let src = source_address_for(&addr.addr);
                (addr, src)
            }
            None => self.remote_endpoint()?,
        };
        if remote_addr.port == 0 || remote_addr.addr.is_unspecified() {
            ax_bail!(InvalidInput, "invalid address");
        }

        let bound = *self.local_addr.read();
        if bound.is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        let local = IpAddr::from(remote_addr.addr).is_loopback();
        let short = src.remaining() <= crate::consts::STANDARD_MTU;
        let wait = SendWait { socket: self, local_full: Cell::new(false) };
        let mut send = || {
            if local {
                if let Some(result) =
                    self.try_local_send(&mut src, remote_addr, source_addr)
                {
                    wait.local_full.set(matches!(result, Err(AxError::WouldBlock)));
                    return result;
                }
                wait.local_full.set(false);
            }
            let result = crate::try_io(|| {
                self.with_smol_socket(|socket| {
                    if !socket.is_open() {
                        // not connected
                        Err(ax_err_type!(NotConnected))
                    } else if !socket.can_send() {
                        Err(AxError::WouldBlock)
                    } else {
                        let buf = socket
                            .send(
                                src.remaining(),
                                UdpMetadata {
                                    endpoint: remote_addr,
                                    local_address: Some(source_addr),
                                    meta: PacketMeta::default(),
                                },
                            )
                            .map_err(|e| match e {
                                smol::SendError::BufferFull => AxError::WouldBlock,
                                smol::SendError::Unaddressable => {
                                    ax_err_type!(ConnectionRefused, "unaddressable")
                                }
                            })?;
                        let read = src.read(buf)?;
                        assert_eq!(read, buf.len());
                        Ok(read)
                    }
                })
            });
            if result.is_ok() && crate::poll_interfaces_inner(local) {
                // Let the local reader drain its queue after crossing the high-water mark.
                axtask::yield_now();
            }
            result
        };
        // Waiting for our own receive queue with no timeout can deadlock a
        // single-threaded self-sender. Report backpressure to it directly.
        let self_send = local && bound.is_some_and(|a| {
            a.port == remote_addr.port && (a.addr.is_unspecified() || a.addr == remote_addr.addr)
        });
        let result = if options.flags.contains(crate::SendFlags::DONTWAIT)
            || (self_send && self.general.send_timeout().is_none())
        {
            send()
        } else {
            match self.general.send_poller(&wait, send) {
                Err(AxError::TimedOut) => Err(AxError::WouldBlock),
                result => result,
            }
        };
        if short && local && result.is_ok() {
            self.general.note_local_send();
        }
        result
    }

    fn recv(&self, mut dst: impl Write + IoBufMut, options: RecvOptions) -> AxResult<usize> {
        if self.local_addr.read().is_none() {
            ax_bail!(NotConnected);
        }

        let mut from = options.from;
        // An unconnected datagram socket can also be read without requesting
        // the sender address. A connected socket still filters its peer.
        let expected_remote = self.remote_endpoint().ok().map(|(addr, _)| addr);

        let capacity = dst.remaining_mut();
        let mut read = || {
            let mut dequeued = false;
            let result = self.with_rx_queue(|socket| {
                if !socket.is_open() {
                    // not bound
                    Err(ax_err_type!(NotConnected))
                } else if !socket.can_recv() {
                    Err(AxError::WouldBlock)
                } else {
                    if !options.flags.contains(RecvFlags::PEEK)
                        && socket.has_local_parts()
                        && dst.direct_rx_target().is_some()
                        && let Some((head, len, meta, pages)) = socket.take_local_parts(capacity)
                    {
                        dequeued = true;
                        if expected_remote.is_some_and(|expected| {
                            (!expected.addr.is_unspecified() && expected.addr != meta.endpoint.addr)
                                || (expected.port != 0 && expected.port != meta.endpoint.port)
                        }) {
                            return Err(AxError::WouldBlock);
                        }
                        if let Some(remote_addr) = from.as_deref_mut() {
                            *remote_addr = SocketAddrEx::Ip(meta.endpoint.into());
                        }
                        return write_parts(&mut dst, head, len, &pages);
                    }
                    let result = if options.flags.contains(RecvFlags::PEEK) {
                        socket.peek().map(|(data, meta)| (data, *meta))
                    } else {
                        let result = socket.recv();
                        dequeued = result.is_ok();
                        result
                    };
                    match result {
                        Ok((src, meta)) => {
                            if expected_remote.is_some_and(|expected| {
                                (!expected.addr.is_unspecified() && expected.addr != meta.endpoint.addr)
                                    || (expected.port != 0 && expected.port != meta.endpoint.port)
                            }) {
                                return Err(AxError::WouldBlock);
                            }
                            if let Some(remote_addr) = from.as_deref_mut() {
                                *remote_addr = SocketAddrEx::Ip(meta.endpoint.into());
                            }

                            let read = dst.write(src)?;
                            if read < src.len() {
                                warn!("UDP message truncated: {} -> {} bytes", src.len(), read);
                            }

                            Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
                                src.len()
                            } else {
                                read
                            })
                        }
                        Err(smol::RecvError::Exhausted) => Err(AxError::WouldBlock),
                        Err(smol::RecvError::Truncated) => {
                            unreachable!("UDP socket recv never returns Err(Truncated)")
                        }
                    }
                }
            });
            // A wake can immediately schedule a sender. Release SOCKET_SET
            // first, including after a truncated packet or user-copy error.
            if dequeued {
                LOCAL_SPACE.wake();
            }
            result
        };
        if options.flags.contains(RecvFlags::DONTWAIT) {
            return crate::try_io(read);
        }
        if self.general.can_handoff(capacity) {
            let lo = IpAddress::Ipv4(Ipv4Addr::LOCALHOST);
            let loopback_only = self.local_addr.read().is_some_and(|addr| addr.addr == lo)
                || self.remote_endpoint().is_ok_and(|(addr, _)| addr.addr == lo);
            let recent_local = self.local_peer.lock().as_ref().is_some_and(|peer| peer.dest.addr == lo);
            if loopback_only || recent_local {
                // A wildcard receiver cannot rely solely on the loopback
                // queue. Let a just-reserved peer run before starting a
                // potentially expensive NIC registration and poll.
                if !loopback_only && self.general.take_local_send() {
                    match read() {
                        Err(AxError::WouldBlock) => axtask::yield_now(),
                        result => return result,
                    }
                }
                let result = self.reader.recv(|| self.arm_reader(loopback_only), &mut read);
                if !matches!(result, Err(AxError::WouldBlock)) {
                    return result;
                }
            }
        }
        self.general.recv_ip(self, capacity, read)
    }

    fn local_addr(&self) -> AxResult<SocketAddrEx> {
        match self.local_addr.try_read() {
            Some(addr) => addr
                .map(Into::into)
                .map(SocketAddrEx::Ip)
                .ok_or(AxError::NotConnected),
            None => Err(AxError::NotConnected),
        }
    }

    fn peer_addr(&self) -> AxResult<SocketAddrEx> {
        self.remote_endpoint()
            .map(|it| it.0.into())
            .map(SocketAddrEx::Ip)
    }

    fn shutdown(&self, _how: Shutdown) -> AxResult {
        // TODO(mivik): shutdown
        poll_interfaces();

        self.with_smol_socket(|socket| {
            debug!("UDP socket {}: shutting down", self.handle);
            SOCKET_SET.invalidate_udp_peers();
            socket.close();
        });
        LOCAL_SPACE.wake();
        Ok(())
    }
}

impl UdpSocket {
    pub(crate) fn try_select(&self, read: bool, write: bool) -> Option<(bool, bool)> {
        if self.local_addr.try_read()?.is_none() { return Some((false, false)); }
        let sockets = SOCKET_SET.inner.try_lock()?;
        let socket = sockets.get::<smol::Socket>(self.handle);
        let readable = read && socket.can_recv();
        if !write || !socket.can_send() { return Some((readable, false)); }
        let writable = self.local_peer.try_lock()?.as_ref().is_none_or(|peer| {
            peer.generation != SOCKET_SET.udp_generation()
                || peer.blocked_size.is_none_or(|size| {
                    sockets.get::<smol::Socket>(peer.handle).can_receive_local(size)
                })
        });
        Some((readable, writable))
    }

    pub(crate) fn readiness(&self) -> IoEvents {
        if self.local_addr.read().is_none() {
            return IoEvents::empty();
        }

        let mut events = IoEvents::empty();
        let sockets = SOCKET_SET.inner.lock();
        let socket = sockets.get::<smol::Socket>(self.handle);
        events.set(IoEvents::IN, socket.can_recv());
        let local_ready = self.local_peer.lock().as_ref().is_none_or(|peer| {
            peer.generation != SOCKET_SET.udp_generation()
                || peer.blocked_size.is_none_or(|size| {
                    sockets.get::<smol::Socket>(peer.handle).can_receive_local(size)
                })
        });
        events.set(IoEvents::OUT, socket.can_send() && local_ready);
        events
    }
    pub(crate) fn register_in_batch(
        &self,
        context: &mut Context<'_>,
        events: IoEvents,
        registered_mask: &mut u64,
    ) {
        if events.contains(IoEvents::OUT) && self.local_peer.lock().is_some() {
            LOCAL_SPACE.register(context.waker());
        }
        if events.intersects(IoEvents::IN | IoEvents::OUT) {
            let mask = self.general.device_mask();
            let key = (mask as u64) | (1u64 << 32);
            if (*registered_mask & key) != key {
                get_service().register_waker(mask, context.waker(), true);
                *registered_mask |= key;
            }
        }
    }
}

impl Pollable for UdpSocket {
    fn poll(&self) -> IoEvents {
        poll_interfaces();
        self.readiness()
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        self.register_in_batch(context, events, &mut 0);
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        self.shutdown(Shutdown::Both).ok();
        SOCKET_SET.remove(self.handle);
    }
}

fn get_ephemeral_port() -> AxResult<u16> {
    const PORT_START: u16 = 0xc000;
    const PORT_END: u16 = 0xffff;
    static CURR: Mutex<u16> = Mutex::new(PORT_START);
    let mut curr = CURR.lock();

    let port = *curr;
    if *curr == PORT_END {
        *curr = PORT_START;
    } else {
        *curr += 1;
    }
    Ok(port)
}
