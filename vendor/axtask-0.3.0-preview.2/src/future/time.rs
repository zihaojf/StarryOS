use alloc::collections::BTreeMap;
use core::{
    fmt,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use axerrno::AxError;
use axhal::time::{TimeValue, wall_time};
use futures_util::{FutureExt, select_biased};

#[cfg(all(feature = "irq", not(feature = "smp")))]
use core::sync::atomic::{AtomicU64, Ordering};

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

#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
const IDLE_LEAD_NS: u64 = 200_000;

struct TimerRuntime {
    // Per-waiter lead. Never reuse the previous head's larger margin.
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    idle_head: Option<(u64, u64)>,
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
            #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
            idle_head: None,
            key: 0,
            wheel: BTreeMap::new(),
            #[cfg(all(feature = "irq", not(feature = "smp")))]
            rt_waiters: 0,
            armed: 0,
        }
    }

    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    fn idle_lead(&self, key: &TimerKey) -> u64 {
        match self.idle_head {
            Some((head, lead)) if head == key.key => lead,
            _ => IDLE_LEAD_NS,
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

    fn add(
        &mut self,
        deadline: TimeValue,
        waiter: TimerWaiter,
        _will_idle: bool,
    ) -> Option<TimerKey> {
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
        #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
        if _will_idle && self.wheel.first_key_value().is_some_and(|(first, _)| *first == key) {
            // No other runnable task. Select the idle comparator now rather
            // than programming the actual deadline and then replacing it
            // on the next context switch. Never change the queued deadline.
            let now = axhal::time::monotonic_time_nanos();
            let target = Self::monotonic_ns(deadline);
            let gap = target.saturating_sub(now);
            // Reserve at most a tenth of an otherwise idle interval for
            // extra wakeup slack, up to 100 us. Never expand a short
            // gap or pay this premium repeatedly for competing sleepers.
            let lead = if self.rt_waiters == 1 && gap >= 2 * IDLE_LEAD_NS {
                IDLE_LEAD_NS + (gap / 10).min(100_000)
            } else {
                IDLE_LEAD_NS
            };
            self.idle_head = Some((key.key, lead));
            let alarm = if gap > lead {
                target - lead
            } else {
                target
            };
            self.arm_earliest(alarm.max(now.saturating_add(10_000)));
            return Some(key);
        }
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

/// When the CPU is otherwise idle, let a one-shot interrupt cover the
/// host's wake-up delay before a real-time deadline. Only the final bounded
/// interval is polled, with interrupts enabled and runnable work preferred.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn poll_idle_realtime() -> bool {
    use kernel_guard::NoPreemptIrqSave;

    let Some(poll_until) = with_current(|r| {
        let (&key, TimerWaiter::Realtime(task)) = r.wheel.first_key_value()? else {
            return None;
        };
        if !task.is_realtime() {
            return None;
        }
        // Bound this idle interval in monotonic time even if the wall
        // clock changes. Expiration still checks the actual wall deadline.
        let now = axhal::time::monotonic_time_nanos();
        let deadline = (key.deadline.as_nanos() as u64)
            .saturating_sub(axhal::time::epochoffset_nanos());
        let lead = r.idle_lead(&key);
        if deadline.saturating_sub(now) > lead {
            // Only advance the idle interrupt. The queued deadline is unchanged.
            r.arm_wall_deadline(key.deadline - Duration::from_nanos(lead));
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

/// Returns true if a real-time task is currently waiting on a timer.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn has_realtime_timer() -> bool {
    with_current(|r| {
        matches!(
            r.wheel.first_key_value(),
            Some((_, TimerWaiter::Realtime(task))) if task.is_realtime()
        )
    })
}

// Keep the clock read and the timer tree off the common return path.
// Interrupts remain the primary wakeup. This also catches a timer whose
// interrupt has been delayed while the CPU is busy running other tasks.
#[cfg(all(feature = "irq", not(feature = "smp")))]
#[inline(always)]
pub(crate) fn check_rt_expiry() {
    let deadline = POLL_DEADLINE_NS.load(Ordering::Relaxed);
    if deadline != u64::MAX {
        check_deadline_slow(deadline);
    }
}

#[cfg(all(feature = "irq", not(feature = "smp")))]
#[cold]
#[inline(never)]
fn check_deadline_slow(deadline: u64) {
    if axhal::time::monotonic_time_nanos() >= deadline {
        // IRQs or cancellation may already have removed this waiter.
        // Revalidate in deadline order. Do not consume the pending tick.
        let _guard = kernel_guard::NoPreemptIrqSave::new();
        wake_due_timers();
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
    let key = with_current(|r| r.add(deadline, TimerWaiter::Future(Waker::noop().clone()), false));
    if let Some(key) = key {
        TimerFuture(key).await;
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
            let mut rq = crate::current_run_queue::<kernel_guard::NoPreemptIrqSave>();
            if task.take_interrupt() {
                return Err(super::Interrupted);
            }
            #[cfg(all(feature = "sched-rr", not(feature = "sched-cfs")))]
            let idle = !rq.has_ready_tasks();
            #[cfg(not(all(feature = "sched-rr", not(feature = "sched-cfs"))))]
            let idle = false;
            let Some(key) = with_current(|r| {
                r.add(deadline, TimerWaiter::Realtime(task.clone()), idle)
            }) else {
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
