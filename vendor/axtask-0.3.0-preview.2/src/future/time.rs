use alloc::collections::BTreeMap;
use core::{
    fmt,
    pin::Pin,
    sync::atomic::{AtomicI32, Ordering},
    task::{Context, Poll, Waker},
    time::Duration,
};

use axerrno::AxError;
use axhal::time::{TimeValue, wall_time};
use futures_util::{FutureExt, select_biased};

#[cfg(all(feature = "irq", not(feature = "smp")))]
use core::sync::atomic::AtomicU64;

/// Default upper bound on CPU wake-up latency when no constraint is active.
pub const DEFAULT_CPU_LATENCY_US: i32 = 2_000_000_000;
static CPU_LATENCY_US: AtomicI32 = AtomicI32::new(DEFAULT_CPU_LATENCY_US);

/// Effective minimum across open CPU latency requests, in microseconds.
pub fn cpu_latency_us() -> i32 {
    CPU_LATENCY_US.load(Ordering::Relaxed)
}

/// Publish the effective bound. No data other than the scalar is shared.
pub fn set_cpu_latency_us(value: i32) {
    CPU_LATENCY_US.store(value, Ordering::Relaxed);
}

// A hint for the return-to-user path, never a substitute for the timer tree.
// The single CPU updates it with interrupts disabled. It publishes no pointers.
#[cfg(all(feature = "irq", not(feature = "smp")))]
static POLL_DEADLINE_NS: AtomicU64 = AtomicU64::new(u64::MAX);

// A timer can leave the tree before its task runs or re-enrolls. Do not
// start reclaiming its peers' address spaces in that gap.
#[cfg(all(feature = "irq", not(feature = "smp")))]
static RT_COOLDOWN_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(all(feature = "irq", not(feature = "smp")))]
#[inline]
fn note_rt_wakeup(now: u64) {
    RT_COOLDOWN_NS.store(now.saturating_add(20_000_000), Ordering::Relaxed);
}

#[cfg(all(feature = "irq", not(feature = "smp")))]
#[inline]
pub(crate) fn is_rt_busy() -> bool {
    if has_realtime_timer() || crate::current().is_realtime() {
        return true;
    }
    let until = RT_COOLDOWN_NS.load(Ordering::Relaxed);
    until != 0 && axhal::time::monotonic_time_nanos() < until
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TimerKey {
    deadline: TimeValue,
    key: u64,
}

enum TimerWaiter {
    Future(Waker),
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    Sleeper { task: crate::AxTaskRef, realtime: bool },
}

// Deadline order for small sets of direct RT sleepers on one CPU.
// The index vector is a permutation: a sorted live prefix followed by
// free slots. Insertion moves byte-sized indices only. Expiry takes the
// last live index, without allocation or moving another task reference.
// Overflow and all ordinary timers stay in the original ordered tree.
#[cfg(all(feature = "irq", not(feature = "smp")))]
struct RtSleepers {
    slots: [Option<(TimerKey, crate::AxTaskRef)>; 16],
    order: [u8; 16],
    len: usize,
}

#[cfg(all(feature = "irq", not(feature = "smp")))]
impl RtSleepers {
    const fn new() -> Self {
        Self {
            slots: [const { None }; 16],
            order: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            len: 0,
        }
    }

    #[inline]
    fn key(&self, index: usize) -> TimerKey {
        self.slots[self.order[index] as usize].as_ref().unwrap().0
    }

    #[inline]
    fn first(&self) -> Option<TimerKey> {
        (self.len != 0).then(|| self.key(self.len - 1))
    }

    #[inline]
    fn insert(&mut self, key: TimerKey, task: crate::AxTaskRef) {
        let mut i = self.len;
        let slot = self.order[i];
        while i != 0 && key > self.key(i - 1) {
            self.order[i] = self.order[i - 1];
            i -= 1;
        }
        self.order[i] = slot;
        self.slots[slot as usize] = Some((key, task));
        self.len += 1;
    }

    #[inline]
    fn remove(&mut self, i: usize) -> TimerWaiter {
        let slot = self.order[i];
        self.len -= 1;
        if i != self.len {
            self.order.copy_within(i + 1..=self.len, i);
            self.order[self.len] = slot;
        }
        let (_, task) = self.slots[slot as usize].take().unwrap();
        TimerWaiter::Sleeper { task, realtime: true }
    }

    fn find(&self, key: &TimerKey) -> Option<usize> {
        // Only interrupted and spuriously woken tasks normally search.
        (0..self.len).find(|&i| self.key(i) == *key)
    }
}

struct TimerRuntime {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    direct: RtSleepers,
    key: u64,
    wheel: BTreeMap<TimerKey, TimerWaiter>,
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    rt_waiters: usize,
    /// Monotonic deadline (ns) currently programmed into the hardware timer,
    /// `0` when this runtime has not armed it (e.g. the timer just fired).
    armed: u64,
}

impl TimerRuntime {
    const fn new() -> Self {
        TimerRuntime {
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            direct: RtSleepers::new(),
            key: 0,
            wheel: BTreeMap::new(),
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            rt_waiters: 0,
            armed: 0,
        }
    }

    /// Programs the hardware timer at `mono_ns` if that is earlier than what is
    /// already armed.
    ///
    /// Without this, a task asking for a 1 ms sleep right after a 10 ms tick
    /// would only be woken at the next tick: sub-tick sleeps would silently
    /// degrade to the tick period.
    #[cfg(feature = "irq")]
    fn arm_earliest(&mut self, mono_ns: u64) {
        // Never overwrite an earlier or already-due hardware timer with a later
        // deadline: if `self.armed <= now`, its IRQ is already pending or due
        // immediately, so overwriting it would cancel that wakeup (and any
        // periodic tick) and strand earlier sleepers until the new deadline.
        if self.armed != 0 && mono_ns >= self.armed {
            return;
        }
        self.armed = mono_ns;
        axhal::time::set_oneshot_timer(mono_ns);
    }

    #[cfg(feature = "irq")]
    fn monotonic_ns(deadline: TimeValue) -> u64 {
        (deadline.as_nanos() as u64).saturating_sub(axhal::time::epochoffset_nanos())
    }

    #[cfg(feature = "irq")]
    fn arm_wall_deadline(&mut self, deadline: TimeValue) {
        let mono_ns = Self::monotonic_ns(deadline);
        // Keep a 10 us floor to avoid zero-length IRQ storms from tick rounding.
        self.arm_earliest(mono_ns.max(axhal::time::monotonic_time_nanos() + 10_000));
    }

    fn add(&mut self, deadline: TimeValue, waiter: TimerWaiter) -> Option<TimerKey> {
        if deadline <= wall_time() {
            return None;
        }

        let key = TimerKey {
            deadline,
            key: self.key,
        };
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if matches!(waiter, TimerWaiter::Sleeper { realtime: true, .. }) {
            self.rt_waiters += 1;
        }
        match waiter {
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            TimerWaiter::Sleeper { task, realtime: true }
                if self.direct.len < self.direct.slots.len() =>
            {
                self.direct.insert(key, task);
            }
            other => { self.wheel.insert(key, other); }
        }
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if self.rt_waiters != 0 {
            self.publish_deadline();
        }
        self.key += 1;

        // Pull the hardware timer in so that a sub-tick sleep fires exactly at
        // its deadline instead of at the next periodic tick. `arm_earliest`
        // keeps whatever is already programmed if that is still earlier.
        #[cfg(feature = "irq")]
        self.arm_wall_deadline(deadline);

        Some(key)
    }

    #[inline]
    fn first_key(&self) -> Option<TimerKey> {
        let tree = self.wheel.first_key_value().map(|(key, _)| *key);
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if let Some(head) = self.direct.first() {
            return Some(tree.map_or(head, |other| head.min(other)));
        }
        tree
    }

    fn poll(&mut self, key: &TimerKey, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(TimerWaiter::Future(w)) = self.wheel.get_mut(key) {
            w.clone_from(cx.waker());
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }

    // Keep ordinary timers ahead of a real-time sleeper in expiry order. A
    // scheduling policy change cannot unbalance the count: it describes the
    // outstanding direct sleeps, not the task's priority at removal time.
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    fn publish_deadline(&self) {
        let next = if self.rt_waiters == 0 {
            u64::MAX
        } else {
            Self::monotonic_ns(self.first_key().unwrap().deadline)
        };
        POLL_DEADLINE_NS.store(next, Ordering::Relaxed);
    }

    #[cfg(all(feature = "irq", not(feature = "smp")))]
    fn removed(&mut self, waiter: &TimerWaiter) {
        if self.rt_waiters != 0 {
            if matches!(waiter, TimerWaiter::Sleeper { realtime: true, .. }) {
                self.rt_waiters -= 1;
            }
            self.publish_deadline();
        }
    }

    fn cancel(&mut self, key: &TimerKey) {
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        let removed = match self.direct.find(key) {
            Some(i) => Some(self.direct.remove(i)),
            None => self.wheel.remove(key),
        };
        #[cfg(not(all(feature = "irq", not(feature = "smp"))))]
        let removed = self.wheel.remove(key);
        if let Some(_waiter) = removed {
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            {
                self.removed(&_waiter);
                if matches!(_waiter, TimerWaiter::Sleeper { realtime: true, .. }) {
                    note_rt_wakeup(axhal::time::monotonic_time_nanos());
                }
            }
        }
    }

    fn pop_due(&mut self, now: TimeValue) -> Option<TimerWaiter> {
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if let Some(head) = self.direct.first()
            && self.wheel.first_key_value().is_none_or(|(key, _)| head < *key)
        {
            if head.deadline > now {
                return None;
            }
            let waiter = self.direct.remove(self.direct.len - 1);
            self.removed(&waiter);
            return Some(waiter);
        }
        let entry = self.wheel.first_entry()?;
        if entry.key().deadline > now {
            return None;
        }
        let waiter = entry.remove();
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        self.removed(&waiter);
        Some(waiter)
    }
}

percpu_static! {
    TIMER_RUNTIME: TimerRuntime = TimerRuntime::new(),
}

#[allow(dead_code)]
pub(crate) fn check_timer_events() {
    let pending = with_current(|r| {
        r.armed = 0;
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if r.direct.len != 0 { return true; }
        !r.wheel.is_empty()
    });
    if pending {
        let _guard = kernel_guard::NoPreemptIrqSave::new();
        wake_due_timers(&_guard);
    }
    // The GC may have parked with a nonempty queue. Use the next timer
    // interrupt after the cooldown, without adding a new timer per wakeup.
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    if !has_realtime_timer() {
        let until = RT_COOLDOWN_NS.load(Ordering::Relaxed);
        if until != 0 && axhal::time::monotonic_time_nanos() >= until {
            RT_COOLDOWN_NS.store(0, Ordering::Relaxed);
            crate::run_queue::resume_deferred_gc();
        }
    }
}

fn wake_due_timers(guard: &kernel_guard::NoPreemptIrqSave) {
    // Retain the tree's root across interrupts. In particular, an early tick
    // with no due waiter should never allocate a second tree in IRQ context.
    let now = wall_time();
    drain_due(now, guard);
    // Expiration runs with local IRQs masked. A wake callback or a pause
    // of the virtual CPU may have crossed the next deadline. Take at most
    // one more snapshot, so a busy producer cannot keep us here forever.
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    if rt_timer_due() {
        drain_due(wall_time(), guard);
    }
}

fn drain_due(now: TimeValue, _guard: &kernel_guard::NoPreemptIrqSave) {
    loop {
        // SAFETY: the caller holds the local CPU guard throughout this
        // drain. End the exclusive borrow before any potentially reentrant
        // callback. Never hold a reference across a wakeup.
        let waiter = unsafe { TIMER_RUNTIME.current_ref_mut_raw().pop_due(now) };
        let Some(waiter) = waiter else { break };
        // Enqueueing a task can itself rearm the scheduler tick. Release the
        // mutable runtime borrow before invoking either kind of wakeup.
        match waiter {
            TimerWaiter::Future(waker) => waker.wake(),
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            TimerWaiter::Sleeper { task, realtime } => {
                if realtime {
                    note_rt_wakeup(TimerRuntime::monotonic_ns(now));
                }
                // TimerWaiter::Sleeper only exists on UP. Reuse this batch's
                // IRQ guard, retaining the normal state and priority checks.
                let mut rq = crate::select_run_queue::<kernel_guard::NoOp>(&task);
                rq.unblock_task(task, false);
            }
        }
    }
}

fn with_current<R>(f: impl FnOnce(&mut TimerRuntime) -> R) -> R {
    // FIXME: optimize `percpu` crate! should disable irq and provide more apis
    let _g = kernel_guard::NoPreemptIrqSave::new();
    f(unsafe { TIMER_RUNTIME.current_ref_mut_raw() })
}

/// Returns the earliest deadline registered on the current CPU, if any.
///
/// The value uses the same time base as [`wall_time()`], i.e. it may include the
/// epoch offset and must be rebased to monotonic time before it is handed to
/// the hardware timer.
pub fn next_deadline() -> Option<TimeValue> {
    with_current(|r| r.first_key().map(|k| k.deadline))
}

/// Programs the hardware timer at `mono_ns`, overriding any earlier deadline.
///
/// Used by the periodic tick handler; sleep deadlines go through the
/// "earliest wins" path in [`TimerRuntime::add`] instead.
#[cfg(feature = "irq")]
pub fn set_armed_timer(mono_ns: u64) {
    with_current(|r| {
        r.armed = mono_ns;
        axhal::time::set_oneshot_timer(mono_ns);
    });
}

#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn request_tick(deadline: u64) {
    with_current(|r| r.arm_earliest(deadline));
}

#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
const DEFAULT_POLL_NS: u64 = 200_000;

/// Only widen the idle poll window for an explicit low-latency request.
/// The hardware timer remains armed even when a peer is running in FIFO.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn poll_idle_realtime() -> bool {
    use kernel_guard::{NoOp, NoPreemptIrqSave};

    if !has_realtime_timer() {
        return false;
    }
    let (deadline, seq) = {
        let _guard = NoPreemptIrqSave::new();
        if crate::current_run_queue::<NoOp>().has_ready_tasks() {
            return true;
        }
        let deadline = POLL_DEADLINE_NS.load(Ordering::Relaxed);
        if deadline == u64::MAX {
            return false;
        }
        let window = if cpu_latency_us() <= 500 { 10_000_000 } else { DEFAULT_POLL_NS };
        let now = axhal::time::monotonic_time_nanos();
        if deadline.saturating_sub(now) > window {
            // Keep ordinary sleeps interrupt-driven until the polling tail.
            with_current(|r| r.arm_earliest((deadline - window).max(now + 10_000)));
            return false;
        }
        (deadline, crate::run_queue::wake_seq())
    };

    // IRQs stay enabled. Do not borrow the run queue (or toggle interrupt
    // state) on every iteration. A changed sequence invalidates the snapshot.
    while axhal::time::monotonic_time_nanos() < deadline {
        if crate::run_queue::wake_seq() != seq {
            return true;
        }
        // On one CPU only the clock or an interrupt can end this wait.
    }
    poll_due_timers();
    true
}

/// Returns true while any direct real-time sleep is registered.
#[cfg(all(feature = "irq", not(feature = "smp")))]
pub fn has_realtime_timer() -> bool {
    POLL_DEADLINE_NS.load(Ordering::Relaxed) != u64::MAX
}

/// Direct sleeps on other scheduler configurations use the ordinary timer path.
#[cfg(not(all(feature = "irq", not(feature = "smp"))))]
#[inline]
pub fn has_realtime_timer() -> bool {
    false
}

/// Cheap hint for contexts that must leave IRQ exclusion before rescheduling.
#[inline(always)]
pub fn rt_timer_due() -> bool {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    {
        let deadline = POLL_DEADLINE_NS.load(Ordering::Relaxed);
        deadline != u64::MAX && axhal::time::monotonic_time_nanos() >= deadline
    }
    #[cfg(not(all(feature = "irq", not(feature = "smp"))))]
    false
}

// Do not start another ordinary syscall or user turn within the last
// short handoff budget of a low-latency real-time wakeup. This hint
// never expires a timer early. All other builds retain the usual checks.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
const HANDOFF_NS: u64 = 55_000;

/// True when an ordinary user task should leave the resident fast path.
#[inline(always)]
pub fn rt_return_urgent(task: &crate::TaskInner) -> bool {
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    {
        let target = POLL_DEADLINE_NS.load(Ordering::Relaxed);
        if target == u64::MAX { return false; }
        let now = axhal::time::monotonic_time_nanos();
        return now >= target || (target - now <= HANDOFF_NS && !task.is_realtime()
            && cpu_latency_us() <= 500);
    }
    #[allow(unreachable_code)]
    { let _ = task; rt_timer_due() }
}

/// Check the next low-latency alarm outside any IRQ or scheduler guard.
/// Wait only for this one deadline and stop on any wake or reschedule.
#[inline]
pub fn poll_rt_handoff(task: &crate::TaskInner) {
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    if has_realtime_timer() && !task.is_realtime() && cpu_latency_us() <= 500
        && axhal::asm::irqs_enabled()
    {
        let deadline = POLL_DEADLINE_NS.load(Ordering::Relaxed);
        let now = axhal::time::monotonic_time_nanos();
        if deadline > now && deadline - now <= HANDOFF_NS {
            let seq = crate::run_queue::wake_seq();
            while axhal::time::monotonic_time_nanos() < deadline {
                if crate::run_queue::wake_seq() != seq || task.is_interrupted_seqcst()
                    || POLL_DEADLINE_NS.load(Ordering::Relaxed) != deadline
                {
                    break;
                }
                #[cfg(feature = "preempt")]
                if task.is_need_resched() || !task.can_preempt(0) { break; }
            }
        }
    }
    let _ = task;
    poll_due_timers();
}

/// Catch a late timer interrupt at a scheduling boundary. Do not reset
/// the armed deadline or charge another tick: the IRQ is still due.
#[inline]
pub fn poll_due_timers() {
    if rt_timer_due() {
        poll_expired();
    }
}

#[cold]
fn poll_expired() {
    let guard = kernel_guard::NoPreemptIrqSave::new();
    wake_due_timers(&guard);
    // A hardware IRQ for a timer just consumed by polling may already be
    // pending. Select a higher-priority waiter before restoring IRQs, but
    // never cross a caller's nested preemption guard or cancel the alarm.
    #[cfg(all(feature = "irq", feature = "preempt", not(feature = "smp")))]
    {
        let curr = crate::current();
        if curr.is_need_resched() && curr.can_preempt(1) {
            crate::current_run_queue::<kernel_guard::NoOp>().preempt_resched();
            drop(guard);
            crate::run_queue::reap_exited_tasks();
        }
    }
}

/// Yield to a newly runnable real-time task at a preemptible boundary.
#[inline(always)]
pub fn poll_rt_preempt() {
    if rt_timer_due() {
        poll_expired();
        crate::check_preempt_pending();
    }
}

/// Future returned by `sleep` and `sleep_until`.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct TimerFuture(TimerKey);

impl Future for TimerFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        with_current(|r| r.poll(&self.0, cx))
    }
}

impl Drop for TimerFuture {
    fn drop(&mut self) {
        with_current(|r| r.cancel(&self.0));
    }
}

/// Waits until `duration` has elapsed.
pub async fn sleep(duration: Duration) {
    sleep_until(wall_time() + duration).await
}

/// Waits until `deadline` is reached.
pub async fn sleep_until(deadline: TimeValue) {
    let key = with_current(|r| r.add(deadline, TimerWaiter::Future(Waker::noop().clone())));
    if let Some(key) = key {
        TimerFuture(key).await;
    }
}

// Keep the running context only when the scheduler would select idle.
// The polling tail runs with interrupts enabled.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
fn try_short_sleep(task: &crate::TaskInner, deadline: TimeValue) -> bool {
    if cpu_latency_us() > 500 || !axhal::asm::irqs_enabled() {
        return false;
    }
    let target = TimerRuntime::monotonic_ns(deadline);
    if target.saturating_sub(axhal::time::monotonic_time_nanos()) > 5_000_000 {
        return false;
    }
    // Snapshot all eligibility checks together. Earlier or equal sleepers
    // retain their place in the tree and their hardware fallback.
    let seq = {
        let _guard = kernel_guard::NoPreemptIrqSave::new();
        if crate::current_run_queue::<kernel_guard::NoOp>().has_ready_tasks()
            || next_deadline().is_some_and(|other| other <= deadline)
        {
            return false;
        }
        crate::run_queue::wake_seq()
    };
    loop {
        if crate::run_queue::wake_seq() != seq || task.is_interrupted_seqcst() {
            return false;
        }
        #[cfg(feature = "preempt")]
        if task.is_need_resched() {
            return false;
        }
        let now = axhal::time::monotonic_time_nanos();
        if now >= target {
            if wall_time() < deadline {
                return false;
            }
            note_rt_wakeup(now);
            return true;
        }
        // On one CPU only the clock or an interrupt can end this wait.
    }
}

/// Sleep until an absolute wall-clock deadline or a pending signal.
///
/// On one CPU the queue guard serializes timer enrollment, blocking and
/// cancellation. The timer owns a task reference until it wakes or is
/// removed. The policy snapshot is only used to maintain the polling hint.
pub fn sleep_interruptible_until(deadline: TimeValue) -> Result<(), super::Interrupted> {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    {
        let task = crate::current();
        let realtime = task.is_realtime();
        #[cfg(all(feature = "sched-rr", not(feature = "sched-cfs")))]
        if realtime && try_short_sleep(&task, deadline) {
            return Ok(());
        }
        let mut rq = crate::current_run_queue::<kernel_guard::NoPreemptIrqSave>();
        if task.take_interrupt() {
            return Err(super::Interrupted);
        }
        let waiter = TimerWaiter::Sleeper { task: task.clone(), realtime };
        let Some(key) = with_current(|r| r.add(deadline, waiter)) else {
            return Ok(());
        };
        // The check in add() precedes tree insertion and programming the
        // device. If the deadline passed there, do not park and switch
        // away just to be put straight back on the run queue. The guard
        // still serializes this cancellation with IRQ delivery.
        if realtime && wall_time() >= deadline {
            with_current(|r| r.cancel(&key));
            return Ok(());
        }
        loop {
            rq.block_local();
            if task.take_interrupt() {
                with_current(|r| r.cancel(&key));
                return Err(super::Interrupted);
            }
            // Only expiration removes this key. Ignore unrelated wakeups.
            if !with_current(|r| {
                // All direct keys precede or equal their own deadline.
                // A wake after the queue has advanced past this key needs
                // no search. Timer keys also order equal-deadline sleepers.
                r.first_key().is_some_and(|first| first <= key)
                    && (r.direct.find(&key).is_some() || r.wheel.contains_key(&key))
            }) {
                return Ok(());
            }
        }
    }
    #[cfg(not(all(feature = "irq", not(feature = "smp"))))]
    super::block_on(super::interruptible(sleep_until(deadline)))
}

/// Error returned by [`timeout`] and [`timeout_at`].
#[derive(Debug, PartialEq, Eq)]
pub struct Elapsed(());

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "deadline elapsed")
    }
}

impl core::error::Error for Elapsed {}

impl From<Elapsed> for AxError {
    fn from(_: Elapsed) -> Self {
        AxError::TimedOut
    }
}

/// Requires a `Future` to complete before the specified duration has elapsed.
pub async fn timeout<F: IntoFuture>(
    duration: Option<Duration>,
    f: F,
) -> Result<F::Output, Elapsed> {
    timeout_at(
        duration.and_then(|x| x.checked_add(axhal::time::wall_time())),
        f,
    )
    .await
}

/// Requires a `Future` to complete before the specified deadline.
pub async fn timeout_at<F: IntoFuture>(
    deadline: Option<TimeValue>,
    f: F,
) -> Result<F::Output, Elapsed> {
    if let Some(deadline) = deadline {
        select_biased! {
            res = f.into_future().fuse() => Ok(res),
            _ = sleep_until(deadline).fuse() => Err(Elapsed(())),
        }
    } else {
        Ok(f.await)
    }
}
