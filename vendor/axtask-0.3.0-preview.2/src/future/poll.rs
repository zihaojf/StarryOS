use core::{future::poll_fn, task::Poll};

use axerrno::{AxError, AxResult};
use axpoll::{IoEvents, Pollable};

/// A helper to wrap a synchronous non-blocking I/O function into an
/// asynchronous function.
///
/// # Arguments
///
/// * `pollable`: The pollable object to register for I/O events.
/// * `events`: The I/O events to wait for.
/// * `non_blocking`: If true, the function will return `AxError::WouldBlock`
///   immediately when the I/O operation would block.
/// * `f`: The synchronous non-blocking I/O function to be wrapped. It should
///   return `AxError::WouldBlock` when the operation would block.
pub async fn poll_io<P: Pollable, F: FnMut() -> AxResult<T>, T>(
    pollable: &P,
    events: IoEvents,
    non_blocking: bool,
    f: F,
) -> AxResult<T> {
    poll_io_inner(pollable, events, non_blocking, f, false).await
}

async fn poll_io_inner<P: Pollable, F: FnMut() -> AxResult<T>, T>(
    pollable: &P,
    events: IoEvents,
    non_blocking: bool,
    mut f: F,
    mut already_blocked: bool,
) -> AxResult<T> {
    super::interruptible(poll_fn(move |cx| {
        // blocking_io already tried once. On subsequent wakes try the ready
        // path first, so we don't arm a new waker for completed operations.
        if !core::mem::take(&mut already_blocked) {
            match f() {
                Err(AxError::WouldBlock) if !non_blocking => {}
                result => return Poll::Ready(result),
            }
        }
        pollable.register(cx, events);
        // Never skip this check: readiness may have changed before registration.
        match f() {
            Err(AxError::WouldBlock) => Poll::Pending,
            result => Poll::Ready(result),
        }
    }))
    .await?
}

/// Run an interruptible I/O operation, registering a real waker only if it blocks.
pub fn blocking_io<P: Pollable, F: FnMut() -> AxResult<T>, T>(
    pollable: &P,
    events: IoEvents,
    non_blocking: bool,
    mut f: F,
) -> AxResult<T> {
    if crate::current().take_interrupt() {
        return Err(AxError::Interrupted);
    }
    match f() {
        Err(AxError::WouldBlock) if !non_blocking => {
            super::block_on(poll_io_inner(pollable, events, false, f, true))
        }
        result => result,
    }
}

#[cfg(feature = "irq")]
/// Registers a waker for the given IRQ number.
pub fn register_irq_waker(irq: usize, waker: &core::task::Waker) {
    use alloc::collections::{BTreeMap, btree_map::Entry};

    use axpoll::PollSet;
    use kspin::SpinNoIrq;

    static POLL_IRQ: SpinNoIrq<BTreeMap<usize, PollSet>> = SpinNoIrq::new(BTreeMap::new());

    fn irq_hook(irq: usize) {
        if let Some(s) = POLL_IRQ.lock().get(&irq) {
            s.wake();
        }
    }

    match POLL_IRQ.lock().entry(irq) {
        Entry::Vacant(e) => {
            axhal::irq::register_irq_hook(irq_hook);
            axhal::irq::set_enable(irq, true);
            e.insert(PollSet::new())
        }
        Entry::Occupied(e) => e.into_mut(),
    }
    .register(waker);
}
