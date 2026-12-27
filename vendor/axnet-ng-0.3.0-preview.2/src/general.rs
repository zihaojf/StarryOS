use alloc::{sync::Arc, task::Wake};
use core::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    task::Waker,
    time::Duration,
};

use axerrno::{AxError, AxResult};
use axsync::spin::SpinNoIrq;
use axtask::AxTaskRef;
use axpoll::{IoEvents, Pollable};
use axtask::future::{block_on, blocking_io, poll_io, timeout};

use crate::{
    get_service,
    options::{Configurable, GetSocketOption, SetSocketOption},
};

pub(crate) const SHORT_MESSAGE: usize = 64;

// One direct reader per socket direction. While registering device wakes
// and rechecking the queue we must remember a concurrent send. Only the
// owner can return the slot to Idle, including on a signal or failed park.
enum ReadSlot {
    Idle,
    Arming,
    Waiting(AxTaskRef),
    Notified,
}

pub(crate) struct ShortReader {
    slot: SpinNoIrq<ReadSlot>,
    active: AtomicBool,
}

impl ShortReader {
    pub fn new() -> Self {
        Self {
            slot: SpinNoIrq::new(ReadSlot::Idle),
            active: AtomicBool::new(false),
        }
    }

    pub fn reserve(&self) -> bool {
        let mut slot = self.slot.lock();
        if !matches!(*slot, ReadSlot::Idle) {
            return false;
        }
        *slot = ReadSlot::Waiting(axtask::current().clone());
        self.active.store(true, Ordering::Release);
        true
    }

    pub fn finish(&self) {
        let mut slot = self.slot.lock();
        self.active.store(false, Ordering::Release);
        *slot = ReadSlot::Idle;
    }

    pub fn notify(&self) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let mut slot = self.slot.lock();
        if matches!(*slot, ReadSlot::Idle) {
            return;
        }
        if let ReadSlot::Waiting(task) = core::mem::replace(&mut *slot, ReadSlot::Notified) {
            // The UP scheduler reserves this reader for the next dispatch,
            // behind real-time work. The sender still owns its time slice.
            axtask::handoff_locked_reader(task, &slot);
        }
    }

    pub fn recv<T>(
        &self,
        mut arm_if_empty: impl FnMut() -> bool,
        mut read: impl FnMut() -> AxResult<T>,
    ) -> AxResult<T> {
        loop {
            if axtask::current().take_interrupt() {
                return Err(AxError::Interrupted);
            }
            match read() {
                Err(AxError::WouldBlock) => {}
                result => return result,
            }
            {
                let mut slot = self.slot.lock();
                if !matches!(*slot, ReadSlot::Idle) {
                    return Err(AxError::WouldBlock);
                }
                *slot = ReadSlot::Arming;
                self.active.store(true, Ordering::Release);
            }
            let armed = arm_if_empty();
            if armed {
                axtask::park_with(&self.slot, |task, slot| {
                    if !matches!(slot, ReadSlot::Arming) {
                        return false;
                    }
                    *slot = ReadSlot::Waiting(task.clone());
                    true
                });
            }
            self.finish();
            if !armed {
                return Err(AxError::WouldBlock);
            }
        }
    }
}

impl Wake for ShortReader {
    fn wake(self: Arc<Self>) {
        self.notify();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.notify();
    }
}

/// General options for all sockets.
pub(crate) struct GeneralOptions {
    /// Whether the socket is non-blocking.
    nonblock: AtomicBool,
    /// Whether the socket should reuse the address.
    reuse_address: AtomicBool,

    send_timeout_nanos: AtomicU64,
    recv_timeout_nanos: AtomicU64,

    device_mask: AtomicU32,
    local_send_pending: AtomicBool,
}
impl Default for GeneralOptions {
    fn default() -> Self {
        Self::new()
    }
}
impl GeneralOptions {
    pub fn new() -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            reuse_address: AtomicBool::new(false),

            send_timeout_nanos: AtomicU64::new(0),
            recv_timeout_nanos: AtomicU64::new(0),

            device_mask: AtomicU32::new(0),
            local_send_pending: AtomicBool::new(false),
        }
    }

    #[inline]
    fn short_handoff(capacity: usize) -> bool {
        axtask::SINGLE_CPU && (1..=SHORT_MESSAGE).contains(&capacity)
    }

    pub fn can_handoff(&self, capacity: usize) -> bool {
        Self::short_handoff(capacity) && !self.nonblocking() && self.recv_timeout().is_none()
    }

    /// Only after checking both DONTWAIT and socket mode on this same
    /// IRQ-off empty-queue path, without dropping the queue lock.
    #[inline]
    pub(crate) fn can_park_blocking(&self, capacity: usize) -> bool {
        Self::short_handoff(capacity) && self.recv_timeout().is_none()
    }

    pub fn nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Relaxed)
    }

    pub fn reuse_address(&self) -> bool {
        self.reuse_address.load(Ordering::Relaxed)
    }

    pub fn send_timeout(&self) -> Option<Duration> {
        let nanos = self.send_timeout_nanos.load(Ordering::Relaxed);
        (nanos > 0).then(|| Duration::from_nanos(nanos))
    }

    pub fn recv_timeout(&self) -> Option<Duration> {
        let nanos = self.recv_timeout_nanos.load(Ordering::Relaxed);
        (nanos > 0).then(|| Duration::from_nanos(nanos))
    }

    pub fn set_device_mask(&self, mask: u32) {
        self.device_mask.store(mask, Ordering::Release);
    }

    pub fn device_mask(&self) -> u32 {
        self.device_mask.load(Ordering::Acquire)
    }

    pub fn register_waker(&self, waker: &Waker) {
        get_service().register_waker(self.device_mask(), waker, true);
    }

    pub fn send_poller<P: Pollable, F: FnMut() -> AxResult<T>, T>(
        &self,
        pollable: &P,
        f: F,
    ) -> AxResult<T> {
        let duration = self.send_timeout();
        if duration.is_none() {
            return blocking_io(pollable, IoEvents::OUT, self.nonblocking(), f);
        }
        block_on(timeout(
            duration,
            poll_io(pollable, IoEvents::OUT, self.nonblocking(), f),
        ))?
    }

    pub(crate) fn note_local_send(&self) {
        self.local_send_pending.store(true, Ordering::Relaxed);
    }

    pub fn take_local_send(&self) -> bool {
        self.local_send_pending.swap(false, Ordering::Relaxed)
    }

    /// After a short loopback send the peer can already be runnable. Give it
    /// one scheduling turn if a blocking read would otherwise poll and sleep.
    pub(crate) fn recv_ip<P: Pollable, T>(
        &self,
        socket: &P,
        capacity: usize,
        mut read: impl FnMut() -> AxResult<T>,
    ) -> AxResult<T> {
        // Streaming readers do not need to touch the per-socket handoff flag.
        if capacity > crate::consts::STANDARD_MTU || !self.local_send_pending.load(Ordering::Relaxed) {
            return self.recv_poller(socket, || crate::try_io(&mut read));
        }
        let mut handoff = self.take_local_send()
            && !self.nonblocking() && self.recv_timeout().is_none();
        self.recv_poller(socket, || {
            crate::try_io(|| match read() {
                Err(axerrno::AxError::WouldBlock) if core::mem::take(&mut handoff) => {
                    axtask::yield_now();
                    read()
                }
                result => result,
            })
        })
    }

    pub fn recv_poller<P: Pollable, F: FnMut() -> AxResult<T>, T>(
        &self,
        pollable: &P,
        f: F,
    ) -> AxResult<T> {
        let duration = self.recv_timeout();
        if duration.is_none() {
            return blocking_io(pollable, IoEvents::IN, self.nonblocking(), f);
        }
        block_on(timeout(
            duration,
            poll_io(pollable, IoEvents::IN, self.nonblocking(), f),
        ))?
    }
}
impl Configurable for GeneralOptions {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> AxResult<bool> {
        use GetSocketOption as O;
        match option {
            O::Error(error) => {
                // TODO(mivik): actual logic
                **error = 0;
            }
            O::NonBlocking(nonblock) => {
                **nonblock = self.nonblocking();
            }
            O::ReuseAddress(reuse) => {
                **reuse = self.reuse_address();
            }
            O::SendTimeout(timeout) => {
                **timeout = Duration::from_nanos(self.send_timeout_nanos.load(Ordering::Relaxed));
            }
            O::ReceiveTimeout(timeout) => {
                **timeout = Duration::from_nanos(self.recv_timeout_nanos.load(Ordering::Relaxed));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> AxResult<bool> {
        use SetSocketOption as O;

        match option {
            O::NonBlocking(nonblock) => {
                self.nonblock.store(*nonblock, Ordering::Relaxed);
            }
            O::ReuseAddress(reuse) => {
                self.reuse_address.store(*reuse, Ordering::Relaxed);
            }
            O::SendTimeout(timeout) => {
                self.send_timeout_nanos
                    .store(timeout.as_nanos() as u64, Ordering::Relaxed);
            }
            O::ReceiveTimeout(timeout) => {
                self.recv_timeout_nanos
                    .store(timeout.as_nanos() as u64, Ordering::Relaxed);
            }
            O::SendBuffer(_) | O::ReceiveBuffer(_) => {
                // TODO(mivik): implement buffer size options
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
