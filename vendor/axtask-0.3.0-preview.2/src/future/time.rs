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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TimerKey {
    deadline: TimeValue,
    key: u64,
}

enum TimerWaiter {
    Future(Waker),
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    Realtime(crate::AxTaskRef),
}

struct TimerRuntime {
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
        if matches!(waiter, TimerWaiter::Realtime(_)) {
            self.rt_waiters += 1;
        }
        self.wheel.insert(key, waiter);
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
            Self::monotonic_ns(self.wheel.first_key_value().unwrap().0.deadline)
        };
        POLL_DEADLINE_NS.store(next, Ordering::Relaxed);
    }

    #[cfg(all(feature = "irq", not(feature = "smp")))]
    fn removed(&mut self, waiter: &TimerWaiter) {
        if self.rt_waiters != 0 {
            if matches!(waiter, TimerWaiter::Realtime(_)) {
                self.rt_waiters -= 1;
            }
            self.publish_deadline();
        }
    }

    fn cancel(&mut self, key: &TimerKey) {
        if let Some(_waiter) = self.wheel.remove(key) {
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            self.removed(&_waiter);
        }
    }

    fn pop_due(&mut self, now: TimeValue) -> Option<TimerWaiter> {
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
        !r.wheel.is_empty()
    });
    if pending {
        wake_due_timers();
    }
}

fn wake_due_timers() {
    // Retain the tree's root across interrupts. In particular, an early tick
    // with no due waiter should never allocate a second tree in IRQ context.
    let now = wall_time();
    while let Some(waiter) = with_current(|r| r.pop_due(now)) {
        // Enqueueing a task can itself rearm the scheduler tick. Release the
        // mutable runtime borrow before invoking either kind of wakeup.
        match waiter {
            TimerWaiter::Future(waker) => waker.wake(),
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            TimerWaiter::Realtime(task) => crate::unblock_owned_task(task),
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
    with_current(|r| r.wheel.keys().next().map(|k| k.deadline))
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
const POLL_WINDOW: Duration = Duration::from_micros(200);

/// When the CPU is otherwise idle, let a one-shot interrupt cover the
/// host's wake-up delay before a real-time deadline. Only the final bounded
/// interval is polled, with interrupts enabled and runnable work preferred.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn poll_idle_realtime() -> bool {
    use kernel_guard::NoPreemptIrqSave;

    if !has_realtime_timer() {
        return false;
    }
    let Some(poll_until) = with_current(|r| {
        if r.rt_waiters == 0 {
            return None;
        }
        let key = r.wheel.first_key_value()?.0;
        // Bound this idle interval in monotonic time even if the wall
        // clock changes. Expiration still checks the actual wall deadline.
        let now = axhal::time::monotonic_time_nanos();
        let deadline = TimerRuntime::monotonic_ns(key.deadline);
        if deadline.saturating_sub(now) > POLL_WINDOW.as_nanos() as u64 {
            // Only advance the idle interrupt. The queued deadline is unchanged.
            r.arm_wall_deadline(key.deadline - POLL_WINDOW);
            return None;
        }
        Some(deadline)
    }) else {
        return false;
    };

    while axhal::time::monotonic_time_nanos() < poll_until {
        if crate::current_run_queue::<NoPreemptIrqSave>().has_ready_tasks() {
            return true;
        }
        for _ in 0..8 {
            core::hint::spin_loop();
        }
    }

    // An IRQ or signal may already have removed our timer. Drain the live
    // queue in deadline order, including peers at the same deadline. Leave
    // the hardware IRQ armed so the scheduler still accounts for its tick.
    let _guard = NoPreemptIrqSave::new();
    wake_due_timers();
    true
}

/// Returns true while any direct real-time sleep is registered.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn has_realtime_timer() -> bool {
    POLL_DEADLINE_NS.load(Ordering::Relaxed) != u64::MAX
}

/// Catch a late timer interrupt at a scheduling boundary. Do not reset
/// `armed` or charge another scheduler tick: the hardware IRQ is still due.
#[inline]
pub fn poll_due_timers() {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    {
        let deadline = POLL_DEADLINE_NS.load(Ordering::Relaxed);
        if deadline != u64::MAX && axhal::time::monotonic_time_nanos() >= deadline {
            // pop_due revalidates against wall time and the current tree.
            let _guard = kernel_guard::NoPreemptIrqSave::new();
            wake_due_timers();
        }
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

// An explicitly requested low wake-up latency can justify keeping an otherwise
// idle CPU active. Always leave IRQs enabled between scheduling checks.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
fn try_short_sleep(task: &crate::TaskInner, deadline: TimeValue) -> bool {
    // Several sleepers must be woken from the same ordered queue. Only
    // bypass parking if idle would poll the entire remaining interval.
    if cpu_latency_us() > 500 || has_realtime_timer() {
        return false;
    }
    let target = TimerRuntime::monotonic_ns(deadline);
    let now = axhal::time::monotonic_time_nanos();
    if target.saturating_sub(now) > POLL_WINDOW.as_nanos() as u64 || !axhal::asm::irqs_enabled() {
        return false;
    }
    loop {
        if task.is_interrupted_seqcst()
            || crate::current_run_queue::<kernel_guard::NoPreemptIrqSave>().has_ready_tasks()
            || next_deadline().is_some_and(|other| other <= deadline)
            || cpu_latency_us() > 500
            || has_realtime_timer()
        {
            return false;
        }
        #[cfg(feature = "preempt")]
        if task.is_need_resched() {
            return false;
        }
        for _ in 0..16 {
            if axhal::time::monotonic_time_nanos() >= target {
                return wall_time() >= deadline;
            }
            core::hint::spin_loop();
        }
    }
}

/// Sleep until an absolute wall-clock deadline or a pending signal.
///
/// A single-CPU real-time task can park directly on its timer. The IRQ guard
/// serializes registration, the blocked state transition and cancellation,
/// so no separately allocated future waker is needed for this wait.
pub fn sleep_interruptible_until(deadline: TimeValue) -> Result<(), super::Interrupted> {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    {
        let task = crate::current();
        if task.is_realtime() {
            #[cfg(all(feature = "sched-rr", not(feature = "sched-cfs")))]
            if try_short_sleep(&task, deadline) {
                return Ok(());
            }
            let mut rq = crate::current_run_queue::<kernel_guard::NoPreemptIrqSave>();
            if task.take_interrupt() {
                return Err(super::Interrupted);
            }
            let Some(key) = with_current(|r| r.add(deadline, TimerWaiter::Realtime(task.clone())))
            else {
                return Ok(());
            };
            loop {
                rq.block_local();
                if task.take_interrupt() {
                    with_current(|r| r.cancel(&key));
                    return Err(super::Interrupted);
                }
                // Only expiration removes this key. Ignore unrelated wakeups.
                if !with_current(|r| r.wheel.contains_key(&key)) {
                    return Ok(());
                }
            }
        }
    }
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
