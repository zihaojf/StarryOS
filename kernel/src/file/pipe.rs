use alloc::{borrow::Cow, format, sync::Arc};
use core::{
    mem,
    sync::atomic::{AtomicBool, Ordering},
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
    endpoint_closed: AtomicBool,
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
        self.shared.poll_rx.wake();
        self.shared.poll_tx.wake();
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
            endpoint_closed: AtomicBool::new(false),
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
            self.shared.poll_tx.wake();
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

impl FileLike for Pipe {
    fn read(&self, dst: &mut IoDst) -> AxResult<usize> {
        if !self.is_read() {
            return Err(AxError::BadFileDescriptor);
        }
        if dst.is_full() {
            return Ok(0);
        }

        self.blocking_io(IoEvents::IN, |waiter| {
            let cons = self.shared.buffer.lock();
            let (left, right) = cons.as_slices();
            if left.is_empty() && right.is_empty() {
                // The buffer lock excludes producers until registration is visible.
                // Close can race independently, so check it after registering.
                if let Some(w) = waiter {
                    self.shared.poll_rx.register(w);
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
                self.shared.poll_tx.wake();
            }
            Ok(count)
        })
    }

    fn write(&self, src: &mut IoSrc) -> AxResult<usize> {
        if !self.is_write() {
            return Err(AxError::BadFileDescriptor);
        }
        let size = src.remaining();
        if size == 0 {
            return Ok(0);
        }

        let mut total_written = 0;

        self.blocking_io(IoEvents::OUT, |waiter| {
            if self.closed() {
                raise_pipe();
                return Err(AxError::BrokenPipe);
            }

            let (written, was_empty, retry) = {
                let mut prod = self.shared.buffer.lock();
                if prod.vacant_len() == 0 {
                    if let Some(w) = waiter {
                        self.shared.poll_tx.register(w);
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
                if total_written + count < size && !self.nonblocking()
                    && let Some(w) = waiter
                {
                    if prod.vacant_len() == 0 {
                        self.shared.poll_tx.register(w);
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
                    self.shared.poll_rx.wake();
                }
                total_written += written;
                if total_written == size || self.nonblocking() {
                    return Ok(total_written);
                }
            }
            Err(AxError::WouldBlock)
        })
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
            self.shared.poll_rx.register(context.waker());
        }
        if events.contains(IoEvents::OUT) {
            self.shared.poll_tx.register(context.waker());
        }
        // Endpoint closure wakes both data queues as well.
        if !events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.shared.poll_close.register(context.waker());
        }
    }
}
