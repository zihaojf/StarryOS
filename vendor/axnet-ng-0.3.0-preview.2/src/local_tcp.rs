//! Connected IPv4 loopback streams. Each end reads one ring and writes the
//! other. A pending accept owns the server end just like an accepted socket.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    mem,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Waker,
};

use axerrno::{AxError, AxResult};
use axio::prelude::*;
use axpoll::{IoEvents, PollSet};
use axsync::{Mutex, spin::SpinNoIrq};
use smoltcp::{socket::tcp as smol, wire::IpEndpoint};

pub type DirectRxCopyFn = fn(
    &axtask::AxTaskRef,
    usize,
    usize,
    &mut dyn FnMut(&mut [u8]) -> AxResult<usize>,
) -> Option<AxResult<usize>>;

static DIRECT_RX_COPY: AtomicUsize = AtomicUsize::new(0);

/// Registers the kernel direct-copy callback for single-copy loopback TCP handoff.
pub fn register_direct_rx(f: DirectRxCopyFn) {
    DIRECT_RX_COPY.store(f as usize, Ordering::Release);
}

#[inline]
fn direct_rx_fn() -> Option<DirectRxCopyFn> {
    let addr = DIRECT_RX_COPY.load(Ordering::Acquire);
    (addr != 0).then(|| unsafe { core::mem::transmute::<usize, DirectRxCopyFn>(addr) })
}

pub type StageTxFn = fn(usize, usize, &mut Vec<usize>) -> usize;
pub type ReleaseTxFn = fn(&[usize]);
pub type PhysToVirtFn = fn(usize) -> *const u8;
pub type MatchStagedFn = fn(usize, &[usize], bool) -> bool;
pub type MatchStagedIdFn = fn(u64, usize, &[usize], bool) -> bool;

static MATCH_STAGED: AtomicUsize = AtomicUsize::new(0);
static MATCH_STAGED_ID: AtomicUsize = AtomicUsize::new(0);
static NEXT_BATCH_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Registers an optional ID-keyed fast matcher for immutable `CowFrames`.
///
/// # Safety
/// Register once at boot before networking starts.
pub unsafe fn register_staged_match_id(f: MatchStagedIdFn) {
    MATCH_STAGED_ID.store(f as usize, Ordering::Release);
}

#[inline(always)]
pub(crate) fn next_batch_id() -> u64 {
    NEXT_BATCH_ID.fetch_add(1, Ordering::Relaxed)
}

static STAGE_TX: AtomicUsize = AtomicUsize::new(0);
static RELEASE_TX: AtomicUsize = AtomicUsize::new(0);
static PHYS_TO_VIRT: AtomicUsize = AtomicUsize::new(0);

/// Registers kernel callbacks for staged loopback sends.
///
/// # Safety
/// Register once at boot before networking starts. Each entry returned by
/// `stage` must pin an immutable 4 KiB COW frame, readable through its
/// kernel linear mapping from `phys_to_virt` until `release` drops that pin.
/// The match callback must verify current permissions and frame identity
/// for every user page, including write access to a receive buffer.
pub unsafe fn register_staged_tx(
    stage: StageTxFn,
    release: ReleaseTxFn,
    phys_to_virt: PhysToVirtFn,
    matches: MatchStagedFn,
) {
    MATCH_STAGED.store(matches as usize, Ordering::Release);
    STAGE_TX.store(stage as usize, Ordering::Release);
    RELEASE_TX.store(release as usize, Ordering::Release);
    PHYS_TO_VIRT.store(phys_to_virt as usize, Ordering::Release);
}

#[inline]
pub(crate) fn staged_tx_fns() -> Option<(StageTxFn, PhysToVirtFn)> {
    let s = STAGE_TX.load(Ordering::Acquire);
    let p = PHYS_TO_VIRT.load(Ordering::Acquire);
    (s != 0 && p != 0).then(|| unsafe {
        (
            core::mem::transmute::<usize, StageTxFn>(s),
            core::mem::transmute::<usize, PhysToVirtFn>(p),
        )
    })
}

pub(crate) struct CowFrames(pub(crate) Vec<usize>, pub(crate) u64);

impl CowFrames {
    #[inline(always)]
    pub(crate) fn new(pages: Vec<usize>) -> Self {
        Self(pages, next_batch_id())
    }

    /// Only accept an exact match of complete pages. In particular, a
    /// partially consumed queue entry must never skip its leading offset.
    fn matches(&self, va: usize, len: usize, rx: bool) -> bool {
        if len != self.0.len() * 4096 || va & 4095 != 0 {
            return false;
        }
        self.matches_pages(va, self.0.len(), rx)
    }

    /// Check a prefix while its frame references are still held. The caller
    /// must copy partial receive pages and account for any inline prefix.
    pub(crate) fn matches_pages(&self, va: usize, count: usize, rx: bool) -> bool {
        let Some(frames) = self.0.get(..count) else { return false };
        let fast = MATCH_STAGED_ID.load(Ordering::Acquire);
        if fast != 0 {
            // SAFETY: only register_staged_match_id publishes a MatchStagedIdFn.
            let matches = unsafe { core::mem::transmute::<usize, MatchStagedIdFn>(fast) };
            return matches(self.1, va, frames, rx);
        }
        let addr = MATCH_STAGED.load(Ordering::Acquire);
        if addr == 0 {
            return false;
        }
        // SAFETY: only register_staged_tx publishes a MatchStagedFn.
        let matches = unsafe { core::mem::transmute::<usize, MatchStagedFn>(addr) };
        matches(va, frames, rx)
    }
}

impl Drop for CowFrames {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let r = RELEASE_TX.load(Ordering::Acquire);
            if r != 0 {
                let release = unsafe { core::mem::transmute::<usize, ReleaseTxFn>(r) };
                release(&self.0);
            }
        }
    }
}

enum StagedItem {
    Cow {
        frames: Arc<CowFrames>,
        offset: usize,
        len: usize,
        /// Additional complete repetitions of `(frames, 0..frames.0.len()*4096)`
        /// queued directly behind the head copy without extra queue entries or pins.
        tail_reps: usize,
    },
    Inline {
        data: Vec<u8>,
        offset: usize,
    },
}

struct DirectRx {
    task: axtask::AxTaskRef,
    va: usize,
    len: usize,
}

use crate::{
    Shutdown,
    general::ShortReader,
    tcp::{TcpBuffers, recycle_buffers},
};

pub(crate) const MSS: usize = crate::consts::LOOPBACK_MTU - 40;

const REPEATED_WINDOW_MULT: usize = 6;

struct Stream {
    bytes: smol::SocketBuffer<'static>,
    staged: VecDeque<StagedItem>,
    staged_bytes: usize,
    fin: bool,
    read_closed: bool,
    allow_repeated_ext: bool,
}

impl Stream {
    // A direct connection has no intermediate TCP stack queue. For a
    // staged transfer, account for the send and receive windows together.
    // Keep plain copies on the original ring and allocate no extra ring.
    #[inline]
    fn base_staged_cap(&self) -> usize {
        self.bytes.capacity().saturating_add(crate::consts::TCP_TX_BUF_LEN)
    }

    #[inline]
    fn staged_room(&self) -> usize {
        self.base_staged_cap().saturating_sub(self.staged_bytes)
    }

    /// Extended logical window allowed when the queue holds a single
    /// coalesced immutable `Cow` frame group (same pinned physical pages).
    #[inline]
    fn repeated_staged_room(&self) -> usize {
        if self.allow_repeated_ext
            && self.bytes.is_empty()
            && self.staged.len() == 1
            && let Some(StagedItem::Cow { frames, .. }) = self.staged.back()
        {
            let unit = frames.0.len() * 4096;
            if unit >= 16384 && unit <= self.base_staged_cap() {
                return self
                    .base_staged_cap()
                    .saturating_mul(REPEATED_WINDOW_MULT)
                    .saturating_sub(self.staged_bytes);
            }
        }
        0
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.bytes.is_full()
            || (self.staged_bytes != 0
                && self.staged_room() == 0
                && self.repeated_staged_room() == 0)
    }
}

struct Channel {
    stream: Mutex<Stream>,
    readers: PollSet,
    short: ShortReader,
    writers: PollSet,
    direct_rx: SpinNoIrq<Option<DirectRx>>,
    direct_rx_busy: AtomicBool,
    direct_rx_filled: AtomicUsize,
}

impl Channel {
    fn new(bytes: smol::SocketBuffer<'static>) -> Self {
        Self {
            stream: Mutex::new(Stream {
                bytes,
                staged: VecDeque::new(),
                staged_bytes: 0,
                fin: false,
                read_closed: false,
                allow_repeated_ext: true,
            }),
            readers: PollSet::new(),
            short: ShortReader::new(),
            writers: PollSet::new(),
            direct_rx: SpinNoIrq::new(None),
            direct_rx_busy: AtomicBool::new(false),
            direct_rx_filled: AtomicUsize::new(0),
        }
    }

    fn notify_readers(&self) {
        self.short.notify();
        self.readers.wake();
    }

    fn detach(&mut self) -> smol::SocketBuffer<'static> {
        let stream = self.stream.get_mut();
        stream.staged.clear();
        stream.staged_bytes = 0;
        stream.allow_repeated_ext = true;
        let mut buf = mem::replace(&mut stream.bytes, smol::SocketBuffer::new(Vec::new()));
        buf.clear();
        buf
    }

    fn close(&self, read: bool) {
        let mut stream = self.stream.lock();
        let bit = if read {
            &mut stream.read_closed
        } else {
            &mut stream.fin
        };
        if !mem::replace(bit, true) {
            drop(stream);
            self.notify_readers();
            self.writers.wake();
        }
    }
}

struct Pair([Channel; 2]);

impl Drop for Pair {
    fn drop(&mut self) {
        recycle_buffers((self.0[0].detach(), self.0[1].detach()));
    }
}

pub(crate) struct Endpoint {
    pair: Arc<Pair>,
    side: usize,
    pub local: IpEndpoint,
    pub peer: IpEndpoint,
}

impl Endpoint {
    pub fn pair(local: IpEndpoint, peer: IpEndpoint, buffers: TcpBuffers) -> (Self, Self) {
        let pair = Arc::new(Pair([Channel::new(buffers.0), Channel::new(buffers.1)]));
        (
            Self {
                pair: pair.clone(),
                side: 0,
                local,
                peer,
            },
            Self {
                pair,
                side: 1,
                local: peer,
                peer: local,
            },
        )
    }

    fn rx(&self) -> &Channel {
        &self.pair.0[self.side]
    }

    fn tx(&self) -> &Channel {
        &self.pair.0[1 - self.side]
    }

    pub fn state(&self) -> smol::State {
        let sent_fin = self.tx().stream.lock().fin;
        let received_fin = self.rx().stream.lock().fin;
        match (sent_fin, received_fin) {
            (false, false) => smol::State::Established,
            (true, false) => smol::State::FinWait2,
            (false, true) => smol::State::CloseWait,
            (true, true) => smol::State::Closed,
        }
    }

    // select observes HUP as readable. Here HUP implies EOF, which is
    // already included in IN. Inspect only the requested directions.
    #[inline]
    pub(crate) fn try_select(&self, read: bool, write: bool) -> Option<(bool, bool)> {
        let r = if read {
            let rx = self.rx().stream.try_lock()?;
            rx.fin || rx.read_closed || !rx.bytes.is_empty() || rx.staged_bytes != 0
        } else { false };
        let w = if write {
            let tx = self.tx().stream.try_lock()?;
            tx.fin || tx.read_closed || !tx.is_full()
        } else { false };
        Some((r, w))
    }

    pub fn readiness(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let rx = self.rx().stream.lock();
        let eof = rx.fin || rx.read_closed;
        events.set(IoEvents::IN, eof || !rx.bytes.is_empty() || rx.staged_bytes != 0);
        events.set(IoEvents::RDHUP, eof);
        drop(rx);
        let tx = self.tx().stream.lock();
        events.set(IoEvents::OUT, tx.fin || tx.read_closed || !tx.is_full());
        events.set(IoEvents::HUP, eof && (tx.fin || tx.read_closed));
        events
    }

    pub fn register(&self, waker: &Waker, events: IoEvents) {
        if events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP) {
            self.rx().readers.register(waker);
        }
        if events.intersects(IoEvents::OUT | IoEvents::HUP) {
            self.tx().writers.register(waker);
        }
    }

    pub fn send(&self, src: &mut (impl Read + IoBuf), sent: &mut usize) -> AxResult {
        let channel = self.tx();
        let mut stream = channel.stream.lock();
        if stream.fin || stream.read_closed {
            return Err(AxError::BrokenPipe);
        }
        if axtask::SINGLE_CPU
            && src.remaining() >= 4096
            && stream.bytes.is_empty()
            && stream.staged_bytes == 0
            && let Some(copy_fn) = direct_rx_fn()
            && let Some(drx) = channel.direct_rx.lock().take()
        {
            channel.direct_rx_busy.store(true, Ordering::Release);
            drop(stream);
            let copy_res = copy_fn(&drx.task, drx.va, drx.len, &mut |dst| src.read(dst));
            match copy_res {
                Some(Ok(n)) if n > 0 => {
                    channel.direct_rx_filled.store(n, Ordering::Release);
                    channel.direct_rx_busy.store(false, Ordering::Release);
                    channel.notify_readers();
                    *sent += n;
                    return Ok(());
                }
                Some(Err(err)) => {
                    channel.direct_rx_busy.store(false, Ordering::Release);
                    channel.notify_readers();
                    return Err(err);
                }
                _ => {
                    channel.direct_rx_busy.store(false, Ordering::Release);
                    stream = channel.stream.lock();
                    if stream.fin || stream.read_closed {
                        return Err(AxError::BrokenPipe);
                    }
                }
            }
        }
        let start = *sent;
        let mut stage_result = Ok(());
        if stream.bytes.is_empty()
            && let Some((stage_fn, _)) = staged_tx_fns()
        {
            while src.remaining() >= 16384
                && let Some((va, len)) = src.user_slice()
            {
                let avail = stream.staged_room();
                let ext = avail.max(stream.repeated_staged_room());
                if ext < 16384 {
                    break;
                }
                // Borrow pins only from this live queue. An intervening
                // COW, unmap or permission change invalidates the match.
                let matched_len = if let Some(StagedItem::Cow { frames, .. }) = stream.staged.back() {
                    let cap_len = len.min(ext);
                    frames.matches(va, cap_len, false).then_some(cap_len)
                } else {
                    None
                };
                if let Some(n) = matched_len {
                    if let Some(StagedItem::Cow { frames, offset, len: back_len, tail_reps }) =
                        stream.staged.back_mut()
                        && *offset == 0
                        && *back_len == n
                        && n == frames.0.len() * 4096
                    {
                        *tail_reps += 1;
                        stream.staged_bytes += n;
                        src.advance_user(n);
                        *sent += n;
                        continue;
                    }
                    if avail >= n
                        && let Some(StagedItem::Cow { frames, .. }) = stream.staged.back()
                    {
                        let frames = Arc::clone(frames);
                        stream.staged.push_back(StagedItem::Cow {
                            frames,
                            offset: va & 4095,
                            len: n,
                            tail_reps: 0,
                        });
                        stream.staged_bytes += n;
                        src.advance_user(n);
                        *sent += n;
                        continue;
                    }
                }
                if avail < 16384 {
                    stream.allow_repeated_ext = false;
                    break;
                }
                let cap_len = len.min(avail);
                drop(stream);
                let mut raw_frames = Vec::new();
                let n = stage_fn(va, cap_len, &mut raw_frames);
                let frames = (n != 0).then(|| Arc::new(CowFrames::new(raw_frames)));
                stream = channel.stream.lock();
                if stream.fin || stream.read_closed {
                    drop(stream);
                    return Err(AxError::BrokenPipe);
                }
                let Some(frames) = frames else { break };
                if !stream.bytes.is_empty() || n > stream.staged_room() {
                    break;
                }
                stream.staged.push_back(StagedItem::Cow {
                    frames,
                    offset: va & 4095,
                    len: n,
                    tail_reps: 0,
                });
                stream.staged_bytes += n;
                src.advance_user(n);
                *sent += n;
            }
        }
        let result = loop {
            if src.remaining() == 0 {
                break stage_result;
            }
            if stream.is_full() {
                // Let the poller retry the unsent suffix of a blocking write.
                // TcpSocket::send returns any queued prefix on interruption,
                // timeout or a nonblocking WouldBlock.
                break Err(AxError::WouldBlock);
            }
            if !stream.staged.is_empty() {
                let avail = stream.staged_room();
                if avail == 0 {
                    stream.allow_repeated_ext = false;
                    break Err(AxError::WouldBlock);
                }
                let want = src.remaining().min(avail);
                let mut data = alloc::vec![0u8; want];
                let res = src.read(&mut data);
                match res {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        data.truncate(n);
                        stream.staged_bytes += n;
                        stream.staged.push_back(StagedItem::Inline { data, offset: 0 });
                        *sent += n;
                    }
                    Err(err) => {
                        stage_result = Err(err);
                        break if *sent != start { Ok(()) } else { stage_result };
                    }
                }
                continue;
            }
            let (_, result) = stream.bytes.enqueue_many_with(|buf| {
                let result = src.read(buf);
                (result.unwrap_or(0), result)
            });
            match result {
                Ok(0) => break Ok(()),
                Ok(n) => *sent += n,
                Err(err) => break if *sent != start { Ok(()) } else { Err(err) },
            }
        };
        drop(stream);
        if *sent != start {
            channel.notify_readers();
        }
        result
    }

    /// Commit exactly one complete staged entry without allocating, waking
    /// poll callbacks, or retiring the last frame pin under IRQ exclusion.
    /// Nothing has been committed if any test fails.
    pub(crate) fn try_staged_io(
        &self, va: usize, len: usize, write: bool, nonblock: bool,
    ) -> Option<AxResult<usize>> {
        let channel = if write { self.tx() } else { self.rx() };
        let mut stream = channel.stream.try_lock()?;
        if !stream.bytes.is_empty() || stream.staged_bytes == 0 {
            return None;
        }
        if write {
            if stream.fin || stream.read_closed { return None; }
            // No space for even one byte. Just like send(), only report
            // WouldBlock for a nonblocking socket. A partial window, FIN,
            // fault or pending wait still takes the regular path.
            let avail = stream.staged_room();
            let eff_room = avail.max(stream.repeated_staged_room());
            if eff_room == 0 && nonblock {
                return Some(Err(AxError::WouldBlock));
            }
            if eff_room < len || channel.readers.has_waiters() {
                return None;
            }
            let can_push = avail >= len && stream.staged.len() < stream.staged.capacity();
            let Some(StagedItem::Cow { frames, offset, len: back_len, tail_reps }) =
                stream.staged.back_mut()
                else { return None };
            if !frames.matches(va, len, false) {
                return None;
            }
            if *offset == 0 && *back_len == len && len == frames.0.len() * 4096 {
                *tail_reps += 1;
            } else {
                if !can_push {
                    return None;
                }
                let frames = Arc::clone(frames);
                stream.staged.push_back(StagedItem::Cow { frames, offset: 0, len, tail_reps: 0 });
            }
            stream.staged_bytes += len;
            drop(stream);
            channel.short.notify();
        } else {
            if channel.writers.has_waiters() {
                return None;
            }
            let Some(StagedItem::Cow { frames, offset: 0, len: queued, tail_reps }) =
                stream.staged.front_mut()
                else { return None };
            if *queued != len || !frames.matches(va, len, true) {
                return None;
            }
            if *tail_reps > 0 {
                *tail_reps -= 1;
            } else {
                if Arc::strong_count(frames) < 2 {
                    return None;
                }
                stream.staged.pop_front();
            }
            stream.staged_bytes -= len;
            if stream.staged_bytes < stream.base_staged_cap() {
                stream.allow_repeated_ext = true;
            }
        }
        Some(Ok(len))
    }

    pub fn finish_read(&self) {
        self.rx().short.finish();
    }

    pub fn try_send(
        &self,
        len: usize,
        nonblock: bool,
        copy: impl FnOnce(&mut [u8]) -> bool,
    ) -> Option<AxResult<usize>> {
        let channel = self.tx();
        let mut stream = channel.stream.try_lock()?;
        if stream.fin || stream.read_closed {
            return Some(Err(AxError::BrokenPipe));
        }
        if stream.staged_bytes != 0 {
            return None;
        }
        if stream.bytes.is_full() {
            return nonblock.then_some(Err(AxError::WouldBlock));
        }
        // Poll callbacks can do arbitrary work. In the UP IRQ-off loop
        // only a single scheduler handoff is allowed.
        if channel.readers.has_waiters() {
            return None;
        }
        // A split reservation or a fault must not expose a prefix.
        // Delegate wraparound, short writes and blocking to send().
        let (n, ()) = stream.bytes.enqueue_many_with(|dst| {
            if dst.len() >= len && copy(&mut dst[..len]) {
                (len, ())
            } else {
                (0, ())
            }
        });
        if n == 0 {
            return None;
        }
        drop(stream);
        channel.short.notify();
        Some(Ok(n))
    }

    /// Lock the TX ring once for an in-assembly UP IRQ-off `sendto` burst.
    #[inline]
    pub fn try_begin_tx_burst(&self) -> Option<LocalTcpTxBurst<'_>> {
        let channel = self.tx();
        let mut stream = channel.stream.try_lock()?;
        if stream.fin || stream.read_closed || stream.staged_bytes != 0 {
            return None;
        }
        let (ptr, room) = stream.bytes.contiguous_free_slice();
        if room < 512 {
            return None;
        }
        Some(LocalTcpTxBurst { channel, stream, ptr, room })
    }

    /// Expose only the current occupied span. A socket with queued page
    /// fragments or blocked writers uses the ordinary receive/wakeup path.
    pub fn try_begin_rx_burst(&self) -> Option<LocalTcpRxBurst<'_>> {
        let channel = self.rx();
        let stream = channel.stream.try_lock()?;
        if stream.read_closed || stream.staged_bytes != 0 || channel.writers.has_waiters() {
            return None;
        }
        let len = stream.bytes.get_allocated(0, stream.bytes.len()).len();
        if len < 512 { return None; }
        Some(LocalTcpRxBurst { channel, stream, len })
    }

    pub fn try_recv(
        &self,
        len: usize,
        peek: bool,
        nonblock: impl FnOnce() -> bool,
        may_park: impl FnOnce() -> bool,
        copy: impl FnOnce(&[u8], core::net::SocketAddr) -> bool,
    ) -> Option<crate::LoopbackRead> {
        let channel = self.rx();
        let mut stream = channel.stream.try_lock()?;
        if stream.staged_bytes != 0 {
            return None;
        }
        if stream.bytes.is_empty() && !(stream.fin || stream.read_closed) {
            // A ready stream or EOF needs no socket-mode load.
            if nonblock() {
                return Some(crate::LoopbackRead::Done(Err(AxError::WouldBlock)));
            }
            return (may_park() && channel.short.reserve()).then_some(crate::LoopbackRead::Park);
        }
        if !peek && channel.writers.has_waiters() {
            return None;
        }
        let data = stream.bytes.get_allocated(0, len);
        let n = data.len();
        // Preserve the regular receive path's handling of a wrapped ring.
        if n < len.min(stream.bytes.len()) {
            return None;
        }
        if !copy(data, self.peer.into()) {
            return None;
        }
        if !peek && n != 0 {
            stream.bytes.dequeue_allocated(n);
            drop(stream);
            channel.writers.wake();
        }
        Some(crate::LoopbackRead::Done(Ok(n)))
    }

    pub fn recv_short(&self, dst: &mut (impl Write + IoBufMut), peek: bool) -> AxResult<usize> {
        let rx = self.rx();
        let target = if !peek && axtask::SINGLE_CPU && direct_rx_fn().is_some() {
            dst.direct_rx_target()
        } else {
            None
        };
        let res = rx.short.recv(
            || {
                rx.stream.try_lock().is_some_and(|s| {
                    let empty = !s.fin && !s.read_closed && s.bytes.is_empty() && s.staged_bytes == 0;
                    if empty && let Some((va, len)) = target {
                        rx.direct_rx_filled.store(0, Ordering::Release);
                        *rx.direct_rx.lock() = Some(DirectRx {
                            task: axtask::current().clone(),
                            va,
                            len,
                        });
                    }
                    empty
                })
            },
            || {
                if target.is_some() {
                    while rx.direct_rx_busy.load(Ordering::Acquire) {
                        axtask::yield_now();
                    }
                    let filled = rx.direct_rx_filled.swap(0, Ordering::AcqRel);
                    if filled > 0 {
                        dst.advance_direct_rx(filled);
                        return Ok(filled);
                    }
                }
                self.recv(dst, peek)
            },
        );
        if target.is_some() {
            rx.direct_rx.lock().take();
            while rx.direct_rx_busy.load(Ordering::Acquire) {
                axtask::yield_now();
            }
            let filled = rx.direct_rx_filled.swap(0, Ordering::AcqRel);
            if filled > 0 {
                dst.advance_direct_rx(filled);
                return Ok(filled);
            }
        }
        res
    }

    pub fn recv_blocking(
        &self,
        dst: &mut (impl Write + IoBufMut),
        peek: bool,
        poller: impl FnOnce(&mut dyn FnMut() -> AxResult<usize>) -> AxResult<usize>,
    ) -> AxResult<usize> {
        let rx = self.rx();
        let target = if !peek && axtask::SINGLE_CPU && direct_rx_fn().is_some() {
            dst.direct_rx_target()
        } else {
            None
        };
        if target.is_none() {
            return poller(&mut || self.recv(dst, peek));
        }
        struct ClearGuard<'a>(&'a Channel);
        impl Drop for ClearGuard<'_> {
            fn drop(&mut self) {
                self.0.direct_rx.lock().take();
                while self.0.direct_rx_busy.load(Ordering::Acquire) {
                    axtask::yield_now();
                }
            }
        }
        let guard = ClearGuard(rx);
        let res = poller(&mut || {
            while rx.direct_rx_busy.load(Ordering::Acquire) {
                axtask::yield_now();
            }
            let filled = rx.direct_rx_filled.swap(0, Ordering::AcqRel);
            if filled > 0 {
                dst.advance_direct_rx(filled);
                return Ok(filled);
            }
            match self.recv(dst, peek) {
                Err(AxError::WouldBlock) => {
                    if let Some((va, len)) = target
                        && let Some(s) = rx.stream.try_lock()
                    {
                        if !s.fin && !s.read_closed && s.bytes.is_empty() && s.staged_bytes == 0 {
                            rx.direct_rx_filled.store(0, Ordering::Release);
                            *rx.direct_rx.lock() = Some(DirectRx {
                                task: axtask::current().clone(),
                                va,
                                len,
                            });
                        } else {
                            drop(s);
                            return self.recv(dst, peek);
                        }
                    }
                    Err(AxError::WouldBlock)
                }
                other => other,
            }
        });
        drop(guard);
        let filled = rx.direct_rx_filled.swap(0, Ordering::AcqRel);
        if filled > 0 {
            dst.advance_direct_rx(filled);
            return Ok(filled);
        }
        res
    }

    pub fn recv(&self, dst: &mut (impl Write + IoBufMut), peek: bool) -> AxResult<usize> {
        let channel = self.rx();
        let mut stream = channel.stream.lock();
        if dst.remaining_mut() == 0 {
            return Ok(0);
        }
        if stream.bytes.is_empty() && stream.staged.is_empty() {
            return if stream.fin || stream.read_closed {
                Ok(0)
            } else {
                Err(AxError::WouldBlock)
            };
        }
        let mut total = 0;
        while dst.remaining_mut() != 0 {
            let data = stream.bytes.get_allocated(0, dst.remaining_mut());
            let data_len = data.len();
            if data_len == 0 {
                break;
            }
            let n = match dst.write(data) {
                Ok(n) => n,
                Err(_) if total != 0 => break,
                Err(err) => return Err(err),
            };
            if n == 0 {
                break;
            }
            if !peek {
                stream.bytes.dequeue_allocated(n);
            }
            total += n;
            if peek || n < data_len {
                break;
            }
        }
        // Keep the common single retirement off the heap. Drop the last
        // owner after unlocking the stream, including on partial faults.
        let mut retired = (None, Vec::new());
        if dst.remaining_mut() != 0 && stream.bytes.is_empty() && !stream.staged.is_empty() {
            let p2v = staged_tx_fns().map(|(_, p)| p);
            let mut peek_idx = 0usize;
            let mut peek_rep = 0usize;
            let mut consumed_staged = 0usize;
            while dst.remaining_mut() != 0 {
                let item = if peek {
                    match stream.staged.get_mut(peek_idx) {
                        Some(item) => item,
                        None => break,
                    }
                } else {
                    match stream.staged.front_mut() {
                        Some(item) => item,
                        None => break,
                    }
                };
                match item {
                    StagedItem::Cow { frames, offset, len, tail_reps } => {
                        let Some(p2v) = p2v else { break };
                        let (mut item_off, mut item_rem) = if peek && peek_rep > 0 {
                            (0usize, frames.0.len() * 4096)
                        } else {
                            (*offset, *len)
                        };
                        // The destination may already own these very same
                        // read-only frames. Validate while the queue pins
                        // every byte. PEEK has exactly the same data path.
                        let batch = if item_off == 0
                            && let Some((va, room)) = dst.direct_rx_target()
                            && room >= item_rem
                            && frames.matches(va, item_rem, true)
                        {
                            dst.advance_direct_rx(item_rem);
                            Some(item_rem)
                        } else {
                            let mut slices: [&[u8]; 33] = [&[]; 33];
                            let mut count = 0usize;
                            let mut batch_rem = item_rem.min(dst.remaining_mut());
                            let mut scan_off = item_off;
                            while batch_rem > 0 && count < slices.len() {
                                let page_idx = scan_off >> 12;
                                let in_page = scan_off & 4095;
                                let chunk_len = batch_rem.min(4096 - in_page);
                                let ptr = unsafe { p2v(frames.0[page_idx]).add(in_page) };
                                slices[count] = unsafe { core::slice::from_raw_parts(ptr, chunk_len) };
                                count += 1;
                                scan_off += chunk_len;
                                batch_rem -= chunk_len;
                            }
                            // SAFETY: the queued CowFrames keep every direct-map
                            // slice pinned and immutable, including during PEEK.
                            if count > 1 {
                                unsafe { dst.write_staged_pages(&slices[..count]) }
                                    .and_then(Result::ok)
                            } else {
                                None
                            }
                        };
                        if let Some(n) = batch.filter(|&n| n > 0) {
                            total += n;
                            item_off += n;
                            item_rem -= n;
                            if !peek {
                                consumed_staged += n;
                            }
                        } else {
                            while item_rem > 0 && dst.remaining_mut() > 0 {
                                let page_idx = item_off >> 12;
                                let in_page = item_off & 4095;
                                let chunk_len =
                                    item_rem.min(4096 - in_page).min(dst.remaining_mut());
                                let ptr = unsafe { p2v(frames.0[page_idx]).add(in_page) };
                                let slice = unsafe { core::slice::from_raw_parts(ptr, chunk_len) };
                                let n = match dst.write(slice) {
                                    Ok(n) => n,
                                    Err(_) if total != 0 => {
                                        if !peek {
                                            *offset = item_off;
                                            *len = item_rem;
                                            stream.staged_bytes -= consumed_staged;
                                        }
                                        drop(stream);
                                        drop(retired);
                                        if !peek && total != 0 {
                                            channel.writers.wake();
                                        }
                                        return Ok(total);
                                    }
                                    Err(err) => return Err(err),
                                };
                                if n == 0 {
                                    break;
                                }
                                total += n;
                                item_off += n;
                                item_rem -= n;
                                if !peek {
                                    consumed_staged += n;
                                }
                                if n < chunk_len {
                                    break;
                                }
                            }
                        }
                        if !peek {
                            if item_rem == 0 {
                                if *tail_reps > 0 {
                                    *tail_reps -= 1;
                                    *offset = 0;
                                    *len = frames.0.len() * 4096;
                                } else if let Some(StagedItem::Cow { frames, .. }) = stream.staged.pop_front() {
                                    if let Some(prev) = retired.0.replace(frames) {
                                        retired.1.push(prev);
                                    }
                                }
                            } else {
                                *offset = item_off;
                                *len = item_rem;
                                break;
                            }
                        } else {
                            if item_rem != 0 {
                                break;
                            }
                            if peek_rep < *tail_reps {
                                peek_rep += 1;
                            } else {
                                peek_idx += 1;
                                peek_rep = 0;
                            }
                        }
                    }
                    StagedItem::Inline { data, offset } => {
                        let rem = data.len() - *offset;
                        let want = rem.min(dst.remaining_mut());
                        let n = match dst.write(&data[*offset..*offset + want]) {
                            Ok(n) => n,
                            Err(_) if total != 0 => break,
                            Err(err) => return Err(err),
                        };
                        if n == 0 {
                            break;
                        }
                        total += n;
                        if !peek {
                            *offset += n;
                            consumed_staged += n;
                            if *offset == data.len() {
                                stream.staged.pop_front();
                            } else {
                                break;
                            }
                        } else {
                            peek_idx += 1;
                            if n < want {
                                break;
                            }
                        }
                    }
                }
            }
            if !peek {
                stream.staged_bytes -= consumed_staged;
                if stream.staged_bytes < stream.base_staged_cap() {
                    stream.allow_repeated_ext = true;
                }
            }
        }
        if !peek && total != 0 {
            drop(stream);
            drop(retired);
            channel.writers.wake();
        }
        Ok(total)
    }

    pub fn shutdown(&self, how: Shutdown) {
        if how.has_write() {
            self.tx().close(false);
        }
        if how.has_read() {
            self.rx().close(true);
        }
    }
}

/// The guard pins the ring storage. The caller may only read the
/// advertised prefix, then retire the successfully copied bytes once.
pub struct LocalTcpRxBurst<'a> {
    channel: &'a Channel,
    stream: axsync::MutexGuard<'a, Stream>,
    len: usize,
}

impl LocalTcpRxBurst<'_> {
    #[inline(always)]
    pub fn data(&self) -> (*const u8, usize) {
        (self.stream.bytes.get_allocated(0, self.len).as_ptr(), self.len)
    }

    #[inline]
    pub fn commit(mut self, consumed: usize) {
        if consumed != 0 {
            assert!(consumed <= self.len);
            self.stream.bytes.dequeue_allocated(consumed);
            drop(self.stream);
            self.channel.writers.wake();
        }
    }
}

pub struct LocalTcpTxBurst<'a> {
    channel: &'a Channel,
    stream: axsync::MutexGuard<'a, Stream>,
    ptr: *mut u8,
    room: usize,
}

impl LocalTcpTxBurst<'_> {
    #[inline(always)]
    pub fn buf_and_room(&self) -> (*mut u8, usize) {
        (self.ptr, self.room)
    }

    #[inline]
    pub fn commit(mut self, written: usize) {
        if written != 0 {
            self.stream.bytes.commit_enqueue(written);
            drop(self.stream);
            self.channel.notify_readers();
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.shutdown(Shutdown::Both);
    }
}
