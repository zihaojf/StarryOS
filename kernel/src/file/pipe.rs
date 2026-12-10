use alloc::{borrow::Cow, format, sync::Arc};
use core::{
    mem,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use axerrno::{AxError, AxResult};
use axpoll::{IoEvents, PollSet, Pollable};
use axsync::Mutex;
use axtask::{
    current,
    future::{block_on, blocking_io, interruptible},
};
use linux_raw_sys::{general::S_IFIFO, ioctl::FIONREAD};
use memory_addr::PAGE_SIZE_4K;
use ringbuf::{
    HeapRb,
    traits::{Consumer, Observer, Producer},
};
use starry_signal::{SignalInfo, Signo};
use starry_vm::VmMutPtr;

use super::{FileLike, Kstat};
use crate::{
    file::{IoDst, IoSrc},
    task::{AsThread, send_signal_to_process},
};

const RING_BUFFER_INIT_SIZE: usize = 65536; // 64 KiB

struct Shared {
    buffer: Mutex<HeapRb<u8>>,
    poll_rx: PollSet,
    poll_tx: PollSet,
    poll_close: PollSet,
    poll_rx_waiters: AtomicBool,
    poll_tx_waiters: AtomicBool,
    endpoint_closed: AtomicBool,
    read_generation: AtomicUsize,
    write_generation: AtomicUsize,
    sleeping_writer: kspin::SpinNoIrq<Option<axtask::AxTaskRef>>,
    sleeping_reader: kspin::SpinNoIrq<Option<axtask::AxTaskRef>>,
}

impl Shared {
    #[inline]
    fn register_poll_rx(&self, waker: &Waker) {
        self.poll_rx.register(waker);
        self.poll_rx_waiters.store(true, Ordering::Release);
    }

    #[inline]
    fn register_poll_tx(&self, waker: &Waker) {
        self.poll_tx.register(waker);
        self.poll_tx_waiters.store(true, Ordering::Release);
    }

    fn notify_writers(&self) {
        let writer = {
            let mut slot = self.sleeping_writer.lock();
            self.write_generation.fetch_add(1, Ordering::Release);
            slot.take()
        };
        if let Some(task) = writer {
            axtask::unblock_owned_task(task);
        }
        if self.poll_tx_waiters.load(Ordering::Acquire)
            && self.poll_tx_waiters.swap(false, Ordering::AcqRel)
        {
            self.poll_tx.wake();
        }
    }

    fn notify_readers(&self) {
        // Bit zero denotes an enrolled reader. A publisher racing enrollment
        // either sees that bit or makes the reader's compare_exchange fail.
        if self.read_generation.fetch_add(2, Ordering::AcqRel) & 1 != 0 {
            let reader = {
                let mut slot = self.sleeping_reader.lock();
                self.read_generation.fetch_and(!1, Ordering::Relaxed);
                slot.take()
            };
            if let Some(task) = reader {
                axtask::unblock_owned_task(task);
            }
        }
        if self.poll_rx_waiters.load(Ordering::Acquire)
            && self.poll_rx_waiters.swap(false, Ordering::AcqRel)
        {
            self.poll_rx.wake();
        }
    }
}

pub struct Pipe {
    read_side: bool,
    shared: Arc<Shared>,
    non_blocking: AtomicBool,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        // Publish EOF/EPIPE before a woken peer can poll again. The Shared
        // reference count still includes this endpoint during its destructor.
        self.shared.endpoint_closed.store(true, Ordering::Release);
        self.shared.notify_readers();
        self.shared.notify_writers();
        self.shared.poll_close.wake();
    }
}

impl Pipe {
    fn blocking_io<T>(
        &self, events: IoEvents, mut op: impl FnMut(Option<&Waker>) -> AxResult<T>,
    ) -> AxResult<T> {
        match blocking_io(self, events, true, || op(None)) {
            Err(AxError::WouldBlock) if !self.nonblocking() => {
                block_on(interruptible(core::future::poll_fn(|cx| {
                    match op(Some(cx.waker())) {
                        Err(AxError::WouldBlock) => Poll::Pending,
                        result => Poll::Ready(result),
                    }
                })))?
            }
            result => result,
        }
    }

    pub fn new() -> (Pipe, Pipe) {
        let shared = Arc::new(Shared {
            buffer: Mutex::new(HeapRb::new(RING_BUFFER_INIT_SIZE)),
            poll_rx: PollSet::new(),
            poll_tx: PollSet::new(),
            poll_close: PollSet::new(),
            poll_rx_waiters: AtomicBool::new(false),
            poll_tx_waiters: AtomicBool::new(false),
            endpoint_closed: AtomicBool::new(false),
            read_generation: AtomicUsize::new(0),
            write_generation: AtomicUsize::new(0),
            sleeping_writer: kspin::SpinNoIrq::new(None),
            sleeping_reader: kspin::SpinNoIrq::new(None),
        });
        let read_end = Pipe {
            read_side: true,
            shared: shared.clone(),
            non_blocking: AtomicBool::new(false),
        };
        let write_end = Pipe {
            read_side: false,
            shared,
            non_blocking: AtomicBool::new(false),
        };
        (read_end, write_end)
    }

    pub const fn is_read(&self) -> bool {
        self.read_side
    }

    pub const fn is_write(&self) -> bool {
        !self.read_side
    }

    pub fn closed(&self) -> bool {
        self.shared.endpoint_closed.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.shared.buffer.lock().capacity().get()
    }

    pub fn resize(&self, new_size: usize) -> AxResult<()> {
        let new_size = new_size.div_ceil(PAGE_SIZE_4K).max(1) * PAGE_SIZE_4K;

        let mut buffer = self.shared.buffer.lock();
        if new_size == buffer.capacity().get() {
            return Ok(());
        }
        if new_size < buffer.occupied_len() {
            return Err(AxError::ResourceBusy);
        }
        let was_full = buffer.is_full();
        let old_buffer = mem::replace(&mut *buffer, HeapRb::new(new_size));
        let (left, right) = old_buffer.as_slices();
        buffer.push_slice(left);
        buffer.push_slice(right);
        let writable = !buffer.is_full();
        drop(buffer);
        if was_full && writable {
            self.shared.notify_writers();
        }
        Ok(())
    }
}

fn raise_pipe() {
    let curr = current();
    send_signal_to_process(
        curr.as_thread().proc_data.proc.pid(),
        Some(SignalInfo::new_kernel(Signo::SIGPIPE)),
    )
    .expect("Failed to send SIGPIPE");
}

impl Pipe {
    fn try_read(&self, dst: &mut IoDst, waiter: Option<&Waker>) -> AxResult<usize> {
        let cons = self.shared.buffer.lock();
        let (left, right) = cons.as_slices();
        if left.is_empty() && right.is_empty() {
            // The buffer lock excludes producers until registration is visible.
            // Close can race independently, so check it after registering.
            if let Some(w) = waiter {
                self.shared.register_poll_rx(w);
            }
            return if self.closed() {
                Ok(0)
            } else {
                Err(AxError::WouldBlock)
            };
        }
        let was_full = cons.is_full();
        let mut count = dst.write(left)?;
        if count == left.len() && !right.is_empty() && !dst.is_full() {
            count += dst.write(right)?;
        }
        unsafe { cons.advance_read_index(count) };
        drop(cons);
        if was_full && count != 0 {
            self.shared.notify_writers();
        }
        Ok(count)
    }
}

impl FileLike for Pipe {
    fn read(&self, dst: &mut IoDst) -> AxResult<usize> {
        if !self.is_read() {
            return Err(AxError::BadFileDescriptor);
        }
        if dst.is_full() {
            return Ok(0);
        }
        let curr = current();
        loop {
            if curr.take_interrupt() {
                return Err(AxError::Interrupted);
            }
            let observed = self.shared.read_generation.load(Ordering::Acquire);
            match self.try_read(dst, None) {
                Err(AxError::WouldBlock) if !self.nonblocking() => {}
                result => return result,
            }

            let mut occupied = false;
            let mut enrolled = false;
            axtask::park_with(&self.shared.sleeping_reader, |task, slot| {
                if self.closed() {
                    return false;
                }
                occupied = slot.is_some();
                if occupied {
                    return false;
                }
                if self.shared.read_generation.compare_exchange(
                    observed & !1, observed | 1, Ordering::AcqRel, Ordering::Relaxed,
                ).is_err() {
                    return false;
                }
                *slot = Some(task.clone());
                enrolled = true;
                true
            });
            if occupied {
                // Additional readers use the same queue as poll/select.
                return self.blocking_io(IoEvents::IN, |w| self.try_read(dst, w));
            }
            if enrolled && self.shared.read_generation.load(Ordering::Acquire) == (observed | 1) {
                // A signal can resume the task without consuming its slot.
                let mut slot = self.shared.sleeping_reader.lock();
                if slot.as_ref().is_some_and(|t| Arc::ptr_eq(t, &curr)) {
                    self.shared.read_generation.fetch_and(!1, Ordering::Relaxed);
                    slot.take();
                }
            }
        }
    }

    fn write(&self, src: &mut IoSrc) -> AxResult<usize> {
        if !self.is_write() {
            return Err(AxError::BadFileDescriptor);
        }
        let size = src.remaining();
        if size == 0 {
            return Ok(0);
        }

        if size <= 8 {
            if current().take_interrupt() {
                return Err(AxError::Interrupted);
            }
            if self.closed() {
                raise_pipe();
                return Err(AxError::BrokenPipe);
            }
            let mut ring = self.shared.buffer.lock();
            if ring.vacant_len() >= size {
                let empty = ring.is_empty();
                let mut bytes = [0; 8];
                let written = src.read(&mut bytes[..size])?;
                ring.push_slice(&bytes[..written]);
                drop(ring);
                if empty && written != 0 {
                    self.shared.notify_readers();
                }
                if written == size || self.nonblocking() {
                    return Ok(written);
                }
                // A vectored source may supply only part of the request.
                return self.write_remaining(src, size, written);
            }
        }
        self.write_remaining(src, size, 0)
    }

    fn stat(&self) -> AxResult<Kstat> {
        Ok(Kstat {
            mode: S_IFIFO | if self.is_read() { 0o444 } else { 0o222 },
            ..Default::default()
        })
    }

    fn path(&self) -> Cow<'_, str> {
        format!("pipe:[{}]", self as *const _ as usize).into()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult {
        self.non_blocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }

    fn ioctl(&self, cmd: u32, arg: usize) -> AxResult<usize> {
        match cmd {
            FIONREAD => {
                (arg as *mut u32).vm_write(self.shared.buffer.lock().occupied_len() as u32)?;
                Ok(0)
            }
            _ => Err(AxError::NotATty),
        }
    }
}

impl Pipe {
    fn write_remaining(&self, src: &mut IoSrc, size: usize, already_written: usize) -> AxResult<usize> {
        let total_written = core::cell::Cell::new(already_written);

        let mut attempt = |waiter: Option<&Waker>| {
            if self.closed() {
                raise_pipe();
                return if total_written.get() == 0 { Err(AxError::BrokenPipe) } else { Ok(total_written.get()) };
            }

            let (written, was_empty, retry) = {
                let mut prod = self.shared.buffer.lock();
                if prod.vacant_len() == 0 {
                    if let Some(w) = waiter {
                        self.shared.register_poll_tx(w);
                        if self.closed() {
                            drop(prod);
                            raise_pipe();
                            return Err(AxError::BrokenPipe);
                        }
                    }
                    return Err(AxError::WouldBlock);
                }
                let was_empty = prod.is_empty();
                let (left, right) = prod.vacant_slices_mut();
                // `MaybeUninit::slice_assume_init_mut` is not available on the
                // toolchain used by the evaluation image; the ring buffer
                // stores bytes, so cast the raw pointers instead.
                let left = unsafe {
                    core::slice::from_raw_parts_mut(left.as_mut_ptr().cast::<u8>(), left.len())
                };
                let right = unsafe {
                    core::slice::from_raw_parts_mut(right.as_mut_ptr().cast::<u8>(), right.len())
                };
                let mut count = src.read(left)?;
                if count == left.len() && !right.is_empty() && src.remaining() != 0 {
                    count += src.read(right)?;
                }
                unsafe { prod.advance_write_index(count) };
                let mut retry = false;
                if total_written.get() + count < size && !self.nonblocking()
                    && let Some(w) = waiter
                {
                    if prod.vacant_len() == 0 {
                        self.shared.register_poll_tx(w);
                        retry = self.closed();
                    } else {
                        retry = count != 0;
                    }
                }
                (count, was_empty, retry)
            };
            if retry && let Some(w) = waiter {
                w.wake_by_ref();
            }
            if written > 0 {
                if was_empty {
                    self.shared.notify_readers();
                }
                total_written.set(total_written.get() + written);
                if total_written.get() == size || self.nonblocking() {
                    return Ok(total_written.get());
                }
            }
            Err(AxError::WouldBlock)
        };
        let curr = current();
        loop {
            if curr.take_interrupt() {
                return if total_written.get() == 0 { Err(AxError::Interrupted) } else { Ok(total_written.get()) };
            }
            let before = total_written.get();
            let generation = self.shared.write_generation.load(Ordering::Acquire);
            match attempt(None) {
                Err(AxError::WouldBlock) if !self.nonblocking() => {}
                result => return result,
            }
            if total_written.get() != before { continue; }
            let mut occupied = false;
            axtask::park_with(&self.shared.sleeping_writer, |task, slot| {
                if self.closed() || self.shared.write_generation.load(Ordering::Acquire) != generation {
                    return false;
                }
                occupied = slot.is_some();
                if occupied { return false; }
                *slot = Some(task.clone());
                true
            });
            if occupied {
                return match self.blocking_io(IoEvents::OUT, attempt) {
                    Err(AxError::Interrupted | AxError::BrokenPipe) if total_written.get() != 0 => Ok(total_written.get()),
                    result => result,
                };
            }
            if self.shared.write_generation.load(Ordering::Acquire) == generation {
                let mut slot = self.shared.sleeping_writer.lock();
                if slot.as_ref().is_some_and(|task| Arc::ptr_eq(task, &curr)) { slot.take(); }
            }
        }
    }

}

impl Pollable for Pipe {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::empty();
        let buf = self.shared.buffer.lock();
        if self.read_side {
            events.set(IoEvents::IN, buf.occupied_len() > 0);
            events.set(IoEvents::HUP, self.closed());
        } else {
            events.set(IoEvents::OUT, buf.vacant_len() > 0);
            // 读端全部关闭：即使管道已满也要让 write 集合立刻就绪（随后 write 得到 EPIPE）。
            events.set(IoEvents::ERR, self.closed());
        }
        events
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        if events.contains(IoEvents::IN) {
            self.shared.register_poll_rx(context.waker());
        }
        if events.contains(IoEvents::OUT) {
            self.shared.register_poll_tx(context.waker());
        }
        // Endpoint closure wakes both data queues as well.
        if !events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.shared.poll_close.register(context.waker());
        }
    }
}
