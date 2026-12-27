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

use super::{DescriptorFile, FileLike, Kstat};
use crate::{
    file::{IoDst, IoSrc},
    task::{AsThread, send_signal_to_process},
};

const RING_BUFFER_INIT_SIZE: usize = PAGE_SIZE_4K; // 4 KiB initial allocation
const RING_BUFFER_DEFAULT_CAPACITY: usize = 256 * 1024; // 256 KiB logical default capacity

struct TinyPipe {
    buf: [u8; 8],
    len: u8,
    bulk_active: bool,
    reader: Option<axtask::AxTaskRef>,
    reader_capacity: usize,
}

// Never a valid transfer length: DirectRx is only offered for a bounded
// user range. Zero means no bytes were transferred (or not yet claimed).
const DIRECT_RX_BUSY: usize = usize::MAX;

struct BufferedReader {
    task: axtask::AxTaskRef,
    direct: Option<DirectRx>,
}

struct DirectRx {
    memory: Arc<crate::task::ProcessMemory>,
    va: usize,
    len: usize,
}

const PROOF_MAX_TX_PAGES: usize = 17;
const PROOF_MAX_MID_PAGES: usize = 16;

struct CopyProof {
    // A write fault followed by fork can restore exactly the original
    // read-only PTE and frame count after the contents have changed.
    tx_epoch: u64,
    rx_epoch: u64,
    tx_mem: alloc::sync::Weak<crate::task::ProcessMemory>,
    rx_mem: alloc::sync::Weak<crate::task::ProcessMemory>,
    // The two starts and the verified byte count uniquely determine
    // both page spans, including the partial first and last RX pages.
    tx_va: usize,
    rx_va: usize,
    len: usize,
    tx_raw: [u64; PROOF_MAX_TX_PAGES],
    tx_ctrs: [usize; PROOF_MAX_TX_PAGES],
    rx_mid_raw: [u64; PROOF_MAX_MID_PAGES],
    rx_mid_ctrs: [usize; PROOF_MAX_MID_PAGES],
}

struct Shared {
    /// Fast single-lock state for tiny messages (<= 8 bytes, e.g. lat_ctx / lat_pipe).
    /// Lock ordering: always `buffer` -> `tiny` (never `tiny` -> `buffer`).
    tiny: kspin::SpinNoIrq<TinyPipe>,
    buffer: Mutex<HeapRb<u8>>,
    logical_capacity: AtomicUsize,
    poll_rx: PollSet,
    poll_tx: PollSet,
    poll_close: PollSet,
    poll_rx_waiters: AtomicBool,
    poll_tx_waiters: AtomicBool,
    endpoint_closed: AtomicBool,
    read_generation: AtomicUsize,
    write_generation: AtomicUsize,
    sleeping_writer: kspin::SpinNoIrq<Option<axtask::AxTaskRef>>,
    // Publish, claim and cancel the reader and its destination together.
    sleeping_reader: kspin::SpinNoIrq<Option<BufferedReader>>,
    copy_proof: kspin::SpinNoIrq<Option<CopyProof>>,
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

    fn flush_tiny_into(&self, rb: &mut HeapRb<u8>) {
        let mut tiny = self.tiny.lock();
        if tiny.len > 0 {
            let n = tiny.len as usize;
            rb.push_slice(&tiny.buf[..n]);
            tiny.len = 0;
        }
        tiny.bulk_active = !rb.is_empty();
    }

    fn notify_readers(&self) {
        let tiny_reader = {
            let mut tiny = self.tiny.lock();
            tiny.reader.take()
        };
        if let Some(task) = tiny_reader {
            axtask::unblock_owned_task(task);
        }
        self.notify_buffered_readers();
    }

    fn notify_buffered_readers(&self) {
        // Bit zero denotes an enrolled reader. A publisher racing enrollment
        // either sees that bit or makes the reader's compare_exchange fail.
        self.wake_buffered_readers(self.read_generation.fetch_add(2, Ordering::AcqRel) & 1 != 0);
    }

    fn wake_buffered_readers(&self, enrolled: bool) {
        if enrolled {
            let reader = {
                let mut slot = self.sleeping_reader.lock();
                self.read_generation.fetch_and(!1, Ordering::Relaxed);
                slot.take()
            };
            if let Some(reader) = reader {
                drop(reader.direct);
                axtask::unblock_owned_task(reader.task);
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

enum ShortWriteWake {
    None,
    Reader(axtask::AxTaskRef),
    Buffered(Arc<Shared>, Option<axtask::AxTaskRef>, bool),
}

impl ShortWriteWake {
    #[inline(never)]
    fn wake(self) {
        match self {
            Self::None => {}
            Self::Reader(task) => axtask::unblock_pipe_reader(task),
            Self::Buffered(shared, reader, enrolled) => {
                if let Some(task) = reader { axtask::unblock_pipe_reader(task); }
                shared.wake_buffered_readers(enrolled);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct PipeDescriptor {
    pub(super) endpoint: Arc<Pipe>,
}

impl PipeDescriptor {
    #[inline]
    fn park_empty(
        &self, tiny: &mut TinyPipe, len: usize, reader: impl FnOnce() -> axtask::AxTaskRef,
    ) -> Option<Arc<Pipe>> {
        if tiny.bulk_active || tiny.len != 0 || tiny.reader.is_some()
            || self.closed() || self.nonblocking()
        {
            return None;
        }
        let pin = self.endpoint.clone();
        tiny.reader_capacity = len;
        tiny.reader = Some(reader());
        Some(pin)
    }

    /// Reserve only a blocking read on an empty pipe. No userspace access
    /// occurs here. A miss leaves the descriptor and buffer untouched.
    #[inline]
    pub(crate) fn try_park_empty_irq_off(
        &self, curr: &axtask::CurrentTask, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<Arc<Pipe>> {
        debug_assert!(axtask::USER_WAIT_SUPPORTED && (1..=8).contains(&len));
        if !self.is_read() { return None; }
        // SAFETY: the UP caller holds the same IRQ guard from this lookup
        // until it passes the pinned endpoint to the scheduler.
        unsafe { self.shared.tiny.with_irq_guard(guard, |tiny| {
            self.park_empty(tiny, len, || curr.clone())
        }) }
    }

    #[inline]
    pub(crate) fn read_irq_off(
        &self, buf: *mut u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> AxResult<LocalRead> {
        debug_assert!(axtask::USER_WAIT_SUPPORTED && (1..=8).contains(&len));
        if !self.is_read() { return Err(AxError::BadFileDescriptor); }
        // The same guard protects lookup, registration and the park.
        // SAFETY: no other tiny guard is held, and a user-copy failure
        // returns a pinned endpoint without resolving the fault here.
        unsafe { self.shared.tiny.with_irq_guard(guard, |tiny| {
            if !tiny.bulk_active && tiny.len != 0 {
                let old_len = usize::from(tiny.len);
                let n = len.min(old_len);
                if !crate::mm::write_resident_top_level(buf, &tiny.buf[..n], guard) {
                    return Ok(LocalRead::SlowPipe(self.endpoint.clone()));
                }
                if n < old_len {
                    tiny.buf.copy_within(n..old_len, 0);
                }
                tiny.len = (old_len - n) as u8;
                return Ok(LocalRead::Copied(n));
            }
            Ok(match self.park_empty(tiny, len, || current().clone()) {
                Some(pin) => LocalRead::Wait(pin),
                None => LocalRead::SlowPipe(self.endpoint.clone()),
            })
        }) }
    }

    /// Deliver directly only when an enrolled reader can consume the
    /// entire request. Never modify queue state on a miss.
    #[inline]
    pub(crate) fn try_send_waiting_irq_off(
        &self, buf: *const u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<axtask::AxTaskRef> {
        debug_assert!(axtask::USER_WAIT_SUPPORTED && (1..=8).contains(&len));
        if !self.is_write() || self.closed() { return None; }
        // SAFETY: same exclusion as write_irq_off. The resident load is
        // exception-fixed and never enters the page fault handler.
        unsafe { self.shared.tiny.with_irq_guard(guard, |tiny| {
            if tiny.bulk_active || tiny.len != 0 || len > tiny.reader_capacity
                || self.shared.read_generation.load(Ordering::Relaxed) & 1 != 0
                || self.shared.poll_rx_waiters.load(Ordering::Relaxed)
            {
                return None;
            }
            let thread = tiny.reader.as_ref()?.try_as_thread()?;
            let bytes = crate::mm::read_resident_token(buf, len, guard)?;
            thread.deliver_pipe_bytes(bytes, len as u8);
            tiny.reader.take()
        }) }
    }

    /// A poll registration or an oversized write requires an ordinary wake
    /// outside the descriptor borrow. Decline before publishing any bytes.
    #[inline]
    pub(crate) fn write_irq_off(
        &self, buf: *const u8, len: usize, guard: &kernel_guard::NoPreemptIrqSave,
    ) -> Option<Option<axtask::AxTaskRef>> {
        debug_assert!(axtask::USER_WAIT_SUPPORTED && (1..=8).contains(&len));
        if !self.is_write() || self.closed() { return None; }
        let bytes = crate::mm::read_resident_token(buf, len, guard)?;
        // SAFETY: UP, no other access to tiny until this borrow ends.
        unsafe { self.shared.tiny.with_irq_guard(guard, |tiny| {
            if self.shared.read_generation.load(Ordering::Relaxed) & 1 != 0
                || self.shared.poll_rx_waiters.load(Ordering::Relaxed)
                || (tiny.reader.is_some() && (tiny.len != 0 || len > tiny.reader_capacity))
            {
                return None;
            }
            match self.publish_short(tiny, bytes, len)? {
                ShortWriteWake::None => Some(None),
                ShortWriteWake::Reader(reader) => Some(Some(reader)),
                // A tiny reader is registered only by a user thread. It
                // holds a reference to its task until completion.
                ShortWriteWake::Buffered(..) => unreachable!(),
            }
        }) }
    }

    pub(super) fn new(endpoint: Arc<Pipe>) -> Self {
        Self { endpoint }
    }
}

impl core::ops::Deref for PipeDescriptor {
    type Target = Pipe;
    fn deref(&self) -> &Pipe { &self.endpoint }
}

use super::local_descriptor;

pub(crate) enum LocalRead {
    Copied(usize),
    Wait(Arc<Pipe>),
    SlowPipe(Arc<Pipe>),
    Retry,
}

enum ShortFd<T> {
    Done(T),
    Slow(DescriptorFile),
}

// The borrowed operation must neither sleep nor resolve user faults. Pin the
// original descriptor before releasing the guards when either is necessary.
#[inline(always)]
fn short_fd<T>(
    fd: i32,
    op: impl FnOnce(&Pipe, Option<&kernel_guard::NoPreemptIrqSave>) -> AxResult<Option<T>>,
    finish_local: impl FnOnce(T, &kernel_guard::NoPreemptIrqSave) -> T,
) -> AxResult<ShortFd<T>> {
    let visit = |file: &DescriptorFile, guard: Option<&kernel_guard::NoPreemptIrqSave>| {
        if let DescriptorFile::Pipe(pipe) = file
            && let Some(done) = op(pipe, guard)?
        {
            return Ok(ShortFd::Done(done));
        }
        Ok(ShortFd::Slow(file.clone()))
    };
    let mut visit = Some(visit);
    if axtask::SINGLE_CPU {
        let irq = kernel_guard::NoPreemptIrqSave::new();
        // SAFETY: the guard outlives the fd borrow and the operation never
        // blocks. A miss never invokes the visitor, so it can still be retried.
        if let Some(result) = unsafe {
            local_descriptor(fd, |file| visit.take().unwrap()(file, Some(&irq)))
        } {
            // No borrowed fd or tiny-buffer guard escapes the visitor.
            return match result {
                Ok(ShortFd::Done(value)) => Ok(ShortFd::Done(finish_local(value, &irq))),
                other => other,
            };
        }
    }
    short_fd_locked(fd, visit.unwrap())
}

#[inline(never)]
fn short_fd_locked<T>(
    fd: i32,
    visit: impl FnOnce(&DescriptorFile, Option<&kernel_guard::NoPreemptIrqSave>) -> AxResult<ShortFd<T>>,
) -> AxResult<ShortFd<T>> {
    let curr = current();
    // Restore preemption only after both fd guards are gone: releasing the
    // inner tiny-pipe lock can otherwise schedule a concurrent close here.
    let _no_preempt;
    let handle = curr.as_thread().file_table.read();
    let table = handle.read();
    _no_preempt = kernel_guard::NoPreempt::new();
    let file = &table.get(fd as usize).ok_or(AxError::BadFileDescriptor)?.inner;
    visit(file, None)
}

impl Pipe {
    /// Transfer the endpoint and enrollment guard to the user loop on block.
    /// No operation after publication may sleep or look up the descriptor again.
    #[inline]
    pub(crate) fn begin_short_read(
        fd: i32, buf: *mut u8, len: usize,
    ) -> core::ops::ControlFlow<axtask::UserWait<Arc<Pipe>>, AxResult<usize>> {
        use core::ops::ControlFlow::{Break, Continue};
        let mut other = None;
        if axtask::USER_WAIT_SUPPORTED {
            let guard = kernel_guard::NoPreemptIrqSave::new();
            // SAFETY: local_descriptor's borrow ends before transferring guard.
            let result = unsafe { local_descriptor(fd, |file| {
                let DescriptorFile::Pipe(pipe) = file else {
                    other = Some(file.pin());
                    return Ok(LocalRead::Retry);
                };
                pipe.read_irq_off(buf, len, &guard)
            }) }.unwrap_or(Ok(LocalRead::Retry));
            match result {
                Ok(LocalRead::Wait(endpoint)) => {
                    return Break(axtask::UserWait::new(endpoint, guard));
                }
                Err(e) => return Continue(Err(e)),
                Ok(LocalRead::Copied(n)) => return Continue(Ok(n)),
                Ok(LocalRead::SlowPipe(pipe)) => {
                    drop(guard);
                    return Continue(pipe.read(&mut crate::mm::VmBytesMut::new(buf, len)));
                }
                Ok(LocalRead::Retry) => {
                    drop(guard);
                    if let Some(file) = other {
                        return Continue(file.into_file().read(&mut crate::mm::VmBytesMut::new(buf, len)));
                    }
                }
            }
        }
        Continue(Self::retry_short_read(fd, buf, len))
    }

    /// Only the owning task can consume its mailbox. If an interrupt or EOF
    /// woke us, withdraw our registration and recheck under the publisher lock.
    /// The original pipe stays pinned even if another task reused the fd.
    #[inline]
    pub(crate) fn complete_short_read(
        &self, thread: &crate::task::Thread, buf: *mut u8, len: usize,
    ) -> AxResult<usize> {
        if let Some((bytes, n)) = thread.take_pipe_bytes() {
            debug_assert!(n <= len);
            if !crate::mm::try_write_resident(buf, &bytes[..n]) {
                starry_vm::vm_write_slice(buf, &bytes[..n])?;
            }
            return Ok(n);
        }
        self.withdraw_short_read(buf, len)
    }

    #[inline(never)]
    fn withdraw_short_read(&self, buf: *mut u8, len: usize) -> AxResult<usize> {
        let curr = current();
        let thread = curr.as_thread();
        let token = {
            let mut tiny = self.shared.tiny.lock();
            if tiny.reader.as_ref().is_some_and(|reader| Arc::ptr_eq(reader, &curr)) {
                tiny.reader = None;
            }
            thread.take_pipe_bytes()
        };
        if let Some((bytes, n)) = token {
            debug_assert!(n <= len);
            starry_vm::vm_write_slice(buf, &bytes[..n])?;
            Ok(n)
        } else {
            self.read(&mut crate::mm::VmBytesMut::new(buf, len))
        }
    }

    #[inline(never)]
    fn retry_short_read(fd: i32, buf: *mut u8, len: usize) -> AxResult<usize> {
        let result = short_fd(fd, |pipe, _| {
            if !pipe.is_read() { return Err(AxError::BadFileDescriptor); }
            let mut tiny = pipe.shared.tiny.lock();
            if tiny.bulk_active || tiny.len == 0 { return Ok(None); }
            if current().take_interrupt() { return Err(AxError::Interrupted); }
            let old_len = usize::from(tiny.len);
            let n = len.min(old_len);
            if !crate::mm::try_write_resident(buf, &tiny.buf[..n]) { return Ok(None); }
            tiny.buf.copy_within(n..old_len, 0);
            tiny.len -= n as u8;
            Ok(Some(n))
        }, |n, _| n)?;
        let (bytes, n) = match result {
            ShortFd::Done(n) => return Ok(n),
            ShortFd::Slow(file) => {
                if let DescriptorFile::Pipe(pipe) = &file
                    && let Some(token) = pipe.read_token(len)?
                {
                    token
                } else {
                    return file.into_file().read(&mut crate::mm::VmBytesMut::new(buf, len));
                }
            }
        };
        starry_vm::vm_write_slice(buf, &bytes[..n])?;
        Ok(n)
    }

    #[inline]
    pub(crate) fn write_short_fd(fd: i32, buf: *const u8, len: usize) -> AxResult<usize> {
        // An immediate delivery only needs the reader. Keep the buffered
        // notification outside the fd visitor and run it after unlocking.
        let mut deferred = ShortWriteWake::None;
        let result = short_fd(fd, |pipe, guard| {
            if !pipe.is_write() { return Err(AxError::BadFileDescriptor); }
            if pipe.closed() { return Ok(None); }
            let mut bytes = [0; 8];
            let copied = match guard {
                Some(g) => crate::mm::read_resident_guarded(buf, &mut bytes[..len], g),
                None => crate::mm::try_read_resident(buf, &mut bytes[..len]),
            };
            if !copied { return Ok(None); }
            if current().take_interrupt() { return Err(AxError::Interrupted); }
            let wake = match guard {
                // SAFETY: the outer UP guard still protects the borrowed fd.
                // publish_short only updates state and returns an owned wake.
                Some(g) => unsafe { pipe.shared.tiny.with_irq_guard(g, |tiny| {
                    pipe.publish_short(tiny, bytes, len)
                }) },
                None => pipe.publish_short(&mut pipe.shared.tiny.lock(), bytes, len),
            };
            match wake {
                None => Ok(None),
                Some(ShortWriteWake::Reader(task)) => Ok(Some(Some(task))),
                Some(wake) => {
                    deferred = wake;
                    Ok(Some(None))
                }
            }
        }, |reader, guard| {
            if let Some(task) = reader {
                axtask::handoff_pipe_reader(task, guard);
            }
            None
        })?;
        match result {
            ShortFd::Done(Some(task)) => axtask::unblock_pipe_reader(task),
            ShortFd::Done(None) => deferred.wake(),
            ShortFd::Slow(file) => return file.write(crate::mm::VmBytes::new(buf, len)),
        }
        Ok(len)
    }

    #[unsafe(link_section = ".text.switch.core.publish")]
    fn publish_short(&self, tiny: &mut TinyPipe, bytes: [u8; 8], len: usize) -> Option<ShortWriteWake> {
        let start = usize::from(tiny.len);
        if tiny.bulk_active || start + len > 8 { return None; }
        let reader = tiny.reader.take();
        if start == 0 && len <= tiny.reader_capacity
            && let Some(thread) = reader.as_ref().and_then(|task| task.try_as_thread())
        {
            thread.deliver_pipe_bytes(bytes, len as u8);
            return reader.map(ShortWriteWake::Reader);
        }
        tiny.buf[start..start + len].copy_from_slice(&bytes[..len]);
        tiny.len += len as u8;
        // Pair publication with enrollment even when nobody needs waking.
        // The caller releases the pipe and fd locks before waking anyone.
        let enrolled = self.shared.read_generation.fetch_add(2, Ordering::AcqRel) & 1 != 0;
        Some(if enrolled || reader.is_some() || self.shared.poll_rx_waiters.load(Ordering::Acquire) {
            ShortWriteWake::Buffered(self.shared.clone(), reader, enrolled)
        } else {
            ShortWriteWake::None
        })
    }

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
            tiny: kspin::SpinNoIrq::new(TinyPipe {
                buf: [0; 8],
                len: 0,
                bulk_active: false,
                reader: None,
                reader_capacity: 0,
            }),
            buffer: Mutex::new(HeapRb::new(RING_BUFFER_INIT_SIZE)),
            logical_capacity: AtomicUsize::new(RING_BUFFER_DEFAULT_CAPACITY),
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
            copy_proof: kspin::SpinNoIrq::new(None),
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

    #[inline(always)]
    pub fn closed(&self) -> bool {
        let order = if axtask::SINGLE_CPU { Ordering::Relaxed } else { Ordering::Acquire };
        self.shared.endpoint_closed.load(order)
    }

    pub fn capacity(&self) -> usize {
        self.shared.logical_capacity.load(Ordering::Acquire)
    }

    pub fn resize(&self, new_size: usize) -> AxResult<()> {
        let new_size = new_size.div_ceil(PAGE_SIZE_4K).max(1) * PAGE_SIZE_4K;

        let mut buffer = self.shared.buffer.lock();
        self.shared.flush_tiny_into(&mut buffer);
        if new_size < buffer.occupied_len() {
            return Err(AxError::ResourceBusy);
        }
        let old_cap = self.shared.logical_capacity.load(Ordering::Acquire);
        let was_full = buffer.occupied_len() >= old_cap;
        if new_size != buffer.capacity().get() {
            let old_buffer = mem::replace(&mut *buffer, HeapRb::new(new_size));
            let (left, right) = old_buffer.as_slices();
            buffer.push_slice(left);
            buffer.push_slice(right);
        }
        self.shared.logical_capacity.store(new_size, Ordering::Release);
        let writable = buffer.occupied_len() < new_size;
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
    fn read_token(&self, capacity: usize) -> AxResult<Option<([u8; 8], usize)>> {
        let curr = current();
        loop {
            axtask::future::poll_rt_preempt();
            if curr.take_interrupt() {
                return Err(AxError::Interrupted);
            }
            // Single-lock fast path for tiny pipe tokens (<= 8 bytes).
            let mut tiny_bytes = [0u8; 8];
            let mut tiny_read = 0usize;
            let mut need_bulk = false;
            let mut enrolled_tiny = false;
            if !self.nonblocking() {
                axtask::park_with(&self.shared.tiny, |task, tiny| {
                    if tiny.bulk_active {
                        need_bulk = true;
                        return false;
                    }
                    if tiny.len > 0 {
                        let n = (tiny.len as usize).min(capacity);
                        tiny_bytes[..n].copy_from_slice(&tiny.buf[..n]);
                        let rem = tiny.len as usize - n;
                        if rem > 0 {
                            tiny.buf.copy_within(n..n + rem, 0);
                        }
                        tiny.len = rem as u8;
                        tiny_read = n;
                        return false;
                    }
                    if self.closed() || tiny.reader.is_some() {
                        need_bulk = true;
                        return false;
                    }
                    tiny.reader_capacity = capacity;
                    tiny.reader = Some(task.clone());
                    enrolled_tiny = true;
                    true
                });
                if tiny_read > 0 {
                    return Ok(Some((tiny_bytes, tiny_read)));
                }
                if enrolled_tiny {
                    let thread = curr.try_as_thread();
                    if let Some((bytes, n)) = thread.and_then(|t| t.take_pipe_bytes()) {
                        return Ok(Some((bytes, n)));
                    }
                    // A signal may wake us while a writer is publishing.
                    let mut tiny = self.shared.tiny.lock();
                    if let Some((bytes, n)) = thread.and_then(|t| t.take_pipe_bytes()) {
                        drop(tiny);
                        return Ok(Some((bytes, n)));
                    }
                    if tiny.reader.as_ref().is_some_and(|t| Arc::ptr_eq(t, &curr)) {
                        tiny.reader = None;
                    }
                    if !tiny.bulk_active && tiny.len > 0 {
                        let n = (tiny.len as usize).min(capacity);
                        tiny_bytes[..n].copy_from_slice(&tiny.buf[..n]);
                        let rem = tiny.len as usize - n;
                        if rem > 0 {
                            tiny.buf.copy_within(n..n + rem, 0);
                        }
                        tiny.len = rem as u8;
                        drop(tiny);
                        return Ok(Some((tiny_bytes, n)));
                    }
                    if !tiny.bulk_active && !self.closed() {
                        continue;
                    }
                }
                if !need_bulk && !enrolled_tiny {
                    continue;
                }
            }

            return Ok(None);
        }
    }

    fn try_read(&self, dst: &mut IoDst, waiter: Option<&Waker>) -> AxResult<usize> {
        let mut cons = self.shared.buffer.lock();
        // Tiny producers publish without taking the ring mutex. Subscribe before
        // checking the two queues so a concurrent publication cannot miss us.
        if let Some(w) = waiter {
            self.shared.register_poll_rx(w);
        }
        self.shared.flush_tiny_into(&mut cons);
        let (left, right) = cons.as_slices();
        if left.is_empty() && right.is_empty() {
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
        if cons.is_empty() {
            self.shared.tiny.lock().bulk_active = false;
        }
        drop(cons);
        if was_full && count != 0 {
            self.shared.notify_writers();
        }
        Ok(count)
    }

    pub fn read_user(&self, buf: *mut u8, len: usize) -> AxResult<usize> {
        let mut dst = crate::mm::VmBytesMut::new(buf, len);
        if !self.is_read() {
            return Err(AxError::BadFileDescriptor);
        }
        if len == 0 {
            return Ok(0);
        }
        if self.nonblocking() || len < PAGE_SIZE_4K || !axtask::SINGLE_CPU {
            return self.read(&mut dst);
        }
        let curr = current();
        let thread = curr.as_thread();
        let memory = thread.proc_data.memory();
        let va = buf as usize;
        debug_assert_eq!(thread.pipe_transfer.load(Ordering::Relaxed), 0);
        loop {
            axtask::future::poll_rt_preempt();
            if curr.take_interrupt() {
                return Err(AxError::Interrupted);
            }
            let observed = self.shared.read_generation.load(Ordering::Acquire);
            match self.try_read(&mut dst, None) {
                Err(AxError::WouldBlock) if !self.nonblocking() => {}
                result => return result,
            }

            let mut occupied = false;
            let mut enrolled = false;
            let allow_direct = crate::mm::check_access(va, len).is_ok();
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
                *slot = Some(BufferedReader {
                    task: task.clone(),
                    direct: allow_direct.then(|| DirectRx { memory: memory.clone(), va, len }),
                });
                enrolled = true;
                true
            });
            if occupied {
                return self.blocking_io(IoEvents::IN, |w| self.try_read(&mut dst, w));
            }
            if enrolled {
                // A nonzero completion also proves the writer removed our
                // slot. Never consume a different reader's result or slot.
                let mut filled = thread.pipe_transfer.load(Ordering::Acquire);
                if filled == 0 {
                    let mut slot = self.shared.sleeping_reader.lock();
                    if slot.as_ref().is_some_and(|r| Arc::ptr_eq(&r.task, &curr)) {
                        self.shared.read_generation.fetch_and(!1, Ordering::Relaxed);
                        slot.take();
                    } else {
                        // A writer may have claimed the slot since the load.
                        filled = thread.pipe_transfer.load(Ordering::Acquire);
                    }
                }
                // A signal may have woken us before the copy completed.
                while filled == DIRECT_RX_BUSY {
                    axtask::yield_now();
                    filled = thread.pipe_transfer.load(Ordering::Acquire);
                }
                if filled > 0 {
                    thread.pipe_transfer.store(0, Ordering::Relaxed);
                    return Ok(filled);
                }
            }
        }
    }

    fn try_direct_write(&self, src: &mut IoSrc) -> Option<(axtask::AxTaskRef, AxResult<usize>)> {
        if !axtask::SINGLE_CPU {
            return None;
        }
        let remaining = src.remaining();
        if remaining < PAGE_SIZE_4K {
            return None;
        }
        let (reader, rx) = {
            let mut slot = self.shared.sleeping_reader.try_lock()?;
            slot.as_ref()?.direct.as_ref()?;
            let BufferedReader { task, direct } = slot.take()?;
            let rx = direct?;
            // An enrolled reader always holds the low bit. Move to the
            // next even generation with the same lock as cancel and park.
            let old = self.shared.read_generation.fetch_add(1, Ordering::AcqRel);
            debug_assert_eq!(old & 1, 1);
            task.as_thread().pipe_transfer.store(DIRECT_RX_BUSY, Ordering::Release);
            (task, rx)
        };
        let curr_mem = current().as_thread().proc_data.memory();
        let mut copied = 0usize;
        let mut err = None;
        if !Arc::ptr_eq(&rx.memory, &curr_mem)
            // DirectRx already passed the immutable user-range bounds
            // check. Writable mappings still have to be checked below.
            && let Some(mut aspace) = rx.memory.aspace.try_lock()
        {
            let total = rx.len.min(remaining);
            if let Some((tx_va, _)) = src.user_slice()
                && crate::mm::check_access(tx_va, total).is_ok()
            {
                let rx_off = rx.va & (PAGE_SIZE_4K - 1);
                let head_len = if rx_off != 0 {
                    (PAGE_SIZE_4K - rx_off).min(total)
                } else {
                    0
                };
                let mid_va = rx.va + head_len;
                let tail_len = (rx.va + total) & (PAGE_SIZE_4K - 1);
                let mid_len = total.saturating_sub(head_len + tail_len);
                let mid_pages = mid_len / PAGE_SIZE_4K;
                let tx_page_start = tx_va & !(PAGE_SIZE_4K - 1);
                let tx_page_end = (tx_va + total + PAGE_SIZE_4K - 1) & !(PAGE_SIZE_4K - 1);
                let tx_pages = (tx_page_end - tx_page_start) / PAGE_SIZE_4K;

                // Fast path: if both TX and RX middle pages remained read-only
                // unshared private frames with identical physical addresses,
                // their bytes cannot have changed since the last verified copy.
                let mut proven_copied = false;
                if (1..=PROOF_MAX_MID_PAGES).contains(&mid_pages)
                    && tx_pages <= PROOF_MAX_TX_PAGES
                    && total >= 16384
                    && let Some(tx_aspace) = curr_mem.aspace.try_lock()
                {
                    let proof_hit = {
                        let slot = self.shared.copy_proof.lock();
                        slot.as_ref().is_some_and(|p| {
                            p.tx_va == tx_va
                                && p.rx_va == rx.va
                                && p.len == total
                                // Both Arcs are live and the Weak handles
                                // keep their allocation identities reserved.
                                && p.tx_mem.as_ptr() == Arc::as_ptr(&curr_mem)
                                && p.rx_mem.as_ptr() == Arc::as_ptr(&rx.memory)
                                && p.tx_epoch == tx_aspace.page_table().verified_epoch()
                                && p.rx_epoch == aspace.page_table().verified_epoch()
                                && tx_aspace.verify_readonly_private_4k(
                                    memory_addr::VirtAddr::from(tx_page_start),
                                    &p.tx_raw[..tx_pages],
                                    &p.tx_ctrs[..tx_pages],
                                )
                                && aspace.verify_readonly_private_4k(
                                    memory_addr::VirtAddr::from(mid_va),
                                    &p.rx_mid_raw[..mid_pages],
                                    &p.rx_mid_ctrs[..mid_pages],
                                )
                        })
                    };
                    if proof_hit {
                        let head_ok = if head_len > 0 {
                            aspace
                                .query_user_writable(memory_addr::VirtAddr::from(rx.va))
                                .filter(|&(_, avail)| avail >= head_len)
                                .map(|(pa, _)| pa)
                        } else {
                            None
                        };
                        let tail_ok = if tail_len > 0 {
                            aspace
                                .query_user_writable(memory_addr::VirtAddr::from(mid_va + mid_len))
                                .filter(|&(_, avail)| avail >= tail_len)
                                .map(|(pa, _)| pa)
                        } else {
                            None
                        };
                        if (head_len == 0 || head_ok.is_some())
                            && (tail_len == 0 || tail_ok.is_some())
                        {
                            // Release tx_aspace before user_copy in case of a fault on head/tail.
                            drop(tx_aspace);
                            let ok = crate::mm::access_user_memory(|| {
                                #[cfg(target_arch = "loongarch64")]
                                let _irq = kernel_guard::IrqSave::new();
                                if let Some(pa) = head_ok {
                                    let dst = axhal::mem::phys_to_virt(pa).as_mut_ptr();
                                    let src_ptr = tx_va as *const u8;
                                    if unsafe { axhal::asm::user_copy(dst, src_ptr, head_len) } != 0
                                    {
                                        return false;
                                    }
                                }
                                if let Some(pa) = tail_ok {
                                    let dst = axhal::mem::phys_to_virt(pa).as_mut_ptr();
                                    let src_ptr = (tx_va + head_len + mid_len) as *const u8;
                                    if unsafe { axhal::asm::user_copy(dst, src_ptr, tail_len) } != 0
                                    {
                                        return false;
                                    }
                                }
                                true
                            });
                            if ok {
                                copied = total;
                                src.advance_user(total);
                                proven_copied = true;
                            }
                        }
                    }
                }

                if !proven_copied
                    && head_len != 0 && mid_len != 0
                    && aspace.query_user_writable(memory_addr::VirtAddr::from(mid_va)).is_none()
                {
                    // Don't consume a writable prefix followed by a protected
                    // page. Leave this transfer intact for the ring so the
                    // reader can resolve COW in its own address space.
                    *self.shared.copy_proof.lock() = None;
                } else if !proven_copied {
                    // The copy below can fault or be preempted. On UP only a
                    // sole user of each address space can exclude writes by a
                    // sibling before we publish both read-only mappings. Count
                    // CLONE_VM owners as well as members of each thread group.
                    // TX owns the process and local references. RX also has a
                    // reference in the parked read and one in DirectRx. Any
                    // extra reference conservatively disables reuse.
                    let may_record = total >= 16384
                        && (1..=PROOF_MAX_MID_PAGES).contains(&mid_pages)
                        && tx_pages <= PROOF_MAX_TX_PAGES
                        && {
                            let _guard = kernel_guard::NoPreemptIrqSave::new();
                            Arc::strong_count(&curr_mem) == 2
                                && Arc::strong_count(&rx.memory) == 3
                                && current().as_thread().proc_data.proc.thread_count() == 1
                                && reader.as_thread().proc_data.proc.thread_count() == 1
                        };
                    let mut src_ptr = tx_va as *const u8;
                    let mut fault_dst: Option<(memory_addr::PhysAddr, usize)> = None;
                    let ok = crate::mm::access_user_memory(|| {
                        aspace.visit_user_writable_4k_runs(
                            memory_addr::VirtAddr::from(rx.va),
                            total,
                            |start_pa, run_len| {
                                let dst_ptr = axhal::mem::phys_to_virt(start_pa).as_mut_ptr();
                                // Mask IRQs around `user_copy` on LoongArch64 so the
                                // LASX/LSX 256-bit vector path stays enabled.
                                // SAFETY: `rx.memory.aspace` is locked so `dst_ptr..+run_len`
                                // stays mapped and writable; `src_ptr..+run_len` is checked
                                // user RAM inside `access_user_memory`.
                                let rem = {
                                    #[cfg(target_arch = "loongarch64")]
                                    let _irq = kernel_guard::IrqSave::new();
                                    unsafe { axhal::asm::user_copy(dst_ptr, src_ptr, run_len) }
                                };
                                let done = run_len - rem;
                                copied += done;
                                src_ptr = src_ptr.wrapping_add(done);
                                if rem != 0 {
                                    fault_dst = Some((start_pa + done, rem));
                                    return false;
                                }
                                true
                            },
                        )
                    });
                    if copied > 0 {
                        src.advance_user(copied);
                    }
                    if !ok && copied < total {
                        if let Some((pa, rem)) = fault_dst {
                            let dst = unsafe {
                                core::slice::from_raw_parts_mut(
                                    axhal::mem::phys_to_virt(pa).as_mut_ptr(),
                                    rem,
                                )
                            };
                            match src.read(dst) {
                                Ok(n) => copied += n,
                                Err(e) if copied == 0 => err = Some(e),
                                Err(_) => {}
                            }
                        } else if copied == 0 {
                            // Non-4K or unmapped leading page: fall back to generic loop.
                            while copied < total {
                                let va = memory_addr::VirtAddr::from(rx.va + copied);
                                let Some((start_pa, mut run_len)) = aspace.query_user_writable(va)
                                else {
                                    break;
                                };
                                run_len = run_len.min(total - copied);
                                let dst = unsafe {
                                    core::slice::from_raw_parts_mut(
                                        axhal::mem::phys_to_virt(start_pa).as_mut_ptr(),
                                        run_len,
                                    )
                                };
                                match src.read(dst) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        copied += n;
                                        if n < run_len {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        if copied == 0 {
                                            err = Some(e);
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    // Arm a new proof after a complete verified copy.
                    if may_record && copied == total && err.is_none()
                        && let Some(mut tx_aspace) = curr_mem.aspace.try_lock()
                    {
                        let mut tx_raw = [0u64; PROOF_MAX_TX_PAGES];
                        let mut tx_ctrs = [0usize; PROOF_MAX_TX_PAGES];
                        let mut rx_mid_raw = [0u64; PROOF_MAX_MID_PAGES];
                        let mut rx_mid_ctrs = [0usize; PROOF_MAX_MID_PAGES];
                        let armed = tx_aspace.arm_readonly_private_4k(
                            memory_addr::VirtAddr::from(tx_page_start),
                            tx_pages,
                            &mut tx_raw,
                            &mut tx_ctrs,
                        ) && aspace.arm_readonly_private_4k(
                            memory_addr::VirtAddr::from(mid_va),
                            mid_pages,
                            &mut rx_mid_raw,
                            &mut rx_mid_ctrs,
                        );
                        *self.shared.copy_proof.lock() = if armed {
                            Some(CopyProof {
                                tx_epoch: tx_aspace.page_table().verified_epoch(),
                                rx_epoch: aspace.page_table().verified_epoch(),
                                tx_mem: Arc::downgrade(&curr_mem),
                                rx_mem: Arc::downgrade(&rx.memory),
                                tx_va,
                                rx_va: rx.va,
                                len: total,
                                tx_raw,
                                tx_ctrs,
                                rx_mid_raw,
                                rx_mid_ctrs,
                            })
                        } else {
                            None
                        };
                    } else {
                        *self.shared.copy_proof.lock() = None;
                    }
                }
            } else {
                *self.shared.copy_proof.lock() = None;
                while copied < total {
                    let va = memory_addr::VirtAddr::from(rx.va + copied);
                    let Some((start_pa, mut run_len)) = aspace.query_user_writable(va) else {
                        break;
                    };
                    run_len = run_len.min(total - copied);
                    let mut next_pa = start_pa.as_usize() + run_len;
                    while copied + run_len < total {
                        let next_va = memory_addr::VirtAddr::from(rx.va + copied + run_len);
                        let Some((pa, avail)) = aspace.query_user_writable(next_va) else {
                            break;
                        };
                        if pa.as_usize() != next_pa {
                            break;
                        }
                        let take = avail.min(total - copied - run_len);
                        run_len += take;
                        next_pa += take;
                    }
                    let dst = unsafe {
                        core::slice::from_raw_parts_mut(
                            axhal::mem::phys_to_virt(start_pa).as_mut_ptr(),
                            run_len,
                        )
                    };
                    match src.read(dst) {
                        Ok(0) => break,
                        Ok(n) => {
                            copied += n;
                            if n < run_len {
                                break;
                            }
                        }
                        Err(e) => {
                            if copied == 0 {
                                err = Some(e);
                            }
                            break;
                        }
                    }
                }
            }
        }
        reader.as_thread().pipe_transfer.store(copied, Ordering::Release);
        let res = match err {
            Some(e) => Err(e),
            None => Ok(copied),
        };
        Some((reader, res))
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
            if let Some((bytes, n)) = self.read_token(dst.remaining_mut())? {
                return dst.write(&bytes[..n]);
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
                *slot = Some(BufferedReader { task: task.clone(), direct: None });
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
                if slot.as_ref().is_some_and(|r| Arc::ptr_eq(&r.task, &curr)) {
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
            let mut bytes = [0u8; 8];
            let written = src.read(&mut bytes[..size])?;
            if written == 0 {
                return Ok(0);
            }
            let wake = self.publish_short(&mut self.shared.tiny.lock(), bytes, written);
            if let Some(wake) = wake {
                wake.wake();
                if written == size || self.nonblocking() {
                    return Ok(written);
                }
                return self.write_remaining(src, size, written);
            }
            let mut ring = self.shared.buffer.lock();
            self.shared.flush_tiny_into(&mut ring);
            if ring.vacant_len() >= written {
                let empty = ring.is_empty();
                ring.push_slice(&bytes[..written]);
                self.shared.tiny.lock().bulk_active = true;
                drop(ring);
                if empty {
                    self.shared.notify_readers();
                }
                if written == size || self.nonblocking() {
                    return Ok(written);
                }
                // A vectored source may supply only part of the request.
                return self.write_remaining(src, size, written);
            }
            // Buffer full: copy failed to fit, retry via write_remaining with already-read bytes.
            drop(ring);
            let mut slice = &bytes[..written];
            let pushed = self.write_remaining(&mut slice, written, 0)?;
            if pushed == size || self.nonblocking() {
                return Ok(pushed);
            }
            return self.write_remaining(src, size, pushed);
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

    #[inline(always)]
    fn nonblocking(&self) -> bool {
        let order = if axtask::SINGLE_CPU { Ordering::Relaxed } else { Ordering::Acquire };
        self.non_blocking.load(order)
    }

    fn ioctl(&self, cmd: u32, arg: usize) -> AxResult<usize> {
        match cmd {
            FIONREAD => {
                let mut ring = self.shared.buffer.lock();
                self.shared.flush_tiny_into(&mut ring);
                (arg as *mut u32).vm_write(ring.occupied_len() as u32)?;
                Ok(0)
            }
            _ => Err(AxError::NotATty),
        }
    }
}

impl Pipe {
    // Both slices are unpublished until advance_write_index. On a fault
    // keep PIPE_BUF-sized requests atomic. A larger write can commit a
    // complete first slice and return that short count without retrying.
    fn copy_to_ring(
        src: &mut IoSrc, size: usize, left: &mut [u8], right: &mut [u8],
    ) -> AxResult<(usize, bool)> {
        let first = src.read(left)?;
        if first != left.len() || right.is_empty() || src.remaining() == 0 {
            return Ok((first, false));
        }
        match src.read(right) {
            Ok(extra) => Ok((first + extra, false)),
            Err(AxError::BadAddress) if first > 0 && size > linux_raw_sys::general::PIPE_BUF as usize => {
                Ok((first, true))
            }
            Err(err) => Err(err),
        }
    }

    fn write_remaining(&self, src: &mut IoSrc, size: usize, already_written: usize) -> AxResult<usize> {
        let total_written = core::cell::Cell::new(already_written);

        let mut attempt = |waiter: Option<&Waker>| {
            axtask::future::poll_rt_preempt();
            if self.closed() {
                raise_pipe();
                return if total_written.get() == 0 { Err(AxError::BrokenPipe) } else { Ok(total_written.get()) };
            }

            let (written, was_empty, retry, short) = {
                let mut prod = self.shared.buffer.lock();
                self.shared.flush_tiny_into(&mut prod);
                let target_cap = self.shared.logical_capacity.load(Ordering::Acquire);
                if prod.capacity().get() < target_cap && prod.vacant_len() < src.remaining() {
                    let old_buffer = mem::replace(&mut *prod, HeapRb::new(target_cap));
                    let (left, right) = old_buffer.as_slices();
                    prod.push_slice(left);
                    prod.push_slice(right);
                }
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
                if was_empty && self.shared.tiny.lock().len == 0
                    && let Some((reader, res)) = self.try_direct_write(src)
                {
                    match res {
                        Ok(n) if n > 0 => {
                            drop(prod);
                            // Preserve FIFO order. A successful direct wake
                            // can reserve an empty local RR queue.
                            axtask::unblock_pipe_reader(reader);
                            if self.shared.poll_rx_waiters.load(Ordering::Acquire)
                                && self.shared.poll_rx_waiters.swap(false, Ordering::AcqRel)
                            {
                                self.shared.poll_rx.wake();
                            }
                            total_written.set(total_written.get() + n);
                            if total_written.get() == size || self.nonblocking() {
                                if total_written.get() == size && axtask::SINGLE_CPU && !self.nonblocking() {
                                    axtask::yield_now();
                                }
                                return Ok(total_written.get());
                            }
                            return Err(AxError::WouldBlock);
                        }
                        Err(e) => {
                            drop(prod);
                            axtask::unblock_owned_task(reader);
                            return Err(e);
                        }
                        Ok(_) => {
                            // Zero bytes copied directly (e.g., COW or unresident rx page).
                            // Wake reader after pushing to the ring below so it can fault normally.
                            let (left, right) = prod.vacant_slices_mut();
                            let left = unsafe {
                                core::slice::from_raw_parts_mut(left.as_mut_ptr().cast::<u8>(), left.len())
                            };
                            let right = unsafe {
                                core::slice::from_raw_parts_mut(right.as_mut_ptr().cast::<u8>(), right.len())
                            };
                            let (count, short) = match Self::copy_to_ring(src, size, left, right) {
                                Ok(done) => done,
                                Err(err) => {
                                    // Keep the ring unpublished on either
                                    // fault and release the claimed reader.
                                    drop(prod);
                                    axtask::unblock_owned_task(reader);
                                    return Err(err);
                                }
                            };
                            unsafe { prod.advance_write_index(count) };
                            if count > 0 {
                                self.shared.tiny.lock().bulk_active = true;
                            }
                            drop(prod);
                            axtask::unblock_owned_task(reader);
                            // The ring is shared with other readers, including
                            // the one-byte slot. A large read need not drain it.
                            if count != 0 {
                                self.shared.notify_readers();
                            }
                            total_written.set(total_written.get() + count);
                            if short || total_written.get() == size || self.nonblocking() {
                                return Ok(total_written.get());
                            }
                            return Err(AxError::WouldBlock);
                        }
                    }
                }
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
                let (count, short) = Self::copy_to_ring(src, size, left, right)?;
                unsafe { prod.advance_write_index(count) };
                if count > 0 {
                    self.shared.tiny.lock().bulk_active = true;
                }
                let mut retry = false;
                if !short && total_written.get() + count < size && !self.nonblocking()
                    && let Some(w) = waiter
                {
                    if prod.vacant_len() == 0 {
                        self.shared.register_poll_tx(w);
                        retry = self.closed();
                    } else {
                        retry = count != 0;
                    }
                }
                (count, was_empty, retry, short)
            };
            if retry && let Some(w) = waiter {
                w.wake_by_ref();
            }
            if written > 0 {
                if was_empty {
                    self.shared.notify_readers();
                }
                total_written.set(total_written.get() + written);
                if short || total_written.get() == size || self.nonblocking() {
                    return Ok(total_written.get());
                }
            }
            Err(AxError::WouldBlock)
        };
        let curr = current();
        loop {
            axtask::future::poll_rt_preempt();
            if curr.take_interrupt() {
                return if total_written.get() == 0 { Err(AxError::Interrupted) } else { Ok(total_written.get()) };
            }
            let before = total_written.get();
            let generation = self.shared.write_generation.load(Ordering::Acquire);
            match attempt(None) {
                // Earlier iterations may already have reached a reader.
                Err(AxError::BadAddress) if before != 0 => return Ok(before),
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
                    Err(AxError::Interrupted | AxError::BrokenPipe | AxError::BadAddress)
                        if total_written.get() != 0 => Ok(total_written.get()),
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
        let mut buf = self.shared.buffer.lock();
        self.shared.flush_tiny_into(&mut buf);
        if self.read_side {
            events.set(IoEvents::IN, buf.occupied_len() > 0);
            events.set(IoEvents::HUP, self.closed());
        } else {
            let cap = self.shared.logical_capacity.load(Ordering::Acquire);
            events.set(IoEvents::OUT, buf.occupied_len() < cap);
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
