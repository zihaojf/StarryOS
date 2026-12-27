//! Time management module.

use alloc::{borrow::ToOwned, collections::binary_heap::BinaryHeap};
use core::{mem, task::Waker, time::Duration};

use axhal::time::{NANOS_PER_SEC, TimeValue, monotonic_time_nanos, wall_time};
use axtask::{
    TaskInner, WeakAxTaskRef,
    future::{TimerFuture, arm_timer, block_on, timeout_at},
};
use event_listener::{Event, listener};
use lazy_static::lazy_static;
use kspin::SpinNoIrq;
use starry_signal::Signo;
use strum::FromRepr;

use crate::task::{AsThread, poll_timer};

fn time_value_from_nanos(nanos: usize) -> TimeValue {
    let secs = nanos as u64 / NANOS_PER_SEC;
    let nsecs = nanos as u64 - secs * NANOS_PER_SEC;
    TimeValue::new(secs, nsecs as u32)
}

struct Entry {
    deadline: Duration,
    task: WeakAxTaskRef,
    // Keep the IRQ deadline registered until this alarm leaves the heap.
    _irq: Option<TimerFuture>,
}
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        other.deadline.cmp(&self.deadline)
    }
}

lazy_static! {
    // A periodic real timer can be rearmed by the timer interrupt itself.
    static ref ALARM_LIST: SpinNoIrq<BinaryHeap<Entry>> = SpinNoIrq::new(BinaryHeap::new());
    static ref EVENT_NEW_TIMER: Event = Event::new();
}

/// The type of interval timer.
#[repr(i32)]
#[allow(non_camel_case_types)]
#[derive(Eq, PartialEq, Debug, Clone, Copy, FromRepr)]
pub enum ITimerType {
    /// 统计系统实际运行时间
    Real    = 0,
    /// 统计用户态运行时间
    Virtual = 1,
    /// 统计进程的所有用户态/内核态运行时间
    Prof    = 2,
}

impl ITimerType {
    /// Returns the signal number associated with this timer type.
    pub fn signo(&self) -> Signo {
        match self {
            ITimerType::Real => Signo::SIGALRM,
            ITimerType::Virtual => Signo::SIGVTALRM,
            ITimerType::Prof => Signo::SIGPROF,
        }
    }
}

#[derive(Default)]
struct ITimer {
    interval_ns: usize,
    remained_ns: usize,
}

impl ITimer {
    fn update(&mut self, delta: usize) -> bool {
        if self.remained_ns == 0 {
            return false;
        }
        if self.remained_ns > delta {
            self.remained_ns -= delta;
            false
        } else {
            // Coalesce missed periods while preserving the original phase.
            self.remained_ns = if self.interval_ns == 0 {
                0
            } else {
                self.interval_ns - (delta - self.remained_ns) % self.interval_ns
            };
            true
        }
    }
}

/// CPU timers advance at execution boundaries and must not wake a sleeping task.
pub(crate) fn arm_real_timer(task: &TaskInner, remaining: usize, initial: bool) {
    if remaining == 0 {
        return;
    }
    let deadline = wall_time() + Duration::from_nanos(remaining as u64);
    let mut guard = ALARM_LIST.lock();
    let should_wake = guard.peek().is_none_or(|it| it.deadline > deadline);
    // On registration the alarm worker may not run before the next tick.
    // Request a first interrupt here so a CPU-bound owner is checked on
    // time. Periodic reloads can run inside the IRQ: leave them to the
    // existing alarm queue instead of allocating a timer wheel node there.
    // Only poll_timer decides whether to deliver a signal.
    guard.push(Entry {
        deadline,
        task: task.weak_ref(),
        _irq: if initial { arm_timer(deadline, Waker::noop()) } else { None },
    });
    drop(guard);
    if should_wake {
        EVENT_NEW_TIMER.notify(1);
    }
}

/// Represents the state of the timer.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerState {
    /// Sleeping. Only the real-time interval timer advances.
    None = 0,
    /// The timer is running in user space.
    User = 1,
    /// The timer is running in kernel space.
    Kernel = 2,
}

impl TimerState {
    #[inline(always)]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::User,
            2 => Self::Kernel,
            _ => Self::None,
        }
    }
}

// TODO(mivik): preempting does not change the timer state currently
/// A manager for time-related operations.
// Reading the armed flag should not require touching the interval timer array.
#[repr(C)]
pub struct TimeManager {
    utime_ns: usize,
    stime_ns: usize,
    last_wall_ns: usize,

    itimers: [ITimer; 3],
}

impl Default for TimeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeManager {
    pub(crate) fn new() -> Self {
        Self {
            utime_ns: 0,
            stime_ns: 0,
            last_wall_ns: monotonic_time_nanos() as usize,
            itimers: Default::default(),
        }
    }

    #[inline(always)]
    pub(crate) fn reset_fast(&mut self) {
        self.utime_ns = 0;
        self.stime_ns = 0;
    }

    /// Returns the current user time and system time as a tuple of `TimeValue`.
    pub fn output(&self) -> (TimeValue, TimeValue) {
        let utime = time_value_from_nanos(self.utime_ns);
        let stime = time_value_from_nanos(self.stime_ns);
        (utime, stime)
    }

    /// Account time and return the mask of expired timers. Delivery may
    /// preempt the caller, so it must take place after releasing the borrow.
    pub(crate) fn poll_with_state(&mut self, state: TimerState, timers_armed: bool) -> u8 {
        let now_ns = monotonic_time_nanos() as usize;
        let delta = now_ns.saturating_sub(self.last_wall_ns);
        match state {
            TimerState::User => self.utime_ns += delta,
            TimerState::Kernel => self.stime_ns += delta,
            TimerState::None => {}
        }
        self.last_wall_ns = now_ns;
        if timers_armed {
            self.poll_itimers(state, delta)
        } else {
            0
        }
    }

    #[inline(never)]
    fn poll_itimers(&mut self, state: TimerState, delta: usize) -> u8 {
        let mut fired = 0;
        let mut update = |ty: ITimerType| {
            if self.itimers[ty as usize].update(delta) {
                fired |= 1 << ty as u8;
            }
        };
        if matches!(state, TimerState::User) {
            update(ITimerType::Virtual);
        }
        if !matches!(state, TimerState::None) {
            update(ITimerType::Prof);
        }
        update(ITimerType::Real);
        fired
    }

    pub(crate) fn real_remaining(&self) -> usize {
        self.itimers[ITimerType::Real as usize].remained_ns
    }

    /// Sets the interval timer of the specified type with the given interval
    /// and remaining time. Returns `(old_interval, old_remained)` and whether
    /// any interval timer is now armed.
    pub fn set_itimer(
        &mut self,
        ty: ITimerType,
        interval_ns: usize,
        remained_ns: usize,
    ) -> ((TimeValue, TimeValue), bool) {
        let old = mem::replace(
            &mut self.itimers[ty as usize],
            ITimer { interval_ns, remained_ns },
        );
        let armed = self.any_armed();
        (
            (
                time_value_from_nanos(old.interval_ns),
                time_value_from_nanos(old.remained_ns),
            ),
            armed,
        )
    }

    /// Gets the current interval and remaining time.
    pub fn get_itimer(&self, ty: ITimerType) -> (TimeValue, TimeValue) {
        let itimer = &self.itimers[ty as usize];
        (
            time_value_from_nanos(itimer.interval_ns),
            time_value_from_nanos(itimer.remained_ns),
        )
    }

    pub(crate) fn any_armed(&self) -> bool {
        self.itimers.iter().any(|timer| timer.remained_ns != 0)
    }

    pub(crate) fn any_cpu_armed(&self) -> bool {
        self.itimers[ITimerType::Virtual as usize].remained_ns != 0
            || self.itimers[ITimerType::Prof as usize].remained_ns != 0
    }

    pub(crate) fn real_armed(&self) -> bool {
        self.itimers[ITimerType::Real as usize].remained_ns != 0
    }
}

async fn alarm_task() {
    loop {
        let mut guard = ALARM_LIST.lock();
        let Some(entry) = guard.peek() else {
            drop(guard);
            listener!(EVENT_NEW_TIMER => listener);

            if !ALARM_LIST.lock().is_empty() {
                continue;
            }
            listener.await;

            continue;
        };

        let now = wall_time();
        if entry.deadline <= now {
            let entry = guard.pop().unwrap();
            drop(guard);
            if let Some(task) = entry.task.upgrade() {
                poll_timer(&task);
            }
        } else {
            let deadline = entry.deadline;
            drop(guard);
            listener!(EVENT_NEW_TIMER => listener);
            if ALARM_LIST
                .lock()
                .peek()
                .is_none_or(|it| it.deadline != deadline)
            {
                continue;
            }
            let _ = timeout_at(Some(deadline), listener).await;
        }
    }
}

/// Spawns the alarm task.
pub fn spawn_alarm_task() {
    info!("Initialize alarm...");
    axtask::register_timer_irq_callback(|_| {
        // Context switches and explicit CPU-time queries still charge the
        // whole interval. Only armed timers need a deadline check on ticks.
        let task = axtask::current();
        if let Some(thr) = task.try_as_thread()
            && (thr.timers_armed.load(core::sync::atomic::Ordering::Relaxed)
                || thr.real_timer_armed.load(core::sync::atomic::Ordering::Relaxed))
        {
            poll_timer(&task);
        }
    });
    axtask::spawn_raw(
        || block_on(alarm_task()),
        "alarm_task".to_owned(),
        axconfig::TASK_STACK_SIZE,
    );
}
