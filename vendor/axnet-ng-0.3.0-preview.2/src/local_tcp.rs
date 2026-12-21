//! Connected IPv4 loopback streams. Each end reads one ring and writes the
//! other. A pending accept owns the server end just like an accepted socket.
use alloc::{sync::Arc, vec::Vec};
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

struct Stream {
    bytes: smol::SocketBuffer<'static>,
    fin: bool,
    read_closed: bool,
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
                fin: false,
                read_closed: false,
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
        let mut buf = mem::replace(
            &mut self.stream.get_mut().bytes,
            smol::SocketBuffer::new(Vec::new()),
        );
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

    pub fn readiness(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let rx = self.rx().stream.lock();
        let eof = rx.fin || rx.read_closed;
        events.set(IoEvents::IN, eof || !rx.bytes.is_empty());
        events.set(IoEvents::RDHUP, eof);
        drop(rx);
        let tx = self.tx().stream.lock();
        events.set(IoEvents::OUT, tx.fin || tx.read_closed || !tx.bytes.is_full());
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
        let result = loop {
            if src.remaining() == 0 {
                break Ok(());
            }
            if stream.bytes.is_full() {
                break Err(AxError::WouldBlock);
            }
            let (_, result) = stream.bytes.enqueue_many_with(|buf| {
                let result = src.read(buf);
                (result.unwrap_or(0), result)
            });
            match result {
                Ok(0) => break Ok(()),
                Ok(n) => *sent += n,
                Err(err) => break Err(err),
            }
        };
        drop(stream);
        if *sent != start {
            channel.notify_readers();
        }
        result
    }

    pub fn reserve_read(&self) -> bool {
        let rx = self.rx();
        rx.stream.try_lock().is_some_and(|s| {
            !s.fin && !s.read_closed && s.bytes.is_empty() && rx.short.reserve()
        })
    }

    pub fn finish_read(&self) {
        self.rx().short.finish();
    }

    pub fn try_send(&self, data: &[u8], nonblock: bool) -> Option<AxResult<usize>> {
        let channel = self.tx();
        let mut stream = channel.stream.try_lock()?;
        if stream.fin || stream.read_closed {
            return Some(Err(AxError::BrokenPipe));
        }
        if stream.bytes.window() < data.len() {
            if !nonblock {
                return None;
            }
            if stream.bytes.is_full() {
                return Some(Err(AxError::WouldBlock));
            }
        }
        // Poll callbacks can do arbitrary work. In the UP IRQ-off loop
        // only a single scheduler handoff is allowed.
        if channel.readers.has_waiters() {
            return None;
        }
        let n = stream.bytes.enqueue_slice(data);
        drop(stream);
        channel.short.notify();
        Some(Ok(n))
    }

    pub fn try_recv(
        &self,
        len: usize,
        peek: bool,
        nonblock: bool,
        copy: impl FnOnce(&[u8], core::net::SocketAddr) -> bool,
    ) -> Option<AxResult<usize>> {
        let channel = self.rx();
        let mut stream = channel.stream.try_lock()?;
        if stream.bytes.is_empty() && !(stream.fin || stream.read_closed) {
            return nonblock.then_some(Err(AxError::WouldBlock));
        }
        if !peek && channel.writers.has_waiters() {
            return None;
        }
        let data = stream.bytes.get_allocated(0, len);
        let n = data.len();
        if !copy(data, self.peer.into()) {
            return None;
        }
        if !peek && n != 0 {
            stream.bytes.dequeue_allocated(n);
            drop(stream);
            channel.writers.wake();
        }
        Some(Ok(n))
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
                    let empty = !s.fin && !s.read_closed && s.bytes.is_empty();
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

    pub fn recv(&self, dst: &mut (impl Write + IoBufMut), peek: bool) -> AxResult<usize> {
        let channel = self.rx();
        let mut stream = channel.stream.lock();
        if dst.remaining_mut() == 0 {
            return Ok(0);
        }
        if stream.bytes.is_empty() {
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
        if !peek && total != 0 {
            drop(stream);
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

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.shutdown(Shutdown::Both);
    }
}
