#[cfg(feature = "smp")]
use alloc::sync::Weak;
use alloc::{collections::VecDeque, sync::Arc};
use core::{
    future::poll_fn,
    mem::MaybeUninit,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll},
};

use axhal::percpu::this_cpu_id;
use axsched::BaseScheduler;
use futures_util::task::AtomicWaker;
use kernel_guard::BaseGuard;
use kspin::{SpinNoIrqGuard, SpinRaw};
use lazyinit::LazyInit;

use crate::{
    AxCpuMask, AxTaskRef, Scheduler, TaskInner,
    future::block_on,
    task::{CurrentTask, TaskState},
};

macro_rules! percpu_static {
    ($(
        $(#[$comment:meta])*
        $name:ident: $ty:ty = $init:expr
    ),* $(,)?) => {
        $(
            $(#[$comment])*
            #[percpu::def_percpu]
            static $name: $ty = $init;
        )*
    };
}

percpu_static! {
    RUN_QUEUE: LazyInit<AxRunQueue> = LazyInit::new(),
    EXITED_TASKS: VecDeque<AxTaskRef> = VecDeque::new(),
    /// Transfer the last stack owner to the next safe post-switch reaper.
    #[cfg(not(feature = "smp"))]
    EXITED_LOCAL: Option<AxTaskRef> = None,
    WAIT_FOR_EXIT: AtomicWaker = AtomicWaker::new(),
    IDLE_TASK: LazyInit<AxTaskRef> = LazyInit::new(),
    /// Stores the weak reference to the previous task that is running on this CPU.
    #[cfg(feature = "smp")]
    PREV_TASK: Weak<crate::AxTask> = Weak::new(),
}

static EXITED_PENDING: AtomicUsize = AtomicUsize::new(0);

const GC_WAKE_THRESHOLD: usize = 16;
const REAP_BATCH: usize = 2;

#[inline]
fn defer_gc(pending: usize) -> bool {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    if pending < 512 && crate::future::is_rt_busy() {
        return true;
    }
    let _ = pending;
    false
}

#[cfg(all(feature = "irq", not(feature = "smp")))]
pub(crate) fn resume_deferred_gc() {
    if EXITED_PENDING.load(Ordering::Relaxed) != 0 {
        // SAFETY: called from the timer IRQ on the only CPU.
        unsafe { WAIT_FOR_EXIT.current_ref_raw() }.wake();
    }
}

///
/// This static variable holds references to the run queues for each CPU in the system.
///
/// # Safety
///
/// Access to this variable is marked as `unsafe` because it contains `MaybeUninit` references,
/// which require careful handling to avoid undefined behavior. The array should be fully
/// initialized before being accessed to ensure safe usage.
static mut RUN_QUEUES: [MaybeUninit<&'static mut AxRunQueue>; axconfig::plat::MAX_CPU_NUM] =
    [ARRAY_REPEAT_VALUE; axconfig::plat::MAX_CPU_NUM];
#[allow(clippy::declare_interior_mutable_const)] // It's ok because it's used only for initialization `RUN_QUEUES`.
const ARRAY_REPEAT_VALUE: MaybeUninit<&'static mut AxRunQueue> = MaybeUninit::uninit();

/// Returns a reference to the current run queue in [`CurrentRunQueueRef`].
///
/// ## Safety
///
/// This function returns a static reference to the current run queue, which
/// is inherently unsafe. It assumes that the `RUN_QUEUE` has been properly
/// initialized and is not accessed concurrently in a way that could cause
/// data races or undefined behavior.
///
/// ## Returns
///
/// * [`CurrentRunQueueRef`] - a static reference to the current [`AxRunQueue`].
#[inline(always)]
pub(crate) fn current_run_queue<G: BaseGuard>() -> CurrentRunQueueRef<'static, G> {
    let irq_state = G::acquire();
    CurrentRunQueueRef {
        inner: unsafe { RUN_QUEUE.current_ref_mut_raw() },
        current_task: crate::current(),
        state: irq_state,
        _phantom: core::marker::PhantomData,
    }
}

/// Selects the run queue index based on a CPU set bitmap and load balancing.
///
/// This function filters the available run queues based on the provided `cpumask` and
/// selects the run queue index for the next task. The selection is based on a round-robin algorithm.
///
/// ## Arguments
///
/// * `cpumask` - A bitmap representing the CPUs that are eligible for task execution.
///
/// ## Returns
///
/// The index (cpu_id) of the selected run queue.
///
/// ## Panics
///
/// This function will panic if `cpu_mask` is empty, indicating that there are no available CPUs for task execution.
#[cfg(feature = "smp")]
// The modulo operation is safe here because `axconfig::plat::MAX_CPU_NUM` is always greater than 1 with "smp" enabled.
#[allow(clippy::modulo_one)]
#[inline]
fn select_run_queue_index(cpumask: AxCpuMask) -> usize {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static RUN_QUEUE_INDEX: AtomicUsize = AtomicUsize::new(0);

    assert!(!cpumask.is_empty(), "No available CPU for task execution");

    // Round-robin selection of the run queue index.
    loop {
        let index = RUN_QUEUE_INDEX.fetch_add(1, Ordering::SeqCst) % axconfig::plat::MAX_CPU_NUM;
        if cpumask.get(index) {
            return index;
        }
    }
}

/// Retrieves a `'static` reference to the run queue corresponding to the given index.
///
/// This function asserts that the provided index is within the range of available CPUs
/// and returns a reference to the corresponding run queue.
///
/// ## Arguments
///
/// * `index` - The index of the run queue to retrieve.
///
/// ## Returns
///
/// A reference to the `AxRunQueue` corresponding to the provided index.
///
/// ## Panics
///
/// This function will panic if the index is out of bounds.
#[cfg(feature = "smp")]
#[inline]
fn get_run_queue(index: usize) -> &'static mut AxRunQueue {
    unsafe { RUN_QUEUES[index].assume_init_mut() }
}

/// Selects the appropriate run queue for the provided task.
///
/// * In a single-core system, this function always returns a reference to the global run queue.
/// * In a multi-core system, this function selects the run queue based on the task's CPU affinity and load balance.
///
/// ## Arguments
///
/// * `task` - A reference to the task for which a run queue is being selected.
///
/// ## Returns
///
/// * [`AxRunQueueRef`] - a static reference to the selected [`AxRunQueue`] (current or remote).
///
/// ## TODO
///
/// 1. Implement better load balancing across CPUs for more efficient task distribution.
/// 2. Use a more generic load balancing algorithm that can be customized or replaced.
#[inline]
pub(crate) fn select_run_queue<G: BaseGuard>(task: &AxTaskRef) -> AxRunQueueRef<'static, G> {
    let irq_state = G::acquire();
    #[cfg(not(feature = "smp"))]
    {
        let _ = task;
        // When SMP is disabled, all tasks are scheduled on the same global run queue.
        AxRunQueueRef {
            inner: unsafe { RUN_QUEUE.current_ref_mut_raw() },
            state: irq_state,
            _phantom: core::marker::PhantomData,
        }
    }
    #[cfg(feature = "smp")]
    {
        // When SMP is enabled, select the run queue based on the task's CPU affinity and load balance.
        let index = select_run_queue_index(task.cpumask());
        AxRunQueueRef {
            inner: get_run_queue(index),
            state: irq_state,
            _phantom: core::marker::PhantomData,
        }
    }
}

/// [`AxRunQueue`] represents a run queue for global system or a specific CPU.
/// Number of real-time priority levels; index 0 is unused (priority 0 means a
/// normal task, which never enters the real-time buckets).
pub(crate) const RT_PRIO_LEVELS: usize = 100;

// Keep the normal scheduler and its RT hint ahead of the priority buckets.
#[repr(C)]
pub(crate) struct AxRunQueue {
    /// The core scheduler of this run queue.
    /// Since irq and preempt are preserved by the kernel guard hold by `AxRunQueueRef`,
    /// we just use a simple raw spin lock here.
    scheduler: SpinRaw<Scheduler>,
    /// The ID of the CPU this run queue is associated with.
    cpu_id: usize,
    /// Avoid acquiring the shared queue on CPUs with no real-time work.
    #[cfg(feature = "smp")]
    rt_occupied: core::sync::atomic::AtomicBool,

    /// Ready real-time tasks, bucketed by priority. A task in a higher bucket is
    /// always picked before the normal scheduler is consulted.
    rt: SpinRaw<RtReadyQueue>,
}

struct RtReadyQueue {
    // Own the next task directly. A single wakeup in IRQ context needs
    // neither a deque allocation nor a priority bitmap scan.
    next: Option<AxTaskRef>,
    buckets: [VecDeque<AxTaskRef>; RT_PRIO_LEVELS],
    // Only tasks behind the head contribute to this bitmap.
    occupied: u128,
}

const _: () = assert!(RT_PRIO_LEVELS <= u128::BITS as usize);

impl RtReadyQueue {
    fn highest(&self) -> Option<usize> {
        self.next.as_ref().map(|t| t.rt_priority() as usize)
    }

    fn push(&mut self, mut task: AxTaskRef, mut front: bool) {
        let Some(next) = self.next.as_mut() else {
            self.next = Some(task);
            return;
        };
        if task.rt_priority() > next.rt_priority()
            || (front && task.rt_priority() == next.rt_priority())
        {
            // The displaced head still precedes all peers of its priority.
            core::mem::swap(&mut task, next);
            front = true;
        }
        let p = (task.rt_priority() as usize).min(RT_PRIO_LEVELS - 1);
        if front {
            self.buckets[p].push_front(task);
        } else {
            self.buckets[p].push_back(task);
        }
        self.occupied |= 1u128 << p;
    }

    fn pop(&mut self) -> Option<AxTaskRef> {
        let task = self.next.take()?;
        if let Some(p) = self.occupied.checked_ilog2() {
            let bucket = &mut self.buckets[p as usize];
            self.next = bucket.pop_front();
            if bucket.is_empty() {
                self.occupied &= !(1u128 << p);
            }
        }
        Some(task)
    }

    fn remove(&mut self, task: &AxTaskRef) -> bool {
        if self.next.as_ref().is_some_and(|t| Arc::ptr_eq(t, task)) {
            self.pop();
            return true;
        }
        let p = (task.rt_priority() as usize).min(RT_PRIO_LEVELS - 1);
        let bucket = &mut self.buckets[p];
        let Some(index) = bucket.iter().position(|t| Arc::ptr_eq(t, task)) else {
            return false;
        };
        bucket.remove(index);
        if bucket.is_empty() {
            self.occupied &= !(1u128 << p);
        }
        true
    }
}

/// A reference to the run queue with specific guard.
///
/// Note:
/// [`AxRunQueueRef`] is used to get a reference to the run queue on current CPU
/// or a remote CPU, which is used to add tasks to the run queue or unblock tasks.
/// If you want to perform scheduling operations on the current run queue,
/// see [`CurrentRunQueueRef`].
pub(crate) struct AxRunQueueRef<'a, G: BaseGuard> {
    inner: &'a mut AxRunQueue,
    state: G::State,
    _phantom: core::marker::PhantomData<G>,
}

impl<G: BaseGuard> Drop for AxRunQueueRef<'_, G> {
    fn drop(&mut self) {
        G::release(self.state);
    }
}

/// A reference to the current run queue with specific guard.
///
/// Note:
/// [`CurrentRunQueueRef`] is used to get a reference to the run queue on current CPU,
/// in which scheduling operations can be performed.
pub(crate) struct CurrentRunQueueRef<'a, G: BaseGuard> {
    inner: &'a mut AxRunQueue,
    current_task: CurrentTask,
    state: G::State,
    _phantom: core::marker::PhantomData<G>,
}

impl<G: BaseGuard> Drop for CurrentRunQueueRef<'_, G> {
    fn drop(&mut self) {
        G::release(self.state);
    }
}

// Accessed on the sole CPU with interrupts masked.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
static DEFERRED_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Re-evaluate the deferred tick once after all IRQ wakeups. Otherwise the
// first enqueue may program a stale tick (an SBI call on RV) only for the
// IRQ tail to replace it immediately. Poll and non-timer wakes still rearm.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
#[inline]
pub(crate) fn begin_tick_update() {
    DEFERRED_TICK.store(0, Ordering::Relaxed);
}

// Only the local, IRQ-excluded scheduler publishes a newly ready peer.
#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
static WAKE_SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

#[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
#[inline]
pub(crate) fn wake_seq() -> u32 {
    WAKE_SEQ.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn peer_ready() {
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    {
        WAKE_SEQ.store(wake_seq().wrapping_add(1), Ordering::Relaxed);
        let deadline = DEFERRED_TICK.load(Ordering::Relaxed);
        if deadline != 0 {
            DEFERRED_TICK.store(0, Ordering::Relaxed);
            crate::future::request_tick(deadline);
        }
    }
}

/// Management operations for run queue, including adding tasks, unblocking tasks, etc.
impl<G: BaseGuard> AxRunQueueRef<'_, G> {
    /// Adds a task to the scheduler.
    ///
    /// This function is used to add a new task to the scheduler.
    pub fn add_task(&mut self, task: AxTaskRef) {
        debug!(
            "task add: {} on run_queue {}",
            task.id_name(),
            self.inner.cpu_id
        );
        assert!(task.is_ready());
        peer_ready();
        let should_preempt = task.should_preempt_current() && self.inner.cpu_id == this_cpu_id();
        if task.is_realtime() {
            self.inner.rt_push(task, false);
        } else {
            self.inner.scheduler.lock().add_task(task);
        }
        if should_preempt {
            #[cfg(feature = "preempt")]
            crate::current().set_preempt_pending(true);
        }
    }

    /// Updates a task's scheduling policy/priority, relocating it between the
    /// normal scheduler and real-time priority buckets if it is currently `Ready`.
    pub fn set_sched_param(
        &mut self,
        task: &AxTaskRef,
        policy: u8,
        prio: u8,
        reset_on_fork: bool,
    ) {
        let was_ready = task.is_ready();
        let removed = if was_ready {
            if task.is_realtime() {
                self.inner.rt_remove(task)
            } else {
                self.inner.scheduler.lock().remove_task(task).is_some()
            }
        } else {
            false
        };

        task.set_sched_param(policy, prio);
        task.set_sched_reset_on_fork(reset_on_fork);

        // Allocate the first peer bucket on policy change, outside timer
        // delivery. Keep VecDeque's ordinary growth/fallback semantics.
        #[cfg(not(feature = "smp"))]
        if task.is_realtime() {
            let p = (task.rt_priority() as usize).min(RT_PRIO_LEVELS - 1);
            let peers = &mut self.inner.rt.get_mut().buckets[p];
            if peers.capacity() == 0 {
                let _ = peers.try_reserve(8);
            }
        }

        if was_ready && removed && !task.is_idle() {
            if task.is_realtime() {
                self.inner.rt_push(task.clone(), false);
            } else {
                self.inner.scheduler.lock().add_task(task.clone());
            }
            if task.should_preempt_current() && self.inner.cpu_id == this_cpu_id() {
                #[cfg(feature = "preempt")]
                crate::current().set_preempt_pending(true);
            }
        } else if task.is_running()
            && self.inner.cpu_id == this_cpu_id()
            && Arc::ptr_eq(task, &crate::current())
        {
            let higher_rt_ready = self.inner.rt.lock().highest()
                .is_some_and(|p| !task.is_realtime() || p > task.rt_priority() as usize);
            if higher_rt_ready {
                #[cfg(feature = "preempt")]
                crate::current().set_preempt_pending(true);
            }
        }
    }

    /// Unblock one task by inserting it into the run queue.
    ///
    /// This function does nothing if the task is not in [`TaskState::Blocked`],
    /// which means the task is already unblocked by other cores.
    pub fn unblock_task(&mut self, task: AxTaskRef, resched: bool) {
        let debug_task = log_enabled!(log::Level::Debug).then(|| task.clone());
        // Compare before the reference is moved into the run queue.
        let higher_priority = task.is_realtime() && task.should_preempt_current();
        // Try to change the state of the task from `Blocked` to `Ready`,
        // if successful, the task will be put into this run queue,
        // otherwise, the task is already unblocked by other cores.
        // Note:
        // target task can not be insert into the run queue until it finishes its scheduling process.
        if self
            .inner
            .put_task_with_state(task, TaskState::Blocked, resched)
        {
            // Since now, the task to be unblocked is in the `Ready` state.
            let cpu_id = self.inner.cpu_id;
            if let Some(task) = debug_task {
                debug!("task unblock: {} on run_queue {cpu_id}", task.id_name());
            }
            // Note: when the task is unblocked on another CPU's run queue,
            // we just ingiore the `resched` flag.
            if (resched || higher_priority) && cpu_id == this_cpu_id() {
                #[cfg(feature = "preempt")]
                crate::current().set_preempt_pending(true);
            }
        }
    }
}

#[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
impl AxRunQueue {
    #[inline]
    fn reserve_pipe_reader(&mut self, task: AxTaskRef) {
        // A signal or close may already have made this task runnable.
        if task.try_ready_local() {
            let _reserved = self.scheduler.get_mut().reserve_next(task);
            #[cfg(feature = "profile")]
            if _reserved {
                crate::profile::PIPE_RESERVED.fetch_add(1, Ordering::Relaxed);
            }
            peer_ready();
        }
    }
}

/// Reuse the guard protecting the borrowed fd lookup. No switch here:
/// the writer may still have work before it blocks on the return pipe.
#[inline]
pub fn handoff_pipe_reader(task: AxTaskRef, _guard: &kernel_guard::NoPreemptIrqSave) {
    #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    if !task.is_idle() && !task.is_realtime() {
        // SAFETY: the caller holds the UP IRQ/preemption guard and has
        // finished publishing the payload. No queue reference crosses a switch.
        unsafe { RUN_QUEUE.current_ref_mut_raw() }.reserve_pipe_reader(task);
        return;
    }
    crate::unblock_pipe_reader(task);
}

// Only these guards exclude interrupts and preemption for the entire
// transition. The local operations must never run under a weaker guard.
impl AxRunQueueRef<'_, kernel_guard::NoPreemptIrqSave> {
    pub fn unblock_pipe_reader(&mut self, task: AxTaskRef) {
        #[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
        if !task.is_idle() && !task.is_realtime() {
            self.inner.reserve_pipe_reader(task);
            return;
        }
        self.unblock_task(task, false);
    }
}

#[cfg(not(feature = "smp"))]
impl CurrentRunQueueRef<'_, kernel_guard::NoPreemptIrqSave> {
    /// A sleep that expires during enrollment would normally put the
    /// waking task at the tail of its FIFO queue. Preserve earlier peers
    /// without switching to idle or to a lower-priority task.
    #[cfg(feature = "irq")]
    pub(crate) fn yield_to_rt_peer(&mut self) {
        let priority = self.current_task.rt_priority() as usize;
        if self.current_task.is_realtime()
            && self.inner.rt.get_mut().highest().is_some_and(|p| p >= priority)
        {
            self.yield_current();
        }
    }

    #[unsafe(link_section = ".text.switch.read.wait")]
    pub fn block_local(&mut self) {
        self.block_local_inner::<false>();
    }

    // Only the synchronous timer waiter holds a live owner all the way
    // through this park. No exiting task or detached user continuation.
    #[cfg(feature = "irq")]
    #[inline]
    pub(crate) fn block_sleep(&mut self) {
        self.block_local_inner::<true>();
    }

    #[inline(always)]
    fn block_local_inner<const TIMED: bool>(&mut self) {
        let curr = &self.current_task;
        debug_assert!(curr.is_running() && !curr.is_idle());
        #[cfg(feature = "preempt")]
        assert!(curr.can_preempt(1));
        if curr.begin_local_wait() {
            #[cfg(feature = "profile")]
            crate::profile::LOCAL_BLOCKS.fetch_add(1, Ordering::Relaxed);
            // Selection still checks real-time, reserved and ordinary
            // work first. A waiter pins the root during idle on this CPU.
            #[cfg(all(feature = "irq", any(target_arch = "riscv64", target_arch = "loongarch64")))]
            if TIMED && curr.is_realtime() {
                let next = self.inner.pick_next();
                if next.is_idle() {
                    let (prev, idle) = self.inner.activate(curr, next).expect("idle is distinct");
                    // SAFETY: this method is UP-only. The synchronous sleep
                    // holds its task across block_sleep, and idle never
                    // reaches user mode or detached syscall continuations.
                    unsafe { (*prev).switch_idle::<true>(&*idle) };
                } else {
                    self.inner.switch_to(curr, next);
                }
                curr.end_local_wait();
                return;
            }
            self.inner.dispatch(curr);
            curr.end_local_wait();
        }
    }
}

/// Core functions of run queue.
impl<G: BaseGuard> CurrentRunQueueRef<'_, G> {
    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    pub fn has_ready_tasks(&mut self) -> bool {
        self.inner.rt.get_mut().next.is_some()
            || !self.inner.scheduler.get_mut().ready_empty()
    }

    #[cfg(all(feature = "irq", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
    pub fn tick_deadline(&mut self, normal: u64, now: u64) -> u64 {
        if !self.has_ready_tasks() && !crate::timers::needs_periodic_tick() {
            DEFERRED_TICK.store(normal, Ordering::Relaxed);
            normal.max(now.saturating_add(50_000_000))
        } else {
            DEFERRED_TICK.store(0, Ordering::Relaxed);
            normal
        }
    }

    #[cfg(feature = "irq")]
    pub fn scheduler_timer_tick(&mut self) {
        let curr = &self.current_task;
        // Real-time tasks are not time-sliced by the round-robin scheduler: they
        // keep the CPU until they block or a higher priority task becomes ready.
        if curr.is_realtime() {
            return;
        }
        if !curr.is_idle() && self.inner.scheduler.lock().task_tick(curr) {
            #[cfg(feature = "preempt")]
            curr.set_preempt_pending(true);
        }
    }

    /// Yield the current task and reschedule.
    /// This function will put the current task into this run queue with `Ready` state,
    /// and reschedule to the next task on this run queue.
    pub fn yield_current(&mut self) {
        let curr = &self.current_task;
        trace!("task yield: {}", curr.id_name());
        assert!(curr.is_running());

        self.inner
            .put_task_with_state(curr.clone(), TaskState::Running, false);

        self.inner.dispatch(curr);
    }

    /// Migrate the current task to a new run queue matching its CPU affinity and reschedule.
    /// This function will spawn a new `migration_task` to perform the migration, which will set
    /// current task to `Ready` state and select a proper run queue for it according to its CPU affinity,
    /// switch to the migration task immediately after migration task is prepared.
    ///
    /// Note: the ownership if migrating task (which is current task) is handed over to the migration task,
    /// before the migration task inserted it into the target run queue.
    #[cfg(feature = "smp")]
    pub fn migrate_current(&mut self, migration_task: AxTaskRef) {
        let curr = &self.current_task;
        trace!("task migrate: {}", curr.id_name());
        assert!(curr.is_running());

        // Mark current task's state as `Ready`,
        // but, do not put current task to the scheduler of this run queue.
        curr.set_state(TaskState::Ready);

        // Call `switch_to` to reschedule to the migration task that performs the migration directly.
        self.inner.switch_to(curr, migration_task);
    }

    /// Preempts the current task and reschedules.
    /// This function is used to preempt the current task and reschedule
    /// to next task on current run queue.
    ///
    /// This function is called by `current_check_preempt_pending` with IRQs and preemption disabled.
    ///
    /// Note:
    /// preemption may happened in `enable_preempt`, which is called
    /// each time a [`kspin::NoPreemptGuard`] is dropped.
    #[cfg(feature = "preempt")]
    pub fn preempt_resched(&mut self) {
        // There is no need to disable IRQ and preemption here, because
        // they both have been disabled in `current_check_preempt_pending`.
        let curr = &self.current_task;
        assert!(curr.is_running());

        // When we call `preempt_resched()`, both IRQs and preemption must
        // have been disabled by `kernel_guard::NoPreemptIrqSave`. So we need
        // to set `current_disable_count` to 1 in `can_preempt()` to obtain
        // the preemption permission.
        let can_preempt = curr.can_preempt(1);

        trace!(
            "current task is to be preempted: {}, allow={}",
            curr.id_name(),
            can_preempt
        );
        if can_preempt {
            self.inner
                .put_task_with_state(curr.clone(), TaskState::Running, true);
            self.inner.dispatch(curr);
        } else {
            curr.set_preempt_pending(true);
        }
    }

    /// Exit the current task with the specified exit code.
    /// This function will never return.
    pub fn exit_current(&mut self, exit_code: i32) -> ! {
        let curr = &self.current_task;
        debug!("task exit: {}, exit_code={}", curr.id_name(), exit_code);
        assert!(curr.is_running(), "task is not running: {:?}", curr.state());
        assert!(!curr.is_idle());
        if curr.is_init() {
            // Safety: it is called from `current_run_queue::<NoPreemptIrqSave>().exit_current(exit_code)`,
            // which disabled IRQs and preemption.
            unsafe {
                let exited = EXITED_TASKS.current_ref_mut_raw();
                EXITED_PENDING.fetch_sub(exited.len(), Ordering::Release);
                exited.clear();
            }
            axhal::power::system_off();
        } else {
            // Notify the joiner task.
            curr.notify_exit(exit_code);

            // Safety: it is called from `current_run_queue::<NoPreemptIrqSave>().exit_current(exit_code)`,
            // which disabled IRQs and preemption.
            unsafe {
                let exited = EXITED_TASKS.current_ref_mut_raw();
                #[cfg(not(feature = "smp"))]
                {
                    let local = EXITED_LOCAL.current_ref_mut_raw();
                    if let Some(older) = local.replace(curr.clone()) {
                        exited.push_back(older);
                    }
                }
                #[cfg(feature = "smp")]
                exited.push_back(curr.clone());
                let pending = EXITED_PENDING.fetch_add(1, Ordering::Release) + 1;
                // Do not put a parked collector back on the run queue for
                // every exit in a burst while real-time timers are active.
                if exited.len() >= GC_WAKE_THRESHOLD && !defer_gc(pending) {
                    WAIT_FOR_EXIT.current_ref_raw().wake();
                }
            }

            // Schedule to next task.
            self.inner.dispatch(curr);
        }
        unreachable!("task exited!");
    }

    /// Block the current task, put current task into the wait queue and reschedule.
    /// Mark the state of current task as `Blocked`, set the `in_wait_queue` flag as true.
    /// Note:
    ///     1. The caller must hold the lock of the wait queue.
    ///     2. The caller must ensure that the current task is in the running state.
    ///     3. The caller must ensure that the current task is not the idle task.
    ///     4. The lock of the wait queue will be released explicitly after current task is pushed into it.
    pub fn blocked_resched(&mut self, mut woke: SpinNoIrqGuard<'_, bool>) {
        let curr = &self.current_task;
        assert!(curr.is_running());
        assert!(!curr.is_idle());
        // we must not block current task with preemption disabled.
        // Current expected preempt count is 2 for `NoPreemptIrqSave` and `woke`.
        #[cfg(feature = "preempt")]
        assert!(curr.can_preempt(2));

        // Mark the task as blocked, this has to be done before adding it to the wait queue
        // while holding the lock of the wait queue.
        curr.set_state(TaskState::Blocked);
        *woke = false;
        drop(woke);

        // Current task's state has been changed to `Blocked` and added to the wait queue.
        // Note that the state may have been set as `Ready` in `unblock_task()`,
        // see `unblock_task()` for details.

        debug!("task block: {}", curr.id_name());
        self.inner.dispatch(curr);
    }

    /// Blocks the current task atomically with a `SpinNoIrq` wait-queue guard,
    /// aborting if an interrupt became pending before blocking took effect.
    pub fn blocked_resched_guard<T>(&mut self, guard: SpinNoIrqGuard<'_, T>) -> bool {
        let curr = &self.current_task;
        assert!(curr.is_running());
        assert!(!curr.is_idle());
        #[cfg(feature = "preempt")]
        assert!(curr.can_preempt(2));

        curr.state_seqcst_block();
        if curr.is_interrupted_seqcst() {
            curr.set_state(TaskState::Running);
            drop(guard);
            return false;
        }
        drop(guard);

        debug!("task block: {}", curr.id_name());
        self.inner.dispatch(curr);
        true
    }

    pub fn set_current_priority(&mut self, prio: isize) -> bool {
        self.inner
            .scheduler
            .lock()
            .set_priority(&self.current_task, prio)
    }
}

impl AxRunQueue {
    /// Create a new run queue for the specified CPU.
    /// The run queue is initialized with a per-CPU gc task in its scheduler.
    fn new(cpu_id: usize) -> Self {
        let gc_task = TaskInner::new(
            || block_on(poll_fn(poll_gc)),
            "gc".into(),
            axconfig::TASK_STACK_SIZE,
        )
        .into_arc();
        // gc task should be pinned to the current CPU.
        gc_task.set_cpumask(AxCpuMask::one_shot(cpu_id));

        let mut scheduler = Scheduler::new();
        scheduler.add_task(gc_task);
        Self {
            cpu_id,
            scheduler: SpinRaw::new(scheduler),
            rt: SpinRaw::new(RtReadyQueue {
                next: None,
                buckets: [const { VecDeque::new() }; RT_PRIO_LEVELS],
                occupied: 0,
            }),
            #[cfg(feature = "smp")]
            rt_occupied: core::sync::atomic::AtomicBool::new(false),
        }
    }

    #[inline]
    fn rt_push(&mut self, task: AxTaskRef, front: bool) {
        #[cfg(feature = "smp")]
        let mut rt = self.rt.lock();
        // Like rt_pop, all UP callers hold the local run queue guard.
        #[cfg(not(feature = "smp"))]
        let rt = self.rt.get_mut();
        rt.push(task, front);
        #[cfg(feature = "smp")]
        self.rt_occupied.store(true, Ordering::Release);
    }

    #[inline]
    fn rt_pop(&mut self) -> Option<AxTaskRef> {
        #[cfg(feature = "smp")]
        if !self.rt_occupied.load(Ordering::Acquire) {
            return None;
        }
        #[cfg(feature = "smp")]
        let mut rt = self.rt.lock();
        #[cfg(not(feature = "smp"))]
        let rt = self.rt.get_mut();
        let task = rt.pop();
        #[cfg(feature = "smp")]
        if rt.next.is_none() {
            self.rt_occupied.store(false, Ordering::Release);
        }
        task
    }

    #[inline]
    fn rt_remove(&self, task: &AxTaskRef) -> bool {
        let mut rt = self.rt.lock();
        let removed = rt.remove(task);
        #[cfg(feature = "smp")]
        if rt.next.is_none() {
            self.rt_occupied.store(false, Ordering::Release);
        }
        removed
    }

    /// Puts target task into current run queue with `Ready` state
    /// if its state matches `current_state` (except idle task).
    ///
    /// If `preempt`, keep current task's time slice, otherwise reset it.
    ///
    /// Returns `true` if the target task is put into this run queue successfully,
    /// otherwise `false`.
    fn put_task_with_state(
        &mut self,
        task: AxTaskRef,
        current_state: TaskState,
        preempt: bool,
    ) -> bool {
        // If the task's state matches `current_state`, set its state to `Ready` and
        // put it back to the run queue (except idle task).
        if task.transition_state(current_state, TaskState::Ready) && !task.is_idle() {
            // If the task is blocked, wait for the task to finish its scheduling process.
            // See `unblock_task()` for details.
            if current_state == TaskState::Blocked {
                peer_ready();
                // Wait for next task's scheduling process to complete.
                // If the owning (remote) CPU is still in the middle of schedule() with
                // this task (next task) as prev, wait until it's done referencing the task.
                //
                // Pairs with the `clear_prev_task_on_cpu()`.
                //
                // Note:
                // 1. This should be placed after the judgement of `TaskState::Blocked,`,
                //    because the task may have been woken up by other cores.
                // 2. This can be placed in the front of `switch_to()`
                #[cfg(feature = "smp")]
                while task.on_cpu() {
                    // Wait for the task to finish its scheduling process.
                    core::hint::spin_loop();
                }
            }
            #[cfg(feature = "smp")]
            task.set_cpu_id(self.cpu_id as _);
            if task.is_realtime() {
                // Preemption preserves the running task's position among
                // its peers. An explicit yield or a wakeup joins the tail.
                self.rt_push(task, preempt && current_state == TaskState::Running);
            } else {
                self.scheduler.lock().put_prev_task(task, preempt);
            }
            true
        } else {
            false
        }
    }

    // A reserved wake is already the first normal RR task. RT wins below.
    #[unsafe(link_section = ".text.switch.core.dispatch")]
    fn dispatch(&mut self, curr: &CurrentTask) {
        let next = self.pick_next();
        self.switch_to(curr, next);
    }

    #[inline(always)]
    fn pick_next(&mut self) -> AxTaskRef {
        let next = self.rt_pop().or_else(|| {
            // On UP the run queue guard already excludes every other accessor.
            #[cfg(not(feature = "smp"))]
            let scheduler = self.scheduler.get_mut();
            #[cfg(feature = "smp")]
            let mut scheduler = self.scheduler.lock();
            #[cfg(all(feature = "profile", not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
            if scheduler.has_reservation() {
                crate::profile::PIPE_DISPATCHED.fetch_add(1, Ordering::Relaxed);
            }
            scheduler.pick_next_task()
        }).unwrap_or_else(|| unsafe {
            // Safety: IRQs must be disabled at this time.
            IDLE_TASK.current_ref_raw().get_unchecked().clone()
        });
        debug_assert!(
            next.is_ready(),
            "next {} is not ready: {:?}",
            next.id_name(),
            next.state()
        );
        next
    }

    fn switch_to(&mut self, prev_task: &CurrentTask, next_task: AxTaskRef) {
        #[cfg(all(feature = "irq", not(feature = "smp"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
        let leaving_idle = prev_task.is_idle();
        if let Some((prev, next)) = self.activate(prev_task, next_task) {
            #[cfg(all(feature = "irq", not(feature = "smp"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
            if leaving_idle {
                // SAFETY: the dedicated idle loop only uses scheduler
                // switches. Resolve its root before running any other task.
                unsafe { (*prev).switch_idle::<false>(&*next) };
                return;
            }
            // SAFETY: the scheduler pins both tasks throughout the transfer.
            unsafe { (*prev).switch_to(&*next) };
            #[cfg(feature = "smp")]
            unsafe { clear_prev_task_on_cpu() };
        }
    }

    // Selection, RT priority, scope, CPU ownership and accounting are common
    // to kernel-stack switches and user-return switches.
    #[inline]
    fn activate(&mut self, prev_task: &CurrentTask, next_task: AxTaskRef)
        -> Option<(*mut axhal::context::TaskContext, *mut axhal::context::TaskContext)>
    {
        // Make sure that IRQs are disabled by kernel guard or other means.
        #[cfg(all(target_os = "none", feature = "irq"))] // Note: irq is faked under unit tests.
        debug_assert!(
            !axhal::asm::irqs_enabled(),
            "IRQs must be disabled during scheduling"
        );
        trace!(
            "context switch: {} -> {}",
            prev_task.id_name(),
            next_task.id_name()
        );
        #[cfg(feature = "preempt")]
        next_task.set_preempt_pending(false);
        next_task.set_state(TaskState::Running);
        if prev_task.ptr_eq(&next_task) {
            return None;
        }

        // Claim the task as running, we do this before switching to it
        // such that any running task will have this set.
        #[cfg(feature = "smp")]
        next_task.set_on_cpu(true);

        #[cfg(feature = "task-ext")]
        {
            use crate::TaskExt;

            match (prev_task.task_ext(), next_task.task_ext()) {
                (Some(prev), Some(next)) => prev.on_switch_to(next),
                (Some(prev), None) => prev.on_leave(),
                (None, Some(next)) => next.on_enter(),
                (None, None) => {}
            }
        }

        unsafe {
            let prev_ctx_ptr = prev_task.ctx_mut_ptr();
            let next_ctx_ptr = next_task.ctx_mut_ptr();

            // Store the weak pointer of **prev_task** in percpu variable `PREV_TASK`.
            #[cfg(feature = "smp")]
            {
                *PREV_TASK.current_ref_mut_raw() = Arc::downgrade(prev_task);
            }

            // The strong reference count of `prev_task` will be decremented by 1,
            // but won't be dropped until `gc_entry()` is called.
            debug_assert!(Arc::strong_count(prev_task) > 1);
            debug_assert!(Arc::strong_count(&next_task) >= 1);

            CurrentTask::set_current(prev_task, next_task);

            #[cfg(feature = "profile")]
            crate::profile::inc_ctx_switch();
            Some((prev_ctx_ptr, next_ctx_ptr))
        }
    }
}

// SAFETY: called only by the fixed user-loop driver with one live local
// ticket. The caller must return the next context directly to that driver.
#[cfg(all(not(feature = "smp"), any(target_arch = "riscv64", target_arch = "loongarch64")))]
#[unsafe(link_section = ".text.switch.core.park")]
pub(crate) unsafe fn park_user(sp: usize, resume: usize) -> Option<*const axhal::context::TaskContext> {
    let curr = crate::current();
    debug_assert!(!axhal::asm::irqs_enabled() && curr.is_running() && !curr.is_idle());
    #[cfg(feature = "preempt")]
    assert!(curr.can_preempt(1));
    if !curr.begin_local_wait() {
        return None;
    }
    #[cfg(feature = "profile")]
    crate::profile::LOCAL_BLOCKS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: UP and the enrollment guard still excludes IRQs/preemption.
    let rq = unsafe { RUN_QUEUE.current_ref_mut_raw() };
    let next = rq.pick_next();
    let (prev, next) = rq.activate(&curr, next).expect("blocked task selected itself");
    // No ownership changes, scheduling, or current-task lookups after this.
    unsafe { (*prev).suspend_user(&*next, sp, resume) };
    Some(next)
}

#[inline]
pub(crate) fn has_exited_tasks() -> bool {
    let order = if cfg!(feature = "smp") {
        Ordering::Acquire
    } else {
        Ordering::Relaxed
    };
    EXITED_PENDING.load(order) != 0
}

/// Reaps exited tasks on the current CPU when IRQs and preemption are enabled.
#[inline]
pub(crate) fn reap_exited_tasks() {
    if has_exited_tasks() {
        reap_exited_tasks_slow(false);
    }
}

/// Scan at most one snapshot of the backlog. A held reference must not
/// pin the caller in a retry loop. Stop if a new RT sleeper intervenes.
pub fn drain_before_realtime() {
    #[cfg(all(feature = "irq", not(feature = "smp")))]
    if !crate::current().is_realtime() {
        let pending = EXITED_PENDING.load(Ordering::Relaxed);
        for _ in 0..pending.div_ceil(REAP_BATCH) {
            if crate::future::has_realtime_timer() || EXITED_PENDING.load(Ordering::Relaxed) == 0 {
                break;
            }
            reap_exited_tasks_slow(true);
        }
    }
}

#[inline(never)]
fn reap_exited_tasks_slow(draining: bool) {
    #[cfg(feature = "smp")]
    let n = EXITED_TASKS.with_current(|tasks| tasks.len());
    #[cfg(not(feature = "smp"))]
    let n = EXITED_PENDING.load(Ordering::Relaxed);
    if !draining && defer_gc(n) {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::REAP_PASSES.fetch_add(1, Ordering::Relaxed);
    for _ in 0..n.min(REAP_BATCH) {
        #[cfg(all(feature = "irq", not(feature = "smp")))]
        if draining && crate::future::has_realtime_timer() {
            break;
        }
        #[cfg(feature = "smp")]
        let Some(task) = EXITED_TASKS.with_current(|tasks| tasks.pop_front()) else {
            break;
        };
        #[cfg(not(feature = "smp"))]
        let (task, sole_owner) = {
            let _guard = kernel_guard::NoPreemptIrqSave::new();
            // SAFETY: IRQs and preemption exclude all other local queue
            // users. No reference to the queue escapes this guard.
            let local = unsafe { EXITED_LOCAL.current_ref_mut_raw() }.take();
            let Some(task) = local.or_else(|| unsafe { EXITED_TASKS.current_ref_mut_raw() }.pop_front()) else {
                break;
            };
            // Each task holds self_weak. With no other weak or strong handle
            // it cannot be acquired again while we release it outside the guard.
            let sole_owner = Arc::strong_count(&task) == 1 && Arc::weak_count(&task) == 1;
            if sole_owner {
                EXITED_PENDING.fetch_sub(1, Ordering::Release);
            }
            (task, sole_owner)
        };
        #[cfg(feature = "smp")]
        let sole_owner = false;
        #[cfg(feature = "profile")]
        crate::profile::REAP_SCANNED.fetch_add(1, Ordering::Relaxed);
        if sole_owner {
            #[cfg(not(feature = "smp"))]
            crate::task::recycle_exited(task);
        } else {
            match Arc::try_unwrap(task) {
                Ok(task) => {
                    EXITED_PENDING.fetch_sub(1, Ordering::Release);
                    drop(task);
                }
                Err(task) => {
                    #[cfg(feature = "profile")]
                    crate::profile::REAP_REQUEUED.fetch_add(1, Ordering::Relaxed);
                    EXITED_TASKS.with_current(|tasks| tasks.push_back(task));
                }
            }
        }
        crate::future::poll_due_timers();
        crate::check_preempt_pending();
        if !draining && defer_gc(EXITED_PENDING.load(Ordering::Relaxed)) {
            break;
        }
    }
}

fn poll_gc(cx: &mut Context<'_>) -> Poll<()> {
    loop {
        reap_exited_tasks_slow(false);
        // Note: we cannot block current task with preemption disabled,
        // use `current_ref_raw` to get the `WAIT_FOR_EXIT`'s reference here to avoid
        // the use of `NoPreemptGuard`. Since gc task is pinned to the current
        // CPU, there is no affection if the gc task is preempted during the process.
        unsafe { WAIT_FOR_EXIT.current_ref_raw() }.register(cx.waker());

        // New tasks might be added during the above section, recheck it to
        // prevent us from sleeping indefinitely.
        if defer_gc(EXITED_PENDING.load(Ordering::Relaxed))
            || EXITED_TASKS.with_current(|exited_tasks| exited_tasks.is_empty())
        {
            break;
        }

        crate::yield_now();
    }

    Poll::Pending
}

/// The task routine for migrating the current task to the correct CPU.
///
/// It calls `select_run_queue` to get the correct run queue for the task, and
/// then puts the task to the scheduler of target run queue.
#[cfg(feature = "smp")]
pub(crate) fn migrate_entry(migrated_task: AxTaskRef) {
    select_run_queue::<kernel_guard::NoPreemptIrqSave>(&migrated_task)
        .inner
        .scheduler
        .lock()
        .put_prev_task(migrated_task, false)
}

/// Clear the `on_cpu` field of previous task running on this CPU.
#[cfg(feature = "smp")]
pub(crate) unsafe fn clear_prev_task_on_cpu() {
    unsafe {
        PREV_TASK
            .current_ref_raw()
            .upgrade()
            .expect("Invalid prev_task pointer or prev_task has been dropped")
            .set_on_cpu(false);
    }
}
pub(crate) fn init() {
    let cpu_id = this_cpu_id();

    // Create the `idle` task (not current task).
    // The idle task will run when there is no other runnable task.
    // Stack size of idle task should be large because traps/interrupts may happen in idle task,
    // which need more stack space.
    const IDLE_TASK_STACK_SIZE: usize = 16384;
    let idle_task = TaskInner::new(|| crate::run_idle(), "idle".into(), IDLE_TASK_STACK_SIZE);
    // idle task should be pinned to the current CPU.
    idle_task.set_cpumask(AxCpuMask::one_shot(cpu_id));
    IDLE_TASK.with_current(|i| {
        i.init_once(idle_task.into_idle());
    });

    // Put the subsequent execution into the `main` task.
    let main_task = TaskInner::new_init("main".into()).into_arc();
    main_task.set_state(TaskState::Running);
    unsafe { CurrentTask::init_current(main_task) }

    RUN_QUEUE.with_current(|rq| {
        rq.init_once(AxRunQueue::new(cpu_id));
    });
    unsafe {
        RUN_QUEUES[cpu_id].write(RUN_QUEUE.current_ref_mut_raw());
    }
}

pub(crate) fn init_secondary() {
    let cpu_id = this_cpu_id();

    // Put the subsequent execution into the `idle` task.
    let idle_task = TaskInner::new_init("idle".into()).into_idle();
    idle_task.set_state(TaskState::Running);
    IDLE_TASK.with_current(|i| {
        i.init_once(idle_task.clone());
    });
    unsafe { CurrentTask::init_current(idle_task) }

    RUN_QUEUE.with_current(|rq| {
        rq.init_once(AxRunQueue::new(cpu_id));
    });
    unsafe {
        RUN_QUEUES[cpu_id].write(RUN_QUEUE.current_ref_mut_raw());
    }
}
