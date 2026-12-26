use alloc::sync::Arc;
use core::ops::Deref;
use core::sync::atomic::{AtomicIsize, Ordering};

use linked_list_r4l::{GetLinks, Links, List};

use crate::BaseScheduler;

/// A task wrapper for the [`RRScheduler`].
///
/// It add a time slice counter to use in round-robin scheduling.
// Keep the wake-up budget adjacent to the task header, before the saved context.
#[repr(C)]
pub struct RRTask<T, const MAX_TIME_SLICE: usize> {
    time_slice: AtomicIsize,
    inner: T,
    links: Links<Self>,
}

impl<T, const S: usize> RRTask<T, S> {
    /// Creates a new [`RRTask`] from the inner task struct.
    pub const fn new(inner: T) -> Self {
        Self {
            inner,
            time_slice: AtomicIsize::new(S as isize),
            links: Links::new(),
        }
    }

    /// Initialize an unpublished scheduler slot without staging another
    /// copy of the task and its saved CPU context on the kernel stack.
    #[inline(always)]
    pub fn write_into(slot: &mut core::mem::MaybeUninit<Self>, inner: T) {
        let p = slot.as_mut_ptr();
        // SAFETY: the slot is exclusive and aligned, and no reference to
        // the wrapper is formed until all three fields have been written.
        unsafe {
            (&raw mut (*p).time_slice).write(AtomicIsize::new(S as isize));
            (&raw mut (*p).links).write(Links::new());
            (&raw mut (*p).inner).write(inner);
        }
    }

    fn time_slice(&self) -> isize {
        self.time_slice.load(Ordering::Acquire)
    }

    /// Give up the current budget at the next safe scheduling point.
    #[inline]
    pub fn expire_time_slice(&self) {
        self.time_slice.store(0, Ordering::Release);
    }

    /// Reset the budget when waking directly into the next dispatch slot.
    pub fn reset_time_slice(&self) {
        self.time_slice.store(S as isize, Ordering::Release);
    }

    /// Mutates the payload under exclusive ownership before scheduling.
    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Returns a reference to the inner task struct.
    pub const fn inner(&self) -> &T {
        &self.inner
    }
}

impl<T, const MAX_TIME_SLICE: usize> GetLinks for RRTask<T, MAX_TIME_SLICE> {
    type EntryType = Self;

    fn get_links(data: &Self::EntryType) -> &Links<Self::EntryType> {
        &data.links
    }
}

impl<T, const S: usize> Deref for RRTask<T, S> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// A simple [Round-Robin] (RR) preemptive scheduler.
///
/// It's very similar to the [`FifoScheduler`], but every task has a time slice
/// counter that is decremented each time a timer tick occurs. When the current
/// task's time slice counter reaches zero, the task is preempted and needs to
/// be rescheduled.
///
/// It internally uses a linked list as the ready queue.
///
/// [Round-Robin]: https://en.wikipedia.org/wiki/Round-robin_scheduling
/// [`FifoScheduler`]: crate::FifoScheduler
pub struct RRScheduler<T, const MAX_TIME_SLICE: usize> {
    // A synchronous wake into an empty queue already owns the first turn.
    // New arrivals join the list behind it, even across ticks and yields.
    reserved: Option<Arc<RRTask<T, MAX_TIME_SLICE>>>,
    ready_queue: List<Arc<RRTask<T, MAX_TIME_SLICE>>>,
}

impl<T, const S: usize> RRScheduler<T, S> {
    /// Whether a direct wake can take the next turn without overtaking queued work.
    pub fn ready_empty(&self) -> bool {
        self.reserved.is_none() && self.ready_queue.is_empty()
    }

    /// Whether the next dispatch will consume a synchronous wake.
    pub fn has_reservation(&self) -> bool {
        self.reserved.is_some()
    }

    /// Give a synchronous wake the first turn if there is no older work.
    pub fn reserve_next(&mut self, task: Arc<RRTask<T, S>>) -> bool {
        task.reset_time_slice();
        if self.ready_empty() {
            self.reserved = Some(task);
            true
        } else {
            self.ready_queue.push_back(task);
            false
        }
    }

    /// Creates a new empty [`RRScheduler`].
    pub const fn new() -> Self {
        Self {
            reserved: None,
            ready_queue: List::new(),
        }
    }
    /// get the name of scheduler
    pub fn scheduler_name() -> &'static str {
        "Round-robin"
    }
}

impl<T, const S: usize> BaseScheduler for RRScheduler<T, S> {
    type SchedItem = Arc<RRTask<T, S>>;

    fn init(&mut self) {}

    fn add_task(&mut self, task: Self::SchedItem) {
        self.ready_queue.push_back(task);
    }

    fn remove_task(&mut self, task: &Self::SchedItem) -> Option<Self::SchedItem> {
        if self.reserved.as_ref().is_some_and(|t| Arc::ptr_eq(t, task)) {
            return self.reserved.take();
        }
        unsafe { self.ready_queue.remove(task) }
    }

    fn pick_next_task(&mut self) -> Option<Self::SchedItem> {
        self.reserved.take().or_else(|| self.ready_queue.pop_front())
    }

    fn put_prev_task(&mut self, prev: Self::SchedItem, preempt: bool) {
        if preempt && prev.time_slice() > 0 {
            // A preempted task with budget goes in front of the reservation.
            if let Some(next) = self.reserved.take() {
                self.ready_queue.push_front(next);
            }
            self.ready_queue.push_front(prev)
        } else {
            prev.reset_time_slice();
            self.ready_queue.push_back(prev)
        }
    }

    fn task_tick(&mut self, current: &Self::SchedItem) -> bool {
        let old_slice = current.time_slice.fetch_sub(1, Ordering::Release);
        old_slice <= 1
    }

    fn set_priority(&mut self, _task: &Self::SchedItem, _prio: isize) -> bool {
        false
    }
}

impl<T, const S: usize> Default for RRScheduler<T, S> {
    fn default() -> Self {
        Self::new()
    }
}
